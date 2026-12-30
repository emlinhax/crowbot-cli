//! Running a helper to its end, keeping a bounded prefix of each pipe. The model's shell
//! commands go through tree.rs, which streams output to the caller instead.

use std::io;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};

use crate::config::limits;

pub struct Program<'a> {
    pub program: &'a Path,
    pub args: &'a [String],
    pub cwd: &'a Path,
    pub env: &'a [(String, String)],
    /// Additional inherited variables it must not see.
    pub unset: &'a [String],
    pub timeout: Duration,
}

pub struct Captured {
    /// `None` when a signal ended it.
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// Bytes printed before the capture limits were applied.
    pub stdout_bytes: usize,
    pub stderr_bytes: usize,
}

impl Captured {
    pub fn ok(&self) -> bool {
        self.code == Some(0)
    }

    pub fn stdout_cut(&self) -> bool {
        self.stdout_bytes > self.stdout.len()
    }

    /// A diagnostic can itself be larger than a tool result, even when capture was complete.
    pub fn diagnostic(&self) -> String {
        let end = self.stderr.len().min(limits::get().tools.max_bytes.value);
        let mut text = String::from_utf8_lossy(&self.stderr[..end]).into_owned();
        if self.stderr_bytes > end {
            text.push_str(crate::text::shorten::MARK);
        }
        text
    }
}

/// Callers such as snapshot git must never act on a partial list of paths.
pub async fn exec(p: &Program<'_>) -> io::Result<Captured> {
    let cap = limits::get().tools.capture_bytes.value;
    let output = capture(p, cap).await?;
    if output.stdout_cut() || output.stderr_bytes > output.stderr.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} output exceeded {cap} bytes", p.program.display()),
        ));
    }
    Ok(output)
}

/// Keep at most `cap` bytes per stream. The timeout covers draining both pipes and waiting
/// for the exit status; dropping the future also drops the child and its readers together.
pub async fn capture(p: &Program<'_>, cap: usize) -> io::Result<Captured> {
    let mut command = super::async_command(p.program, p.unset, p.env);
    command
        .args(p.args)
        .current_dir(p.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command.spawn()?;
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let run = async {
        let (status, (stdout, stdout_bytes), (stderr, stderr_bytes)) =
            tokio::try_join!(child.wait(), drain(stdout, cap), drain(stderr, cap),)?;
        Ok(Captured {
            code: status.code(),
            stdout,
            stderr,
            stdout_bytes,
            stderr_bytes,
        })
    };
    tokio::time::timeout(p.timeout, run).await.map_err(|_| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            format!("{} took longer than {:?}", p.program.display(), p.timeout),
        )
    })?
}

async fn drain(mut pipe: impl AsyncRead + Unpin, cap: usize) -> io::Result<(Vec<u8>, usize)> {
    let mut kept = Vec::new();
    let mut total = 0usize;
    let mut buf = vec![0; 8192];
    loop {
        let n = pipe.read(&mut buf).await?;
        if n == 0 {
            return Ok((kept, total));
        }
        total = total.saturating_add(n);
        kept.extend_from_slice(&buf[..n.min(cap - kept.len())]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_exact_fit_is_not_a_cut_and_even_a_zero_cap_drains() {
        assert_eq!(drain(&b"abc"[..], 3).await.unwrap(), (b"abc".to_vec(), 3));
        assert_eq!(drain(&b"abc"[..], 0).await.unwrap(), (Vec::new(), 3));
    }

    #[tokio::test]
    async fn both_pipes_drain_past_the_cap_without_losing_the_exit_code() {
        let (program, args) = if cfg!(windows) {
            let script = "[Console]::Out.Write(('o' * 131072)); [Console]::Error.Write(('e' * 131072)); exit 7";
            (
                crate::io::proc::which("powershell.exe").unwrap(),
                vec!["-NoProfile".into(), "-Command".into(), script.into()],
            )
        } else {
            let script = "i=0; while [ $i -lt 8192 ]; do printf oooooooooooooooo; printf eeeeeeeeeeeeeeee >&2; i=$((i+1)); done; exit 7";
            ("/bin/sh".into(), vec!["-c".into(), script.into()])
        };
        let output = capture(
            &Program {
                program: &program,
                args: &args,
                cwd: Path::new("."),
                env: &[],
                unset: &[],
                timeout: Duration::from_secs(20),
            },
            17,
        )
        .await
        .unwrap();
        assert_eq!(output.code, Some(7));
        assert!(output.stdout_cut());
        assert_eq!(output.stdout, vec![b'o'; 17]);
        assert_eq!(output.stderr, vec![b'e'; 17]);
        assert_eq!((output.stdout_bytes, output.stderr_bytes), (131072, 131072));
        assert!(output.diagnostic().ends_with('…'));
    }
}
