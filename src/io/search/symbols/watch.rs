//! One lazy poller shares the project's LRU lifetime. Never discover files in the background.

use std::ops::Bound::{Excluded, Unbounded};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;

use sha2::{Digest, Sha256};

use super::{PROJECTS, Project, Source, cache, limits, read_source};

static RUNNING: Mutex<bool> = Mutex::new(false);

pub(super) fn start() {
    let interval = limits::get().tools.symbol_watch_ms.ms();
    let mut running = RUNNING.lock().unwrap();
    if *running || interval.is_zero() {
        return;
    }
    // A failed spawn leaves ordinary stamp checks working, and the next lookup retries.
    *running = thread::Builder::new()
        .spawn(move || {
            loop {
                thread::sleep(interval);
                let roots: Vec<_> = PROJECTS
                    .0
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|(root, project)| (root.clone(), Arc::downgrade(project)))
                    .collect();
                for (root, weak) in roots {
                    if let Some(project) = weak.upgrade()
                        && let Ok(mut state) = project.try_lock()
                    {
                        poll(&root, &mut state, || {
                            PROJECTS
                                .0
                                .lock()
                                .unwrap()
                                .iter()
                                .any(|(_, current)| Arc::ptr_eq(current, &project))
                        });
                    }
                }
                // Serialize the last empty check with start so we can't lose a new lookup.
                let mut running = RUNNING.lock().unwrap();
                if PROJECTS.0.lock().unwrap().iter().all(|(_, project)| {
                    project.try_lock().is_ok_and(|state| state.index.is_empty())
                }) {
                    *running = false;
                    return;
                }
            }
        })
        .is_ok();
}

fn poll(root: &Path, project: &mut Project, active: impl Fn() -> bool) {
    let limits = &limits::get().tools;
    // One source's worth of bytes per root per tick. Split even tiny files over
    // sqrt(file cap) ticks so a large project can't monopolize the worker.
    let mut room = limits.symbol_file_bytes.value;
    for _ in 0..limits.symbol_index_files.value.isqrt() {
        let start = project.cursor.as_deref().map_or(Unbounded, Excluded);
        let Some((path, source)) = project.index.range::<Path, _>((start, Unbounded)).next() else {
            project.cursor = None;
            break;
        };
        let bytes = source.stamp.as_ref().map_or(0, |s| s.bytes as usize);
        if bytes > room || !active() {
            break;
        }
        room -= bytes;
        let path = path.clone();
        if source.stamp.is_some() && !unchanged(root, &path, source, bytes) {
            project.index.remove(&path);
        }
        project.cursor = Some(path);
    }
}

fn unchanged(root: &Path, path: &Path, source: &Source, bytes: usize) -> bool {
    // CEILING: recheck ancestors before and after opening; handle-relative opens
    // would also close a concurrent swap of an intermediate directory.
    if !root.is_absolute() || !path.starts_with(root) || !cache::regular(path) {
        return false;
    }
    let Some(text) = read_source(path, source.stamp.as_ref(), bytes) else {
        return false;
    };
    let digest: [u8; 32] = Sha256::digest(text.as_bytes()).into();
    digest == source.digest
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::search::symbols::{refresh, stamp};
    use tokio_util::sync::CancellationToken;

    #[test]
    fn detects_changed_content_despite_matching_stamps_and_skips_evicted_roots() {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::io::fs::canonical(dir.path());
        let path = root.join("item.rs");
        let mut p = Project::default();
        std::fs::write(&path, "fn old() {}").unwrap();
        let scan = |p: &mut Project| {
            refresh(
                &mut p.index,
                &root,
                "",
                &limits::get().tools,
                &CancellationToken::new(),
                false,
            )
            .unwrap()
        };
        assert_eq!(scan(&mut p).hits[0].1.name, "old");
        poll(&root, &mut p, || true);
        assert_eq!(p.index.len(), 1);
        std::fs::write(&path, "fn new() {}").unwrap();
        // Simulate a coarse/restored timestamp on every platform, including Unix ctime.
        p.index.get_mut(&path).unwrap().stamp = stamp(&std::fs::metadata(&path).unwrap());
        poll(&root, &mut p, || false);
        assert_eq!(p.index.len(), 1);
        poll(&root, &mut p, || true);
        assert!(p.index.is_empty());
        assert_eq!(scan(&mut p).hits[0].1.name, "new");
    }
}
