//! This project's sessions on disk.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::config::limits;
use crate::config::paths::Paths;
use crate::conversation::message::{Message, Part};
use crate::io;
use crate::io::fs::Access;
use crate::io::search::cache::{plain_dir, regular};
use crate::session::{entry::Entry, reader};

/// One session as a list of them shows it.
#[derive(Clone)]
pub struct Summary {
    pub path: PathBuf,
    pub modified: Option<Timestamp>,
    /// The first prompt of its current branch.
    pub first_prompt: String,
    pub prompts: usize,
}

/// What the list needs from a session file, kept beside the files so an unchanged one is not read
/// again: its size and write time say whether it still holds.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Index {
    #[serde(default)]
    files: Vec<Indexed>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Indexed {
    file: String,
    size: u64,
    modified_ms: u64,
    first_prompt: String,
    prompts: usize,
}

const INDEX: &str = ".list.json";

/// This project's sessions that say something, newest first, at most `session.resume_list`.
pub fn list(paths: &Paths) -> Vec<Summary> {
    let files = visible(paths);
    let dir = paths.sessions_dir();
    let index_path = dir.join(INDEX);
    let cacheable = plain_dir(&dir)
        && !io::fs::is_link(&index_path)
        && (!io::fs::exists(&index_path) || regular(&index_path));
    let old: Index = if cacheable {
        io::fs::read_json(&index_path)
            .ok()
            .flatten()
            .unwrap_or_default()
    } else {
        Index::default()
    };
    let by_name: HashMap<_, _> = old.files.iter().map(|e| (e.file.as_str(), e)).collect();
    let mut entries = Vec::new();
    let mut summaries = Vec::new();
    for SessionFile {
        path,
        key: file,
        size,
        modified,
        ..
    } in files
    {
        let modified_ms = stamp(modified);
        let cached = by_name
            .get(file.as_str())
            .filter(|e| e.size == size && e.modified_ms == modified_ms);
        let (first_prompt, prompts) = match cached {
            Some(entry) => (entry.first_prompt.clone(), entry.prompts),
            None => {
                let Some(text) = io::fs::read_string(&path).ok().flatten() else {
                    continue;
                };
                let messages = reader::messages(&text);
                let mut prompts = messages.iter().filter_map(|m| match m {
                    Message::User { parts } => Some(parts),
                    _ => None,
                });
                let Some(first) = prompts.next() else {
                    continue;
                };
                (Part::text_of(first), 1 + prompts.count())
            }
        };
        entries.push(Indexed {
            file,
            size,
            modified_ms,
            first_prompt: first_prompt.clone(),
            prompts,
        });
        summaries.push(Summary {
            modified: modified.and_then(|t| Timestamp::try_from(t).ok()),
            path,
            first_prompt,
            prompts,
        });
    }
    let index = Index { files: entries };
    if cacheable && index != old && !index.files.is_empty() {
        let _ = io::fs::write_json(&index_path, &index, Access::Private);
    }
    summaries
        .into_iter()
        .take(limits::get().session.resume_list.value)
        .collect()
}

fn stamp(time: Option<SystemTime>) -> u64 {
    time.and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as u64)
}

struct SessionFile {
    path: PathBuf,
    archived: bool,
    key: String,
    size: u64,
    modified: Option<SystemTime>,
}

pub(crate) fn project_header(project: &Path, line: &str) -> bool {
    matches!(
        serde_json::from_str::<Entry>(line),
        Ok(Entry::Session { cwd, parent: None, .. }) if Path::new(&cwd) == project
    )
}

// Legacy slugs can be shared, so even legacy markers live in the hashed project folder.
fn marker(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!(".archived-{id}"))
}

fn files(paths: &Paths) -> Vec<SessionFile> {
    let mut files = Vec::new();
    let current = paths.sessions_dir();
    let has_markers = plain_dir(&current);
    for dir in [&current, &paths.legacy_sessions_dir()] {
        let legacy = dir != &current;
        if !plain_dir(dir) {
            continue;
        }
        for entry in io::fs::list_dir(dir).unwrap_or_default() {
            let Some(id) = entry.name.strip_suffix(".jsonl") else {
                continue;
            };
            let path = dir.join(&entry.name);
            if entry.is_dir || !regular(&path) {
                continue;
            }
            let Some((size, modified)) = io::fs::file_stats(&path) else {
                continue;
            };
            // Verify ownership even for a cache hit or a file copied into the new folder.
            let Ok(Some(line)) = io::fs::first_line(&path) else {
                continue;
            };
            if !project_header(&paths.project, &line) {
                continue;
            }
            let archived = has_markers && valid_id(id) && is_marker(&marker(&current, id));
            let key = if legacy {
                format!("legacy/{}", entry.name)
            } else {
                entry.name
            };
            files.push(SessionFile {
                path,
                archived,
                key,
                size,
                modified,
            });
        }
    }
    files
}

fn visible(paths: &Paths) -> Vec<SessionFile> {
    let mut files = files(paths);
    files.retain(|file| !file.archived);
    files.sort_by_key(|file| Reverse(file.modified));
    files
}

/// Read-only discovery for history. Filter before applying the recent-session limit.
pub(crate) fn history_files(paths: &Paths) -> impl Iterator<Item = (Option<SystemTime>, PathBuf)> {
    visible(paths)
        .into_iter()
        .take(limits::get().session.resume_list.value)
        .map(|file| (file.modified, file.path))
}

/// The session file written to last, if this project has one.
pub fn latest(paths: &Paths) -> Option<PathBuf> {
    files(paths)
        .into_iter()
        .filter(|file| !file.archived)
        .max_by_key(|file| file.modified)
        .map(|file| file.path)
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn is_marker(path: &Path) -> bool {
    matches!(io::fs::file_stats(path), Some((0, _))) && regular(path)
}

pub(crate) fn archived(paths: &Paths) -> Vec<String> {
    let mut ids: Vec<_> = files(paths)
        .into_iter()
        .filter(|file| file.archived)
        .filter_map(|file| file.path.file_stem()?.to_str().map(str::to_owned))
        .collect();
    ids.sort_unstable_by(|a, b| b.cmp(a));
    ids
}

/// Only empty, exclusively created markers are ours. Never rewrite a log or the resume index.
pub(crate) fn set_archived(paths: &Paths, id: &str, save: bool) -> std::io::Result<bool> {
    if !valid_id(id) {
        return Ok(false);
    }
    let mut matches = files(paths)
        .into_iter()
        .filter(|f| f.path.file_stem().and_then(|s| s.to_str()) == Some(id));
    let Some(file) = matches.next() else {
        return Ok(false);
    };
    if matches.next().is_some() || file.archived == save {
        return Ok(false);
    }
    let dir = paths.sessions_dir();
    let mark = marker(&dir, id);
    if save {
        // A project with only legacy sessions may not have a new folder yet.
        if !plain_dir(&dir) {
            if !dir.parent().is_some_and(plain_dir) || io::fs::is_link(&dir) {
                return Ok(false);
            }
            io::fs::make_dir(&dir)?;
            if !plain_dir(&dir) {
                return Ok(false);
            }
        }
        io::fs::Appender::create(&mark, Access::Private)?;
        Ok(true)
    } else {
        Ok(plain_dir(&dir) && is_marker(&mark) && io::fs::remove(&mark)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::transcript::Transcript;

    #[test]
    fn legacy_sessions_are_filtered_by_header_without_moving_or_reindexing_the_old_folder() {
        let root = tempfile::tempdir().unwrap();
        let long = "x".repeat(limits::get().session.slug_chars.value);
        let a = Paths::at(root.path().into(), format!("{long}/a").into());
        let b = Paths::at(root.path().into(), format!("{long}/b").into());
        let dir = a.legacy_sessions_dir();
        assert_eq!(dir, b.legacy_sessions_dir());
        io::fs::make_dir(&dir).unwrap();
        let legacy = |paths: &Paths, prompt: &str| {
            let mut session = Transcript::create(paths);
            session.push(Message::user_text(prompt)).unwrap();
            let path = dir.join(session.file().file_name().unwrap());
            io::fs::rename(session.file(), &path).unwrap();
            path
        };
        let one = legacy(&a, "one");
        assert_eq!(latest(&b), None);
        assert!(list(&b).is_empty());
        let two = legacy(&b, "two");
        io::fs::write_atomic(&dir.join(INDEX), b"old", Access::Private).unwrap();
        io::fs::append_line(&dir.join("bad.jsonl"), "bad header").unwrap();
        for (paths, path, prompt) in [(&a, &one, "one"), (&b, &two, "two")] {
            assert_eq!(latest(paths).as_ref(), Some(path));
            let listed = list(paths);
            assert_eq!(listed.len(), 1);
            assert_eq!(&listed[0].path, path);
            assert_eq!(listed[0].first_prompt, prompt);
            assert_eq!(list(paths)[0].first_prompt, prompt);
            assert!(io::fs::exists(path));
        }
        let mut new = Transcript::create(&a);
        new.push(Message::user_text("three")).unwrap();
        assert_eq!(list(&a).len(), 2);
        assert_eq!(list(&b).len(), 1);
        assert_eq!(io::fs::read_bytes(&dir.join(INDEX)).unwrap(), b"old");
    }

    #[test]
    fn archive_requires_one_owned_top_level_log_and_a_safe_id() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::at(root.path().into(), "a/b".into());
        let other = Paths::at(root.path().into(), "a-b".into());
        let mut session = Transcript::create(&paths);
        session.push(Message::user_text("one")).unwrap();
        let id = session.id();
        let legacy = paths.legacy_sessions_dir();
        io::fs::make_dir(&legacy).unwrap();
        let copy = legacy.join(session.file().file_name().unwrap());
        io::fs::copy_all(session.file(), &copy).unwrap();
        assert!(!set_archived(&paths, id, true).unwrap());
        io::fs::remove_all(&paths.sessions_dir()).unwrap();
        assert!(set_archived(&paths, id, true).unwrap());
        assert!(archived(&other).is_empty());
        assert!(!set_archived(&other, id, true).unwrap());
        assert!(!set_archived(&other, id, false).unwrap());
        assert!(set_archived(&paths, id, false).unwrap());
        assert_eq!(latest(&paths).as_ref(), Some(&copy));
        io::fs::make_dir(&other.sessions_dir()).unwrap();
        let foreign = other.sessions_dir().join(copy.file_name().unwrap());
        io::fs::copy_all(&copy, &foreign).unwrap();
        assert_eq!(latest(&other), None);
        assert!(!set_archived(&other, id, true).unwrap());
        for bad in ["", "..", "../id", "a/b", r"a\b", "id.jsonl", "C:id"] {
            assert!(!set_archived(&paths, bad, true).unwrap());
        }
        let mark = marker(&paths.sessions_dir(), id);
        io::fs::write_atomic(&mark, b"other data", Access::Private).unwrap();
        assert!(!set_archived(&paths, id, false).unwrap());
        assert!(set_archived(&paths, id, true).is_err());
        assert_eq!(io::fs::read_bytes(&mark).unwrap(), b"other data");
    }

    #[cfg(unix)]
    #[test]
    fn archive_ignores_linked_logs_markers_and_ancestors() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::at(root.path().join("home"), root.path().into());
        let mut session = Transcript::create(&paths);
        session.push(Message::user_text("one")).unwrap();
        let id = session.id();
        let dir = paths.sessions_dir();
        symlink(session.file(), dir.join("link.jsonl")).unwrap();
        assert!(!set_archived(&paths, "link", true).unwrap());
        let linked = Paths::at(root.path().join("linked"), paths.project.clone());
        symlink(&paths.home, &linked.home).unwrap();
        assert!(!set_archived(&linked, id, true).unwrap());
        let target = root.path().join("empty");
        io::fs::write_atomic(&target, b"", Access::Private).unwrap();
        let mark = marker(&dir, id);
        symlink(&target, &mark).unwrap();
        assert!(set_archived(&paths, id, true).is_err());
        assert!(!set_archived(&paths, id, false).unwrap());
        assert!(io::fs::is_link(&mark));
        assert!(io::fs::exists(&target));
        assert_eq!(latest(&paths).as_deref(), session.path());
    }

    #[test]
    fn the_latest_is_the_one_written_to_last() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::at(root.path().join("home"), root.path().into());
        assert_eq!(latest(&paths), None);
        let mut older = Transcript::create(&paths);
        older.push(Message::user_text("one")).unwrap();
        let mut newer = Transcript::create(&paths);
        newer.push(Message::user_text("two")).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        older.push(Message::user_text("three")).unwrap();
        assert_eq!(latest(&paths).as_deref(), older.path());

        let listed = list(&paths);
        assert_eq!(listed.len(), 2);
        assert_eq!(Some(listed[0].path.as_path()), older.path());
        assert_eq!(
            (listed[0].first_prompt.as_str(), listed[0].prompts),
            ("one", 2)
        );
        assert_eq!(listed[1].first_prompt, "two");
    }

    #[test]
    fn an_index_skips_rereading_and_notices_changed_files() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::at(root.path().join("home"), root.path().into());
        let mut session = Transcript::create(&paths);
        session.push(Message::user_text("one")).unwrap();
        assert_eq!(list(&paths).len(), 1);
        assert!(crate::io::fs::exists(&paths.sessions_dir().join(INDEX)));
        session.push(Message::user_text("two")).unwrap();
        let listed = list(&paths);
        assert_eq!(listed[0].prompts, 2);
        assert_eq!(listed[0].first_prompt, "one");
    }
}
