//! Running a helper crowbot itself needs (git, for snapshots) to its end and keeping what it
//! printed. The model's commands go through tree.rs, which streams and owns their process tree.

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
    /// Inherited variables it must not see, beyond those no program may.
    pub unset: &'a [String],
    pub timeout: Duration,
}

pub struct Captured {
    /// `None` when a signal ended it.
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl Captured {
    pub fn ok(&self) -> bool {
        self.code == Some(0)
    }
}

/// Runs `p` with no input; past its timeout it is killed and this is a `TimedOut` error.
pub async fn exec(p: &Program<'_>) -> io::Result<Captured> {
    let mut command: tokio::process::Command = super::command(p.program, p.unset, p.env).into();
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
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let cap = limits::get().proc.capture_bytes.value;
    let ended = async { tokio::try_join!(child.wait(), whole(stdout, cap), whole(stderr, cap)) };
    match tokio::time::timeout(p.timeout, ended).await {
        Ok(ended) => ended.map(|(status, stdout, stderr)| Captured {
            code: status.code(),
            stdout,
            stderr,
        }),
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("{} took longer than {:?}", p.program.display(), p.timeout),
        )),
    }
}

/// All of `from`, or an error past `cap` bytes: half an answer would pass for a whole one.
async fn whole(from: Option<impl AsyncRead + Unpin>, cap: u64) -> io::Result<Vec<u8>> {
    let mut read = Vec::new();
    if let Some(from) = from {
        from.take(cap + 1).read_to_end(&mut read).await?;
    }
    match read.len() as u64 > cap {
        true => Err(io::Error::other(format!(
            "it printed more than {cap} bytes"
        ))),
        false => Ok(read),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_answer_is_whole_or_an_error() {
        assert_eq!(whole(Some(&b"abcd"[..]), 4).await.unwrap(), b"abcd");
        let error = whole(Some(&b"abcde"[..]), 4).await.unwrap_err();
        assert!(error.to_string().contains("more than 4 bytes"), "{error}");
        assert!(whole(None::<&[u8]>, 4).await.unwrap().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn both_streams_and_the_exit_code_are_kept() {
        let ended = exec(&Program {
            program: Path::new("/bin/sh"),
            args: &["-c".into(), "echo out; echo err >&2; exit 3".into()],
            cwd: Path::new("/"),
            env: &[],
            unset: &[],
            timeout: Duration::from_secs(20),
        })
        .await
        .unwrap();
        assert_eq!((ended.code, ended.ok()), (Some(3), false));
        assert_eq!(
            (&ended.stdout[..], &ended.stderr[..]),
            (&b"out\n"[..], &b"err\n"[..])
        );
    }
}
