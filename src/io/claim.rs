//! An exclusive, nonblocking claim on a transcript, released when the handle closes.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::Path;

use super::search::cache;

// Keep the sidecar: unlinking it could leave two writers locking different files.
pub(crate) struct Claim {
    _file: File,
}

impl Claim {
    pub(crate) fn take(transcript: &Path) -> io::Result<Self> {
        let lock = transcript.with_extension("lock");
        let dir = lock.parent().ok_or(io::ErrorKind::InvalidInput)?;
        ensure_dir(dir)?;
        if let Ok(meta) = fs::symlink_metadata(&lock)
            && !meta.is_file()
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // FILE_FLAG_OPEN_REPARSE_POINT; share reads and writes, not deletion.
            options.custom_flags(0x0020_0000).share_mode(3);
        }
        let file = options.open(&lock)?;
        if !file.metadata()?.is_file() || !cache::regular(&lock) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        file.try_lock()?;
        Ok(Self { _file: file })
    }
}

// The first task creates its folder; simultaneous siblings may race to do so.
fn ensure_dir(dir: &Path) -> io::Result<()> {
    if dir.as_os_str().is_empty() || cache::plain_dir(dir) {
        return Ok(());
    }
    let parent = dir.parent().ok_or(io::ErrorKind::InvalidInput)?;
    ensure_dir(parent)?;
    match fs::create_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && cache::plain_dir(dir) => Ok(()),
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidecars_survive_release_but_only_a_live_handle_excludes_writers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("children/task.jsonl");
        let lock = path.with_extension("lock");
        let held = Claim::take(&path).unwrap();
        assert!(Claim::take(&path).is_err());
        assert!(Claim::take(&path.with_file_name("other.jsonl")).is_ok());
        drop(held);
        assert!(lock.is_file());
        fs::write(&lock, b"old").unwrap();
        drop(Claim::take(&path).unwrap());
        assert_eq!(fs::read(&lock).unwrap(), b"old");
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn neither_the_lock_nor_its_directory_can_be_a_link() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        let task = dir.path().join("task.jsonl");
        symlink(&target, task.with_extension("lock")).unwrap();
        assert!(Claim::take(&task).is_err());
        assert!(!target.exists());
        fs::write(&target, b"existing").unwrap();
        assert!(Claim::take(&task).is_err());
        let link = dir.path().join("link");
        symlink(dir.path(), &link).unwrap();
        assert!(Claim::take(&link.join("nested/task.jsonl")).is_err());
        assert!(!dir.path().join("nested").exists());
    }
}
