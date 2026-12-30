//! Stage independent copies; only the input directory, not its private parent, is mounted.

use std::fs::{self, File, Metadata};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Component, Path};

use tokio_util::sync::CancellationToken;

use crate::config::{limits, paths::Paths};
use crate::io::{fs::slashed, search::cache};
use crate::permission::catalog;
use crate::permission::rule::{self, Action, Rule};

pub(super) fn copy(
    paths: &Paths,
    rules: &[Rule],
    dest: &Path,
    cancel: &CancellationToken,
) -> io::Result<()> {
    let tools = &limits::get().tools;
    copy_limited(
        paths,
        rules,
        dest,
        cancel,
        tools.isolation_bytes.value,
        tools.isolation_files.value,
    )
}

fn check(cancel: &CancellationToken) -> io::Result<()> {
    if cancel.is_cancelled() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    Ok(())
}

fn oversize() -> io::Error {
    io::Error::new(io::ErrorKind::FileTooLarge, super::DATA.oversize.clone())
}

fn allowed(relative: &Path, rules: &[Rule]) -> bool {
    if !relative.components().all(|part| {
        matches!(part, Component::Normal(name) if name.to_str().is_some_and(|s| {
            !s.starts_with('.') && !s.contains('\\')
        }))
    }) {
        return false;
    }
    relative.ancestors().all(|path| {
        let shown = if path.as_os_str().is_empty() {
            ".".to_owned()
        } else {
            slashed(path)
        };
        [catalog::READ, catalog::SEARCH].iter().all(|permission| {
            let action = rule::evaluate(rules, permission.name, &shown);
            if path == relative {
                action == Action::Allow
            } else {
                action != Action::Deny
            }
        })
    })
}

fn copy_limited(
    paths: &Paths,
    rules: &[Rule],
    dest: &Path,
    cancel: &CancellationToken,
    mut bytes: u64,
    mut files: usize,
) -> io::Result<()> {
    check(cancel)?;
    if !cache::plain_dir(&paths.project) || !cache::plain_dir(dest) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let root = fs::canonicalize(&paths.project)?;
    let dest = fs::canonicalize(dest)?;
    if root == dest || fs::read_dir(&dest)?.next().is_some() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let home = match fs::canonicalize(&paths.home) {
        Ok(path) => Some(path),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    #[cfg(unix)]
    directory_mode(&dest)?;
    for entry in cache::project_files(&root) {
        check(cancel)?;
        let path = entry.path();
        let Ok(relative) = path.strip_prefix(&root) else {
            continue;
        };
        if path.starts_with(&dest)
            || home.as_ref().is_some_and(|dir| path.starts_with(dir))
            || !allowed(relative, rules)
            || !cache::regular(path)
        {
            continue;
        }
        let file = open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() || !single_link(&file, &meta)? || !cache::regular(path) {
            continue;
        }
        files = files.checked_sub(1).ok_or_else(oversize)?;
        bytes = bytes.checked_sub(meta.len()).ok_or_else(oversize)?;
        let mut dir = dest.clone();
        for part in relative.parent().ok_or(io::ErrorKind::InvalidInput)? {
            dir.push(part);
            match fs::create_dir(&dir) {
                Ok(()) => {
                    #[cfg(unix)]
                    directory_mode(&dir)?;
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && cache::plain_dir(&dir) => {}
                Err(e) => return Err(e),
            }
        }
        let mut output = File::create_new(dest.join(relative))?;
        transfer(file, &mut output, meta.len(), cancel)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = 0o444 | (meta.permissions().mode() & 0o111);
            output.set_permissions(fs::Permissions::from_mode(mode))?;
        }
    }
    check(cancel)
}

#[cfg(unix)]
fn directory_mode(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
}

fn transfer(
    file: File,
    output: &mut File,
    mut left: u64,
    cancel: &CancellationToken,
) -> io::Result<()> {
    // Probe one byte past the advertised length, but never write that byte.
    let mut reader = BufReader::new(file.take(left.saturating_add(1)));
    loop {
        check(cancel)?;
        let chunk = reader.fill_buf()?;
        let n = chunk.len();
        if n == 0 {
            return if left == 0 {
                Ok(())
            } else {
                Err(io::ErrorKind::UnexpectedEof.into())
            };
        }
        left = left.checked_sub(n as u64).ok_or_else(oversize)?;
        output.write_all(chunk)?;
        reader.consume(n);
    }
}

#[cfg(unix)]
fn open(path: &Path) -> io::Result<File> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;

    // O_NOFOLLOW alone covers only the leaf. Pin each parent while opening its child.
    let mut file = File::open("/")?;
    let mut parts = path
        .strip_prefix("/")
        .map_err(|_| io::ErrorKind::InvalidInput)?
        .iter()
        .peekable();
    while let Some(part) = parts.next() {
        let name = CString::new(part.as_bytes())?;
        let mut flags = libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK;
        if parts.peek().is_some() {
            flags |= libc::O_DIRECTORY;
        }
        // SAFETY: file and the terminated, single-component name live through openat.
        let fd = unsafe { libc::openat(file.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openat returned a new descriptor owned only here.
        file = unsafe { File::from_raw_fd(fd) };
    }
    Ok(file)
}

#[cfg(unix)]
fn single_link(_: &File, meta: &Metadata) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    Ok(meta.nlink() == 1)
}

#[cfg(windows)]
fn open(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    // FILE_FLAG_OPEN_REPARSE_POINT; don't share deletion while checking the handle.
    File::options()
        .read(true)
        .custom_flags(0x0020_0000)
        .share_mode(3)
        .open(path)
}

#[cfg(windows)]
fn single_link(file: &File, meta: &Metadata) -> io::Result<bool> {
    use std::os::windows::fs::MetadataExt;
    use std::os::windows::io::{AsRawHandle, RawHandle};

    #[repr(C)]
    #[derive(Default)]
    struct FileStandardInfo {
        allocation_size: i64,
        end_of_file: i64,
        links: u32,
        delete_pending: u8,
        directory: u8,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandleEx(
            handle: RawHandle,
            class: i32,
            info: *mut FileStandardInfo,
            size: u32,
        ) -> i32;
    }
    let mut info = FileStandardInfo::default();
    // SAFETY: class 1 requests FILE_STANDARD_INFO; the handle and output are live.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            1,
            &mut info,
            size_of::<FileStandardInfo>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info.links == 1 && meta.file_attributes() & 0x400 == 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn fixture() -> (tempfile::TempDir, Paths, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let root = base.join("project");
        let dest = base.join("input");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&dest).unwrap();
        (temp, Paths::at(root.join("state"), root), dest)
    }

    fn rule(permission: &str, pattern: &str, action: Action) -> Rule {
        Rule {
            permission: permission.into(),
            pattern: pattern.into(),
            action,
        }
    }

    #[test]
    fn stages_only_visible_allowed_files_outside_home() {
        let (_temp, paths, dest) = fixture();
        let omitted = [
            ".env",
            ".git/config",
            "src/.crowbot/config.toml",
            "src/ignored",
            "src/private",
            "blocked/sub/file",
            "state/auth.json",
        ];
        for name in omitted.into_iter().chain(["src/public"]) {
            let path = paths.project.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, name).unwrap();
        }
        fs::write(paths.project.join(".gitignore"), "src/ignored\n!.env\n").unwrap();
        let rules = [
            rule("read", "*", Action::Allow),
            rule("search", "*", Action::Allow),
            rule("read", "src/private", Action::Ask),
            rule("search", "blocked", Action::Deny),
        ];
        assert!(!allowed(Path::new("src/public"), &rules[..1]));
        assert!(!allowed(Path::new("src/public"), &rules[1..2]));
        copy(&paths, &rules, &dest, &CancellationToken::new()).unwrap();
        assert_eq!(fs::read(dest.join("src/public")).unwrap(), b"src/public");
        for name in omitted {
            assert!(!dest.join(name).exists(), "{name}");
        }
    }

    #[test]
    fn count_and_combined_bytes_are_inclusive_limits() {
        for (bytes, files) in [(3, 2), (4, 1), (4, 2)] {
            let (_temp, paths, dest) = fixture();
            for name in ["a", "b"] {
                fs::write(paths.project.join(name), b"ab").unwrap();
            }
            let result = copy_limited(
                &paths,
                &[rule("*", "*", Action::Allow)],
                &dest,
                &CancellationToken::new(),
                bytes,
                files,
            );
            if bytes == 4 && files == 2 {
                result.unwrap();
            } else {
                assert_eq!(result.unwrap_err().to_string(), super::super::DATA.oversize);
                assert_eq!(fs::read_dir(&dest).unwrap().count(), 1);
            }
        }
    }

    #[test]
    fn cancellation_stops_even_an_empty_walk() {
        let (_temp, paths, dest) = fixture();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let error = copy(&paths, &[], &dest, &cancel).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    }

    #[cfg(unix)]
    #[test]
    fn skips_links_and_sockets_and_sets_modes_only_on_copies() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        use std::os::unix::net::UnixListener;

        let (_temp, paths, dest) = fixture();
        let root = &paths.project;
        fs::create_dir(&paths.home).unwrap();
        let key = paths.auth();
        fs::write(&key, b"private").unwrap();
        symlink(&key, root.join("link")).unwrap();
        symlink(&paths.home, root.join("alias")).unwrap();
        fs::hard_link(&key, root.join("hard")).unwrap();
        let _socket = UnixListener::bind(root.join("sock")).unwrap();
        let script = root.join("bin/run");
        fs::create_dir(root.join("bin")).unwrap();
        fs::write(&script, b"run").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o4701)).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        let before = mode(&script);
        let rules = [rule("*", "*", Action::Allow)];
        copy(&paths, &rules, &dest, &CancellationToken::new()).unwrap();
        assert_eq!(fs::read_dir(&dest).unwrap().count(), 1);
        assert_eq!(mode(&dest), 0o755);
        assert_eq!(mode(&dest.join("bin")), 0o755);
        assert_eq!(mode(&dest.join("bin/run")), 0o545);
        assert_eq!(mode(&script), before);
    }
}
