//! Handing a program some text on stdin, for one that takes it and may stay to serve it
//! (`wl-copy`): nothing it prints is read, since what it leaves running would keep a pipe open.

use std::io;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncWriteExt;

/// Whether `program` took all of `input` and ended well within `timeout`.
pub async fn feed(
    program: &Path,
    args: &[String],
    input: &[u8],
    timeout: Duration,
) -> io::Result<()> {
    let mut command: tokio::process::Command = super::command(program, &[], &[]).into();
    command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = command.spawn()?;
    let stdin = child.stdin.take();
    let taken = async {
        if let Some(mut stdin) = stdin {
            stdin.write_all(input).await?;
        }
        child.wait().await
    };
    let failed = |why: String| io::Error::other(format!("{} {why}", program.display()));
    match tokio::time::timeout(timeout, taken).await {
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(Ok(status)) => Err(failed(status.to_string())),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(failed(format!("took longer than {timeout:?}"))),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    async fn shell(script: String, timeout: Duration) -> io::Result<()> {
        feed(
            Path::new("/bin/sh"),
            &["-c".into(), script],
            b"copied",
            timeout,
        )
        .await
    }

    #[tokio::test]
    async fn what_stays_to_serve_the_text_is_not_waited_for() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("taken");
        let script = format!("cat > '{}'; sleep 5 &", file.display());
        shell(script, Duration::from_secs(20)).await.unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "copied");
    }

    #[tokio::test]
    async fn one_that_fails_or_hangs_is_an_error() {
        let limit = Duration::from_millis(300);
        assert!(
            shell("cat; exit 1".into(), Duration::from_secs(20))
                .await
                .is_err()
        );
        assert!(shell("exec sleep 30".into(), limit).await.is_err());
    }
}
