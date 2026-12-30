//! Local cache maintenance. Only the known catalog and flat decompiler answer files are owned.

use std::fs::{self, Metadata};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use ignore::WalkBuilder;

use crate::config::{paths::Paths, settings::Cache};
use crate::io::clock;

fn linked(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // FILE_ATTRIBUTE_REPARSE_POINT includes junctions, not just symlinks.
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    meta.is_symlink()
}

pub(super) fn plain_file(meta: &Metadata) -> bool {
    meta.is_file() && !linked(meta)
}

pub(crate) fn plain_dir(path: &Path) -> bool {
    let mut current = PathBuf::new();
    for part in path.components() {
        current.push(part);
        match part {
            Component::Prefix(_) | Component::RootDir | Component::CurDir => continue,
            Component::ParentDir => return false,
            Component::Normal(_) => {}
        }
        if !fs::symlink_metadata(&current).is_ok_and(|m| m.is_dir() && !linked(&m)) {
            return false;
        }
    }
    !path.as_os_str().is_empty()
}

pub(crate) fn regular(path: &Path) -> bool {
    path.parent().is_some_and(plain_dir) && fs::symlink_metadata(path).is_ok_and(|m| plain_file(&m))
}

// A walk also opens ignore files implicitly. Never consult parent/global git config or
// descend into a directory whose local ignore files could redirect those reads.
fn safe_ignores(dir: &Path) -> bool {
    [".ignore", ".gitignore", ".git"].iter().all(|name| {
        match fs::symlink_metadata(dir.join(name)) {
            Ok(m) => !linked(&m) && (m.is_file() || (*name == ".git" && m.is_dir())),
            Err(e) => e.kind() == io::ErrorKind::NotFound,
        }
    })
}

pub(crate) fn project_files(root: &Path) -> impl Iterator<Item = ignore::DirEntry> {
    safe_ignores(root)
        .then(|| {
            WalkBuilder::new(root)
                .parents(false)
                .git_global(false)
                .git_exclude(false)
                .require_git(false)
                .follow_links(false)
                .filter_entry(|entry| {
                    fs::symlink_metadata(entry.path())
                        .is_ok_and(|m| !linked(&m) && (!m.is_dir() || safe_ignores(entry.path())))
                })
                .build()
        })
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_some_and(|t| t.is_file()))
}

#[derive(Default)]
pub(crate) struct Status {
    pub models: u64,
    pub answers: usize,
    pub bytes: u64,
    pub removed: usize,
    pub skipped: usize,
}

struct Entry {
    path: PathBuf,
    bytes: u64,
    modified: Option<SystemTime>,
}

fn answer(name: &str) -> bool {
    name.strip_suffix(".txt").is_some_and(|hash| {
        hash.len() == 32 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn entry(path: PathBuf) -> Option<Entry> {
    let meta = fs::symlink_metadata(&path).ok()?;
    plain_file(&meta).then(|| Entry {
        path,
        bytes: meta.len(),
        modified: meta.modified().ok(),
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Operation {
    Status,
    Clear,
    Prune,
}

pub(crate) fn maintain(paths: &Paths, config: &Cache, op: Operation) -> Status {
    let mut status = Status::default();
    let catalog = paths.models_cache();
    let mut files = Vec::new();
    if catalog.parent().is_some_and(plain_dir)
        && let Some(model) = entry(catalog.clone())
    {
        files.push(model);
    }
    let dir = paths.decompile_cache();
    if plain_dir(&dir) {
        match fs::read_dir(&dir) {
            Ok(items) => {
                for item in items {
                    let Ok(item) = item else {
                        status.skipped += 1;
                        continue;
                    };
                    if !item.file_name().to_str().is_some_and(answer) {
                        continue;
                    }
                    if let Some(file) = entry(item.path()) {
                        files.push(file);
                    } else {
                        status.skipped += 1;
                    }
                }
            }
            Err(_) => status.skipped += 1,
        }
    }
    let mut total: u128 = files.iter().map(|f| u128::from(f.bytes)).sum();
    let budget = (config.max_size_mb as u128) << 20;
    let ttl = i64::try_from(config.retention_days.saturating_mul(86_400)).unwrap_or(i64::MAX);
    let now = clock::now();
    if op == Operation::Prune {
        files.sort_by(|a, b| (a.modified, &a.path).cmp(&(b.modified, &b.path)));
    }
    for file in files {
        let expired = file
            .modified
            .and_then(|t| jiff::Timestamp::try_from(t).ok())
            .is_some_and(|time| now.duration_since(time).as_secs() >= ttl);
        if op == Operation::Clear || op == Operation::Prune && (expired || total > budget) {
            // CEILING: rechecking narrows but cannot close concurrent path-swap races.
            // Use handle-relative no-follow operations on platforms that provide them.
            if regular(&file.path)
                && crate::io::fs::file_stats(&file.path) == Some((file.bytes, file.modified))
                && fs::remove_file(&file.path).is_ok()
            {
                status.removed += 1;
                total -= u128::from(file.bytes);
                continue;
            }
            status.skipped += 1;
        }
        if file.path == catalog {
            status.models = file.bytes;
        } else {
            status.answers += 1;
            status.bytes = status.bytes.saturating_add(file.bytes);
        }
    }
    status
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::fs::{Access, write_atomic};

    fn config() -> Cache {
        Cache {
            enabled: true,
            max_size_mb: 1,
            retention_days: 14,
        }
    }

    #[test]
    fn prune_by_age_then_combined_size_and_clear_only_known_files() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().to_path_buf(), dir.path().to_path_buf());
        let catalog = paths.models_cache();
        let answers = paths.decompile_cache();
        let old = answers.join(format!("{}.txt", "a".repeat(32)));
        let large = answers.join(format!("{}.txt", "b".repeat(32)));
        let keep = [
            answers.join("notes.txt"),
            answers.join("a.txt"),
            answers.join("nested").join(old.file_name().unwrap()),
            paths.zword_store().join(old.file_name().unwrap()),
            paths.auth(),
        ];
        for path in keep.iter().chain([&old, &catalog]) {
            write_atomic(path, b"x", Access::Private).unwrap();
        }
        fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
        assert_eq!(maintain(&paths, &config(), Operation::Status).answers, 1);
        assert_eq!(maintain(&paths, &config(), Operation::Prune).removed, 1);
        assert!(!old.exists());
        write_atomic(&large, &vec![0; 1 << 20], Access::Private).unwrap();
        assert_eq!(maintain(&paths, &config(), Operation::Prune).removed, 1);
        assert_eq!(maintain(&paths, &config(), Operation::Clear).removed, 1);
        assert!(!catalog.exists() && !large.exists());
        assert!(keep.iter().all(|p| p.is_file()));
    }

    #[cfg(unix)]
    #[test]
    fn links_in_the_file_directory_or_home_are_not_followed() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().join("home"), dir.path().to_path_buf());
        let target = dir.path().join("real");
        let answer = target.join(format!("{}.txt", "a".repeat(32)));
        write_atomic(&answer, b"preserve", Access::Private).unwrap();
        fs::create_dir_all(paths.models_cache().parent().unwrap()).unwrap();
        symlink(&answer, paths.models_cache()).unwrap();
        symlink(&target, paths.decompile_cache()).unwrap();
        assert_eq!(maintain(&paths, &config(), Operation::Clear).removed, 0);
        assert!(answer.exists() && paths.models_cache().is_symlink());
        assert!(paths.decompile_cache().is_symlink());
        fs::remove_file(paths.models_cache()).unwrap();
        write_atomic(&paths.models_cache(), b"catalog", Access::Private).unwrap();
        let alias = dir.path().join("alias");
        symlink(&paths.home, &alias).unwrap();
        let linked = Paths::at(alias, paths.project.clone());
        assert_eq!(maintain(&linked, &config(), Operation::Clear).removed, 0);
        assert!(paths.models_cache().exists());
        assert!(super::super::symbols::rebuild(&linked.home).is_none());
    }
}
