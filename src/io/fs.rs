use std::io::{self, BufRead, Read, Write};
use std::path::{Component, Path, PathBuf};

/// Who may read a written file.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Shared,
    /// Owner only (0600 on Unix); for keys. Windows files inherit the user profile's ACL.
    Private,
}

/// `Ok(None)` when the file does not exist, so callers treat "absent" as a normal case.
pub fn read_string(path: &Path) -> io::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Read a bounded tail even when a background writer keeps appending.
pub fn read_tail(path: &Path, bytes: usize) -> io::Result<(Vec<u8>, bool)> {
    use std::io::{Seek, SeekFrom};
    if !std::fs::symlink_metadata(path)?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut file = std::fs::File::open(path)?;
    let start = file.metadata()?.len().saturating_sub(bytes as u64);
    file.seek(SeekFrom::Start(start))?;
    let mut tail = Vec::new();
    file.take(bytes as u64).read_to_end(&mut tail)?;
    Ok((tail, start > 0))
}

pub fn first_line(path: &Path) -> io::Result<Option<String>> {
    let reader = io::BufReader::new(std::fs::File::open(path)?);
    reader.lines().next().transpose()
}

/// Read exactly the saved byte count without allocating from an untrusted length or
/// requiring a later append to be complete UTF-8.
pub fn read_prefix(path: &Path, bytes: usize) -> io::Result<String> {
    let file = std::fs::File::open(path)?;
    let len = bytes as u64;
    if file.metadata()?.len() < len {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    let mut text = String::new();
    if file.take(len).read_to_string(&mut text)? != bytes {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(text)
}

pub fn exists(path: &Path) -> bool {
    path.exists()
}

pub fn is_dir(path: &Path) -> bool {
    path.is_dir()
}

/// A JSON file as `T`; `Ok(None)` when it does not exist. Errors name the file.
pub fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    let named = |e: io::Error| io::Error::new(e.kind(), format!("{}: {e}", path.display()));
    let Some(text) = read_string(path).map_err(named)? else {
        return Ok(None);
    };
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|e| named(e.into()))
}

pub fn write_json<T: serde::Serialize>(path: &Path, value: &T, access: Access) -> io::Result<()> {
    let json = serde_json::to_vec_pretty(value)?;
    write_atomic(path, &json, access)
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))
}

/// Writes a sibling temp file and renames it over the target, so a crash never leaves half a file.
pub fn write_atomic(path: &Path, bytes: &[u8], access: Access) -> io::Result<()> {
    ensure_parent(path)?;
    let (tmp, file) = create_temp(path, access)?;
    let written = fill(file, bytes, path, access).and_then(|()| std::fs::rename(&tmp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// A new file beside `path`, never one already there: not a leftover, not a planted link.
fn create_temp(path: &Path, access: Access) -> io::Result<(PathBuf, std::fs::File)> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    loop {
        let tmp = path.with_file_name(format!(
            "{name}.tmp-{}-{:08x}",
            std::process::id(),
            fastrand::u32(..)
        ));
        match open_new(&tmp, access) {
            Ok(file) => return Ok((tmp, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
}

fn fill(mut file: std::fs::File, bytes: &[u8], path: &Path, access: Access) -> io::Result<()> {
    // A replaced file keeps its mode bits (a script stays executable), set before any content
    // so the new one is never readable more widely than the old.
    if access == Access::Shared
        && let Ok(old) = std::fs::metadata(path)
    {
        file.set_permissions(old.permissions())?;
    }
    file.write_all(bytes)?;
    file.sync_all()
}

fn ensure_parent(path: &Path) -> io::Result<()> {
    match path.parent() {
        Some(dir) => std::fs::create_dir_all(dir),
        None => Ok(()),
    }
}

/// `path` with `/` separators, as tools show and match paths on every OS.
pub fn slashed(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// `path` with links, `.` and `..` resolved as far as it exists on disk; the part that does not
/// exist yet (a file about to be written) is appended as written.
pub fn canonical(path: &Path) -> PathBuf {
    let parts: Vec<Component> = path.components().collect();
    for split in (1..=parts.len()).rev() {
        let head: PathBuf = parts[..split].iter().collect();
        if let Ok(real) = std::fs::canonicalize(&head) {
            let mut out = without_verbatim(real);
            for part in &parts[split..] {
                match part {
                    Component::ParentDir => {
                        out.pop();
                    }
                    Component::CurDir => {}
                    other => out.push(other),
                }
            }
            return out;
        }
    }
    path.to_path_buf()
}

/// Windows answers `\\?\C:\…`; everything else here spells paths `C:\…`.
fn without_verbatim(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{unc}"))
    } else if let Some(local) = text.strip_prefix(r"\\?\") {
        PathBuf::from(local)
    } else {
        path
    }
}

/// Whether both paths name one existing file, with links and `..` resolved.
pub fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

pub fn read_bytes(path: &Path) -> io::Result<Vec<u8>> {
    std::fs::read(path)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Missing,
    File,
    Dir,
}

/// What is at `path`, following links. Only absence is `Missing`; an error that leaves it
/// unknown (no permission, say) is returned as the error it is.
pub fn kind(path: &Path) -> io::Result<Kind> {
    match std::fs::metadata(path) {
        Ok(m) if m.is_dir() => Ok(Kind::Dir),
        Ok(_) => Ok(Kind::File),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(Kind::Missing)
        }
        Err(e) => Err(e),
    }
}

/// A regular file's size and timestamp in one lookup, without following symlinks.
pub fn file_stats(path: &Path) -> Option<(u64, Option<std::time::SystemTime>)> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    meta.is_file().then(|| (meta.len(), meta.modified().ok()))
}

/// Last modification time, or `None` if the file is gone.
pub fn modified(path: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Size in bytes, or `None` if the file is gone.
pub fn size(path: &Path) -> Option<u64> {
    std::fs::metadata(path).map(|m| m.len()).ok()
}

pub struct Entry {
    pub name: String,
    pub is_dir: bool,
}

/// A directory's entries, sorted by name; a link to a directory counts as one.
pub fn list_dir(path: &Path) -> io::Result<Vec<Entry>> {
    let mut entries: Vec<Entry> = std::fs::read_dir(path)?
        .filter_map(Result::ok)
        .map(|e| Entry {
            name: e.file_name().to_string_lossy().into_owned(),
            is_dir: e
                .file_type()
                .is_ok_and(|t| t.is_dir() || (t.is_symlink() && e.path().is_dir())),
        })
        .collect();
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(entries)
}

/// A file created for appending, never one that was already there.
pub struct Appender(std::fs::File);

impl Appender {
    pub fn create(path: &Path, access: Access) -> io::Result<Self> {
        ensure_parent(path)?;
        open_new(path, access).map(Self)
    }

    pub fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.0.write_all(bytes)
    }
}

/// Appends one line, creating the file and its directory on first use.
pub fn append_line(path: &Path, line: &str) -> io::Result<()> {
    ensure_parent(path)?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all(format!("{line}\n").as_bytes())
}

pub fn make_dir(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)
}

/// Whether `path` itself is a symbolic link, not what it points to.
pub fn is_link(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

/// Moves `from` to `to`, copying then removing when they sit on different filesystems.
pub fn rename(from: &Path, to: &Path) -> io::Result<()> {
    match std::fs::rename(from, to) {
        Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {
            copy_all(from, to)?;
            remove_all(from)
        }
        moved => moved,
    }
}

/// Copies a file, or a directory and everything in it. `to` must not lie inside `from`.
pub fn copy_all(from: &Path, to: &Path) -> io::Result<()> {
    if !std::fs::metadata(from)?.is_dir() {
        return std::fs::copy(from, to).map(|_| ());
    }
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        copy_all(&entry.path(), &to.join(entry.file_name()))?;
    }
    Ok(())
}

/// Removes a file, or a directory and everything in it.
pub fn remove_all(path: &Path) -> io::Result<()> {
    if std::fs::symlink_metadata(path)?.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    }
}

/// `Ok(false)` when there was nothing to remove.
pub fn remove(path: &Path) -> io::Result<bool> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn open_new(path: &Path, access: Access) -> io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if access == Access::Private {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = access;
    options.open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_tails_only_read_regular_files_and_report_omitted_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log");
        assert!(read_tail(dir.path(), 3).is_err());
        std::fs::write(&path, b"").unwrap();
        assert_eq!(read_tail(&path, 3).unwrap(), (vec![], false));
        std::fs::write(&path, b"abcdef").unwrap();
        assert_eq!(read_tail(&path, 3).unwrap(), (b"def".to_vec(), true));
        assert_eq!(read_tail(&path, 6).unwrap(), (b"abcdef".to_vec(), false));
        #[cfg(unix)]
        {
            let link = dir.path().join("link");
            std::os::unix::fs::symlink(&path, &link).unwrap();
            assert!(read_tail(&link, 3).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_path_that_cannot_be_looked_at_is_not_called_missing() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::write(locked.join("a.txt"), "x").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let found = kind(&locked.join("a.txt"));
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        // SAFETY: a plain query. Root reads through permissions, so there it is simply a file.
        let root = unsafe { libc::geteuid() } == 0;
        assert!(
            root || found
                .as_ref()
                .is_err_and(|e| e.kind() == io::ErrorKind::PermissionDenied),
            "{found:?}"
        );
        assert_eq!(kind(&locked.join("gone")).unwrap(), Kind::Missing);
        assert_eq!(kind(&locked.join("a.txt/b")).unwrap(), Kind::Missing);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_a_directory_lists_as_one() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("real")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("real"), dir.path().join("link")).unwrap();
        let dirs: Vec<bool> = list_dir(dir.path())
            .unwrap()
            .iter()
            .map(|e| e.is_dir)
            .collect();
        assert_eq!(dirs, [true, true]);
    }

    #[test]
    fn prefix_and_header_ignore_an_incomplete_append() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log");
        write_atomic(&path, b"header\nabc\xc3", Access::Private).unwrap();
        assert_eq!(first_line(&path).unwrap().as_deref(), Some("header"));
        assert_eq!(read_prefix(&path, 10).unwrap(), "header\nabc");
        assert_eq!(
            read_prefix(&path, 11).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            read_prefix(&path, usize::MAX).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn missing_file_reads_as_none() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_string(&dir.path().join("nope.txt")).unwrap(), None);
    }

    #[test]
    fn json_files_round_trip_and_a_corrupt_one_names_itself() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        assert_eq!(read_json::<Vec<u32>>(&path).unwrap(), None);
        write_json(&path, &vec![1, 2], Access::Shared).unwrap();
        assert_eq!(read_json::<Vec<u32>>(&path).unwrap(), Some(vec![1, 2]));
        write_atomic(&path, b"{not json", Access::Shared).unwrap();
        let err = read_json::<Vec<u32>>(&path).unwrap_err().to_string();
        assert!(err.contains("state.json"), "{err}");
    }

    #[test]
    fn atomic_write_creates_parents_and_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a/b/c.json");
        write_atomic(&path, b"one", Access::Shared).unwrap();
        write_atomic(&path, b"two", Access::Private).unwrap();
        assert_eq!(read_string(&path).unwrap().as_deref(), Some("two"));
    }

    #[cfg(unix)]
    #[test]
    fn private_files_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key");
        write_atomic(&path, b"k", Access::Private).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn a_replaced_file_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.sh");
        write_atomic(&path, b"echo 1", Access::Shared).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        write_atomic(&path, b"echo 2", Access::Shared).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
    }

    #[test]
    fn a_failed_write_leaves_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("taken");
        std::fs::create_dir(&target).unwrap();
        std::fs::create_dir(target.join("inside")).unwrap();
        assert!(write_atomic(&target, b"x", Access::Shared).is_err());
        let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().flatten().collect();
        assert_eq!(left.len(), 1, "{left:?}");
    }

    #[test]
    fn append_and_remove() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s/log.jsonl");
        append_line(&path, "a").unwrap();
        append_line(&path, "b").unwrap();
        assert_eq!(read_string(&path).unwrap().as_deref(), Some("a\nb\n"));
        assert!(remove(&path).unwrap());
        assert!(!remove(&path).unwrap());
    }
}
