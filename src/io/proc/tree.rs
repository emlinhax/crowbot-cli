//! Running a command line so that nothing it starts outlives it: a Job Object on Windows,
//! a process group on Unix.

use std::io;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::group::{self, Tree};
use crate::config::limits;

pub struct ShellCommand<'a> {
    pub program: &'a Path,
    /// Arguments before the command line, e.g. `-c`.
    pub args: &'a [String],
    pub command: &'a str,
    pub cwd: &'a Path,
    pub env: &'a [(String, String)],
    /// `None` lets it run until it ends or is stopped.
    pub timeout: Option<Duration>,
    /// How long output may keep arriving after the shell itself exits.
    pub drain: Duration,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ended {
    Exited(Option<i32>),
    TimedOut,
    Cancelled,
}

/// `start`, then `Started::follow` to its end.
pub async fn run(
    cmd: &ShellCommand<'_>,
    cancel: &CancellationToken,
    on_output: &mut (dyn FnMut(&[u8]) + Send),
) -> io::Result<Ended> {
    Ok(start(cmd)?.follow(cancel, on_output).await)
}

/// A command under way. Dropping it ends it and all it started.
pub struct Started {
    child: tokio::process::Child,
    tree: Tree,
    output: mpsc::Receiver<Vec<u8>>,
    timeout: Option<Duration>,
    drain: Duration,
}

pub fn start(cmd: &ShellCommand<'_>) -> io::Result<Started> {
    let mut command: tokio::process::Command = super::command(cmd.program, &[], cmd.env).into();
    command
        .args(cmd.args)
        .arg(cmd.command)
        .current_dir(cmd.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    group::contain(&mut command);

    let mut child = command.spawn()?;
    let tree = Tree::adopt(&child)?;
    let (tx, output) = mpsc::channel(limits::get().proc.output_chunks.value);
    if let Some(out) = child.stdout.take() {
        tokio::spawn(pump(out, tx.clone()));
    }
    if let Some(err) = child.stderr.take() {
        tokio::spawn(pump(err, tx));
    }
    Ok(Started {
        child,
        tree,
        output,
        timeout: cmd.timeout,
        drain: cmd.drain,
    })
}

impl Started {
    /// Follows it until it ends, runs out of time or `cancel` fires. Output goes to `on_output` as
    /// it arrives (stdout and stderr interleaved) and is not kept here, so a command that prints
    /// forever costs the caller only what it chooses to keep.
    pub async fn follow(
        mut self,
        cancel: &CancellationToken,
        on_output: &mut (dyn FnMut(&[u8]) + Send),
    ) -> Ended {
        let out_of_time = async {
            match self.timeout {
                Some(timeout) => tokio::time::sleep(timeout).await,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(out_of_time);
        let ended = loop {
            tokio::select! {
                Some(chunk) = self.output.recv() => on_output(&chunk),
                status = self.child.wait() => break Ended::Exited(status.ok().and_then(|s| s.code())),
                () = &mut out_of_time => break Ended::TimedOut,
                () = cancel.cancelled() => break Ended::Cancelled,
            }
        };
        // What the command left running ends with it, so the pipes close once their last writer
        // is gone and what is still in them is read to the end, however slow the reader (a loaded
        // Windows); `drain` bounds only a process that escaped the tree.
        self.tree.kill();
        let drain = tokio::time::sleep(self.drain);
        tokio::pin!(drain);
        loop {
            tokio::select! {
                chunk = self.output.recv() => match chunk {
                    Some(chunk) => on_output(&chunk),
                    None => break,
                },
                () = &mut drain => break,
            }
        }
        ended
    }
}

async fn pump(mut from: impl tokio::io::AsyncRead + Unpin, to: mpsc::Sender<Vec<u8>>) {
    let mut buf = vec![0u8; 8192];
    while let Ok(n) = from.read(&mut buf).await {
        if n == 0 || to.send(buf[..n].to_vec()).await.is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell() -> (std::path::PathBuf, Vec<String>) {
        if cfg!(windows) {
            (
                crate::io::proc::which("powershell.exe").expect("powershell on PATH"),
                vec!["-NoProfile".into(), "-Command".into()],
            )
        } else {
            ("/bin/sh".into(), vec!["-c".into()])
        }
    }

    /// What the line printed, and how it ended.
    async fn run_line(
        line: &str,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> (Vec<u8>, Ended) {
        let (program, args) = shell();
        let cwd = std::env::temp_dir();
        let mut output = Vec::new();
        let ended = run(
            &ShellCommand {
                program: &program,
                args: &args,
                command: line,
                cwd: &cwd,
                env: &[],
                timeout: Some(timeout),
                drain: Duration::from_secs(2),
            },
            cancel,
            &mut |chunk| output.extend_from_slice(chunk),
        )
        .await
        .unwrap();
        (output, ended)
    }

    #[tokio::test]
    async fn captures_output_and_exit_code() {
        let (output, ended) = run_line(
            "echo hello; exit 3",
            Duration::from_secs(20),
            &CancellationToken::new(),
        )
        .await;
        assert!(String::from_utf8_lossy(&output).contains("hello"));
        assert_eq!(ended, Ended::Exited(Some(3)));
    }

    #[tokio::test]
    async fn a_flood_of_output_arrives_whole() {
        let line = if cfg!(windows) {
            "[Console]::Out.Write('x' * 3000000)"
        } else {
            "head -c 3000000 /dev/zero"
        };
        let limit = Duration::from_secs(20);
        let (output, ended) = run_line(line, limit, &CancellationToken::new()).await;
        assert_eq!((output.len(), ended), (3_000_000, Ended::Exited(Some(0))));
    }

    #[tokio::test]
    async fn times_out_and_kills_the_tree() {
        let started = std::time::Instant::now();
        let sleep = if cfg!(windows) {
            "Start-Sleep 30"
        } else {
            "sleep 30"
        };
        let (_, ended) =
            run_line(sleep, Duration::from_millis(500), &CancellationToken::new()).await;
        assert_eq!(ended, Ended::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[tokio::test]
    async fn cancellation_stops_the_command() {
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            trigger.cancel();
        });
        let sleep = if cfg!(windows) {
            "Start-Sleep 30"
        } else {
            "sleep 30"
        };
        let (_, ended) = run_line(sleep, Duration::from_secs(60), &cancel).await;
        assert_eq!(ended, Ended::Cancelled);
    }
}
