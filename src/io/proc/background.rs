//! A command that keeps running after its tool call returns: the same process tree as a foreground
//! command, output streamed to the caller's sink, and a status that settles when it ends or is
//! cancelled. Dropping the handle cancels it.

use std::io;
use std::process::Stdio;

use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use super::group::{self, Tree};
use super::tree::{self, Ended, ShellCommand};

pub struct Background {
    pub pid: Option<u32>,
    status: watch::Receiver<Option<Ended>>,
    cancel: CancellationToken,
}

impl Background {
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    pub fn ended(&self) -> Option<Ended> {
        *self.status.borrow()
    }

    pub fn subscribe(&self) -> watch::Receiver<Option<Ended>> {
        self.status.clone()
    }
}

impl Drop for Background {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// Starts `cmd` without waiting for it; `on_output` gets its stdout and stderr as they arrive. The
/// command's `timeout` is not used: it runs until it exits or `cancel` is fired.
pub fn start<F>(
    cmd: &ShellCommand<'_>,
    cancel: CancellationToken,
    mut on_output: F,
) -> io::Result<Background>
where
    F: FnMut(&[u8]) + Send + 'static,
{
    let mut command = super::async_command(cmd.program, cmd.unset, cmd.env);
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
    let pid = child.id();
    let tree = Tree::adopt(&child)?;
    let (tx, mut rx) = mpsc::channel(1);
    if let Some(out) = child.stdout.take() {
        tokio::spawn(tree::pump(out, tx.clone()));
    }
    if let Some(err) = child.stderr.take() {
        tokio::spawn(tree::pump(err, tx));
    }
    let (status_tx, status) = watch::channel(None::<Ended>);
    let drain = cmd.drain;
    let running = cancel.clone();
    tokio::spawn(async move {
        let ended = loop {
            tokio::select! {
                Some(chunk) = rx.recv() => on_output(&chunk),
                status = child.wait() => break Ended::Exited(status.ok().and_then(|s| s.code())),
                () = running.cancelled() => break Ended::Cancelled,
            }
        };
        tree.kill();
        let drain = tokio::time::sleep(drain);
        tokio::pin!(drain);
        loop {
            tokio::select! {
                chunk = rx.recv() => match chunk {
                    Some(chunk) => on_output(&chunk),
                    None => break,
                },
                () = &mut drain => break,
            }
        }
        let _ = status_tx.send(Some(ended));
    });
    Ok(Background {
        pid,
        status,
        cancel,
    })
}
