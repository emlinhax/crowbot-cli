//! Incremental declaration index. Only files seen on this walk can contribute results.

mod watch;

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::SystemTime;

use serde::Deserialize;
use sha2::{Digest, Sha256};
use syntect::parsing::{Regex, Region};
use tokio_util::sync::CancellationToken;

use super::{Recent, SearchError, cache, off_thread, walk_files};
use crate::config::limits::{self, ToolLimits};
use crate::data;
use crate::text::shorten;

static LANGUAGES: LazyLock<Vec<Language>> = data::load!("tools/symbols.toml", "language");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Language {
    extensions: Vec<String>,
    pattern: Regex,
}

#[derive(Clone)]
pub struct Declaration {
    pub line: usize,
    pub kind: String,
    pub name: String,
}

pub struct Results {
    pub files: usize,
    pub skipped: usize,
    pub partial: bool,
    pub matches: usize,
    pub hits: Vec<(PathBuf, Declaration)>,
}

#[derive(PartialEq, Eq)]
struct Stamp {
    modified: SystemTime,
    bytes: u64,
    #[cfg(unix)]
    change: (u64, u64, i64, i64),
    #[cfg(not(unix))]
    created: Option<SystemTime>,
}

fn stamp(meta: &std::fs::Metadata) -> Option<Stamp> {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    Some(Stamp {
        modified: meta.modified().ok()?,
        bytes: meta.len(),
        #[cfg(unix)]
        change: (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()),
        #[cfg(not(unix))]
        created: meta.created().ok(),
    })
}

struct Source {
    stamp: Option<Stamp>,
    digest: [u8; 32],
    declarations: Vec<Declaration>,
}

type Index = BTreeMap<PathBuf, Source>;

#[derive(Default)]
struct Project {
    index: Index,
    cursor: Option<PathBuf>,
}

static PROJECTS: Recent<PathBuf, Mutex<Project>> = Recent::new();

// A narrowed search has its own root so refreshing it never discards the full project.
fn project(root: &PathBuf) -> Arc<Mutex<Project>> {
    PROJECTS.get(root).unwrap_or_else(|| {
        PROJECTS.insert(
            root.clone(),
            Mutex::default(),
            limits::get().tools.symbol_index_projects.value,
        )
    })
}

pub(crate) fn counts(root: &Path) -> (usize, usize) {
    let projects: Vec<_> = PROJECTS
        .0
        .lock()
        .unwrap()
        .iter()
        .filter(|(path, _)| path.starts_with(root))
        .map(|(_, index)| index.clone())
        .collect();
    let mut files = 0;
    let mut entries = 0;
    for index in projects {
        let project = index.lock().unwrap();
        let index = &project.index;
        files += index.len();
        entries += index.values().map(|s| s.declarations.len()).sum::<usize>();
    }
    (files, entries)
}

pub(crate) fn clear(root: &Path) {
    PROJECTS
        .0
        .lock()
        .unwrap()
        .retain(|(path, _)| !path.starts_with(root));
}

pub(crate) fn rebuild(root: &Path) -> Option<Results> {
    if !cache::plain_dir(root) {
        return None;
    }
    let root = crate::io::fs::canonical(root);
    clear(&root);
    lookup(&root, "", &CancellationToken::new(), true)
}

pub async fn search(
    root: PathBuf,
    query: String,
    cancel: CancellationToken,
) -> Result<Option<Results>, SearchError> {
    off_thread(move || Ok(lookup(&root, &query, &cancel, false))).await
}

fn lookup(
    root: &PathBuf,
    query: &str,
    cancel: &CancellationToken,
    rebuilding: bool,
) -> Option<Results> {
    let project = project(root);
    let results = refresh(
        &mut project.lock().unwrap().index,
        root,
        query,
        &limits::get().tools,
        cancel,
        rebuilding,
    )?;
    if results.files != 0 {
        watch::start();
    }
    Some(results)
}

fn refresh(
    index: &mut Index,
    root: &Path,
    query: &str,
    limits: &ToolLimits,
    cancel: &CancellationToken,
    rebuilding: bool,
) -> Option<Results> {
    let mut current = Index::new();
    let mut skipped = 0;
    let mut partial = false;
    let mut room = limits.symbol_index_entries.value;
    let files: Box<dyn Iterator<Item = ignore::DirEntry> + '_> = if rebuilding {
        Box::new(cache::project_files(root))
    } else {
        Box::new(walk_files(root))
    };
    for entry in files {
        if cancel.is_cancelled() {
            return None;
        }
        let path = entry.path();
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        let Some(language) = LANGUAGES
            .iter()
            .find(|l| l.extensions.iter().any(|e| ext.eq_ignore_ascii_case(e)))
        else {
            continue;
        };
        if current.len() + skipped >= limits.symbol_index_files.value || room == 0 {
            partial = true;
            break;
        }
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            skipped += 1;
            continue;
        };
        if !cache::plain_file(&meta) || meta.len() > limits.symbol_file_bytes.value as u64 {
            skipped += 1;
            continue;
        }
        let before = stamp(&meta);
        let cached = index
            .remove(path)
            .filter(|old| before.is_some() && old.stamp == before);
        let mut source = if let Some(old) = cached {
            old
        } else {
            let Some(text) = read_source(path, before.as_ref(), limits.symbol_file_bytes.value)
            else {
                skipped += 1;
                continue;
            };
            let declarations = scan(&text, language, limits, room);
            // Don't publish a scan under a stale key if the file changed while reading.
            let after = std::fs::symlink_metadata(path).ok();
            if !after.as_ref().is_some_and(cache::plain_file)
                || after.as_ref().and_then(stamp) != before
            {
                skipped += 1;
                continue;
            }
            Source {
                stamp: before,
                digest: Sha256::digest(text.as_bytes()).into(),
                declarations,
            }
        };
        if source.declarations.len() > room {
            source.declarations.truncate(room);
            // A wider budget on a later walk must re-scan the last, incomplete file.
            source.stamp = None;
            partial = true;
        }
        room -= source.declarations.len();
        current.insert(entry.into_path(), source);
        if partial {
            break;
        }
    }
    if cancel.is_cancelled() {
        return None;
    }
    *index = current;
    let query = query.trim().to_lowercase();
    let mut found = Vec::new();
    for (path, source) in index.iter() {
        for (position, decl) in source.declarations.iter().enumerate() {
            // Spread an overview over files rather than filling it with the first large file.
            let rank = if query.is_empty() {
                position
            } else {
                let name = decl.name.to_lowercase();
                if !name.contains(&query) {
                    continue;
                }
                usize::from(name != query)
            };
            found.push((rank, path, decl));
        }
    }
    found.sort_by_key(|&(rank, _, _)| rank);
    Some(Results {
        files: index.len(),
        skipped,
        partial,
        matches: found.len(),
        hits: found
            .into_iter()
            .take(limits.max_results.value)
            .map(|(_, path, decl)| (path.clone(), decl.clone()))
            .collect(),
    })
}

fn read_source(path: &Path, expected: Option<&Stamp>, max: usize) -> Option<String> {
    let mut options = File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let file = options.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !cache::plain_file(&meta)
        || meta.len() > max as u64
        || expected.is_some_and(|s| stamp(&meta).as_ref() != Some(s))
        || !cache::regular(path)
    {
        return None;
    }
    let mut text = String::new();
    file.take(meta.len() + 1).read_to_string(&mut text).ok()?;
    (text.len() as u64 == meta.len() && !text.contains('\0')).then_some(text)
}

fn scan(text: &str, language: &Language, limits: &ToolLimits, room: usize) -> Vec<Declaration> {
    let mut groups = Region::new();
    text.trim_start_matches('\u{feff}')
        .lines()
        .enumerate()
        .filter_map(|(i, line)| {
            if !language
                .pattern
                .search(line, 0, line.len(), Some(&mut groups))
            {
                return None;
            }
            let (a, b) = groups.pos(1)?;
            let (start, end) = groups.pos(2)?;
            Some(Declaration {
                line: i + 1,
                kind: line[a..b].to_owned(),
                name: shorten::line(&line[start..end], limits.grep_line_chars.value),
            })
        })
        .take(room + 1)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rebuild_ignores_stale_keys_and_clear_is_scoped() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let root = crate::io::fs::canonical(a.path());
        let other = crate::io::fs::canonical(b.path());
        std::fs::write(root.join("file.rs"), "fn first() {}").unwrap();
        std::fs::write(other.join("file.rs"), "fn second() {}").unwrap();
        assert_eq!(rebuild(&root).unwrap().matches, 1);
        let first = project(&root);
        let held = first.lock().unwrap();
        assert_eq!(rebuild(&other).unwrap().matches, 1);
        drop(held);
        clear(&other);
        assert_eq!(counts(&other), (0, 0));
        assert_eq!(counts(&root), (1, 1));
        assert_eq!(rebuild(&root).unwrap().hits[0].1.name, "first");
        assert!(!Arc::ptr_eq(&first, &project(&root)));
    }

    #[test]
    fn partial_sources_are_rescanned_and_deleted_files_disappear() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.rs");
        std::fs::write(&path, "fn one() {}\nfn two() {}").unwrap();
        let mut index = Index::new();
        let mut limits: crate::config::limits::Limits =
            crate::data::parse(crate::data::raw!("limits.toml"), "limits.toml");
        let scan = |index: &mut Index, limits: &ToolLimits| {
            refresh(
                index,
                dir.path(),
                "",
                limits,
                &CancellationToken::new(),
                false,
            )
            .unwrap()
        };
        limits.tools.symbol_index_entries.value = 1;
        assert!(scan(&mut index, &limits.tools).partial);
        assert!(index[&path].stamp.is_none());
        limits.tools.symbol_index_entries.value = 2;
        assert_eq!(scan(&mut index, &limits.tools).matches, 2);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(scan(&mut index, &limits.tools).matches, 0);
        assert!(index.is_empty());
    }
}
