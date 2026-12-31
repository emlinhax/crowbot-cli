//! zword's store: a copy of each file it analysed and what it learned about it. zword never removes
//! one, so it is kept under a size here.

use std::path::{Path, PathBuf};

use crate::io::fs;

/// Removes the files taken in longest ago until the store holds at most `max` bytes. The latest
/// stays whatever its size, as it is the one being asked about.
// CEILING: another session may be asking about a file removed here; its call fails, and asking by
// path takes the file in again. Upgrade: a lock file per session on what it asked about.
pub fn trim(store: &Path, max: u64) {
    let mut held: Vec<_> = (folders(&store.join("objects")).iter())
        .flat_map(|shard| folders(shard))
        .map(|file| (fs::modified(&file), file))
        .collect();
    held.sort_by(|a, b| b.cmp(a));
    let mut total = 0;
    for (at, (_, file)) in held.iter().enumerate() {
        total += fs::size_all(file);
        if at > 0 && total > max {
            // Best effort: what stays is tried again after the next call.
            let _ = fs::remove_all(file);
        }
    }
}

fn folders(dir: &Path) -> Vec<PathBuf> {
    let entries = fs::list_dir(dir).unwrap_or_default();
    let folders = entries.into_iter().filter(|e| e.is_dir);
    folders.map(|e| dir.join(e.name)).collect()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn the_files_taken_in_longest_ago_go_first_and_the_latest_stays() {
        let store = tempfile::tempdir().unwrap();
        let file = |name: &str| store.path().join("objects").join(&name[..2]).join(name);
        // Each holds 30 bytes, some of them a folder down.
        for name in ["aa-old", "bb-mid", "aa-new"] {
            let input = file(name).join("input.bin");
            fs::write_atomic(&input, &[0; 10], fs::Access::Private).unwrap();
            let index = file(name).join("classes/index");
            fs::write_atomic(&index, &[0; 20], fs::Access::Private).unwrap();
            std::thread::sleep(Duration::from_millis(20));
        }
        let left = || ["aa-new", "bb-mid", "aa-old"].map(|name| fs::size(&file(name)).is_some());
        trim(store.path(), 90);
        assert_eq!(left(), [true, true, true]);
        trim(store.path(), 60);
        assert_eq!(left(), [true, true, false]);
        trim(store.path(), 1);
        assert_eq!(left(), [true, false, false]);
        trim(&store.path().join("none"), 1);
    }
}
