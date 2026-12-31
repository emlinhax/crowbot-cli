//! What a command printed: in memory while small, then its end in memory and all of it (capped) in
//! a spill file.

use std::path::{Path, PathBuf};
use std::sync::Once;

use crate::config::limits;
use crate::io::{self, fs::Access};
use crate::text::controls;
use crate::text::truncate::{self, Keep};

/// What was printed and not yet read; past `bash_memory_bytes`, only the end of it.
pub struct Printed {
    held: Vec<u8>,
    spill: Option<Spill>,
    spill_dir: PathBuf,
    newlines: usize,
    ends_mid_line: bool,
    /// Whether `held` lost its start since it was last read.
    cut: bool,
}

struct Spill {
    file: io::fs::Appender,
    path: PathBuf,
    written: usize,
    /// The cap was reached; the file holds only the start.
    stopped: bool,
}

/// The end of what was printed, as the model reads it.
pub struct Tail {
    pub text: String,
    /// What was left out, when not everything is in `text`.
    pub cut: Option<Cut>,
}

pub struct Cut {
    pub kept: usize,
    pub total: usize,
    /// The file that has it all, up to a cap.
    pub file: Option<PathBuf>,
    /// Whether the file reached that cap.
    pub stopped: bool,
}

impl Printed {
    pub fn new(spill_dir: PathBuf) -> Self {
        Self {
            held: Vec::new(),
            spill: None,
            spill_dir,
            newlines: 0,
            ends_mid_line: false,
            cut: false,
        }
    }

    /// One that keeps a file from the first byte on, so reading it in parts loses nothing.
    pub fn filed(spill_dir: PathBuf) -> Self {
        let spill = Spill::open(&spill_dir, &[]);
        Self {
            spill,
            ..Self::new(spill_dir)
        }
    }

    pub fn file(&self) -> Option<&Path> {
        self.spill.as_ref().map(|s| s.path.as_path())
    }

    /// The end of what was printed since this was last read, within what a tool may answer.
    pub fn read(&mut self) -> Tail {
        let limits = &limits::get().tools;
        let text = controls::as_printed(&String::from_utf8_lossy(&self.held));
        let shown = truncate::cut(
            &text,
            Keep::Tail,
            limits.max_lines.value,
            limits.max_bytes.value,
        );
        let cut = (self.cut || shown.truncated()).then(|| {
            // What is held is still all there is, so the file gets the same raw form a streamed
            // one has.
            if self.spill.is_none() {
                self.spill = Spill::open(&self.spill_dir, &self.held);
            }
            Cut {
                kept: shown.kept_lines,
                total: match self.cut {
                    true => self.newlines + usize::from(self.ends_mid_line),
                    false => shown.total_lines,
                },
                file: self.file().map(Path::to_path_buf),
                stopped: self.spill.as_ref().is_some_and(|s| s.stopped),
            }
        });
        let text = shown.text;
        self.held.clear();
        (self.newlines, self.ends_mid_line, self.cut) = (0, false, false);
        Tail { text, cut }
    }

    pub fn take(&mut self, chunk: &[u8]) {
        self.newlines += chunk.iter().filter(|&&b| b == b'\n').count();
        if let Some(&last) = chunk.last() {
            self.ends_mid_line = last != b'\n';
        }
        if let Some(spill) = &mut self.spill {
            spill.write(chunk);
        }
        self.held.extend_from_slice(chunk);
        let keep = limits::get().tools.bash_memory_bytes.value;
        if self.held.len() > keep {
            if self.spill.is_none() {
                self.spill = Spill::open(&self.spill_dir, &self.held);
            }
            let excess = self.held.len() - keep;
            self.held.drain(..excess);
            self.cut = true;
        }
    }
}

impl Spill {
    fn open(dir: &Path, start: &[u8]) -> Option<Self> {
        let (path, file) = create_spill(dir)?;
        let mut spill = Self {
            file,
            path,
            written: 0,
            stopped: false,
        };
        spill.write(start);
        Some(spill)
    }

    fn write(&mut self, bytes: &[u8]) {
        if self.stopped {
            return;
        }
        let room = limits::get().tools.bash_spill_max_bytes.value - self.written;
        let part = &bytes[..bytes.len().min(room)];
        self.stopped = part.len() < bytes.len() || self.file.append(part).is_err();
        self.written += part.len();
    }
}

/// Spill files are `bash-<8 hex digits>.log`; pruning touches only names of that form.
const PREFIX: &str = "bash-";
const SUFFIX: &str = ".log";

static PRUNED: Once = Once::new();

/// A new spill file, never one an older transcript still points to. The process's first spill
/// also clears out old ones.
fn create_spill(dir: &Path) -> Option<(PathBuf, io::fs::Appender)> {
    PRUNED.call_once(|| prune_spills(dir));
    // 32 random bits rarely collide; a few draws make it never in practice.
    for _ in 0..8 {
        let path = dir.join(format!("{PREFIX}{:08x}{SUFFIX}", fastrand::u32(..)));
        match io::fs::Appender::create(&path, Access::Shared) {
            Ok(file) => return Some((path, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return None,
        }
    }
    None
}

fn prune_spills(dir: &Path) {
    let keep = limits::get().tools.bash_spill_keep_days.signed_days();
    let now = io::clock::now();
    for entry in io::fs::list_dir(dir).unwrap_or_default() {
        if !(entry.name.starts_with(PREFIX) && entry.name.ends_with(SUFFIX)) {
            continue;
        }
        let path = dir.join(&entry.name);
        let age = io::fs::modified(&path)
            .and_then(|m| jiff::Timestamp::try_from(m).ok())
            .map(|m| now.duration_since(m));
        if age.is_some_and(|age| age > keep) {
            let _ = io::fs::remove(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Ageing a file is something only this test does, so it reaches the filesystem itself.
    #[allow(clippy::disallowed_methods)]
    #[test]
    fn old_spills_are_pruned_and_fresh_ones_kept() {
        let dir = tempfile::tempdir().unwrap();
        let (old, fresh, other) = ("bash-00000001.log", "bash-00000002.log", "notes.log");
        for name in [old, fresh, other] {
            io::fs::write_atomic(&dir.path().join(name), b"x", Access::Shared).unwrap();
        }
        for name in [old, other] {
            std::fs::File::options()
                .write(true)
                .open(dir.path().join(name))
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000))
                .unwrap();
        }
        prune_spills(dir.path());
        let left: Vec<String> = io::fs::list_dir(dir.path())
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(left, vec![fresh, other]);
    }

    #[test]
    fn one_kept_in_a_file_is_read_in_parts_and_the_file_has_it_all() {
        let dir = tempfile::tempdir().unwrap();
        let mut printed = Printed::filed(dir.path().to_path_buf());
        printed.take(b"one\ntwo\n");
        assert_eq!(printed.read().text, "one\ntwo");
        assert_eq!(printed.read().text, "");
        let many: String = (0..limits::get().tools.max_lines.value + 5)
            .map(|i| format!("{i}\n"))
            .collect();
        printed.take(many.as_bytes());
        let cut = printed.read().cut.unwrap();
        assert_eq!(cut.total - cut.kept, 5);
        assert_eq!(cut.file.as_deref(), printed.file());
        let all = io::fs::read_string(printed.file().unwrap()).unwrap();
        assert_eq!(all.unwrap(), format!("one\ntwo\n{many}"));
    }

    #[test]
    fn a_spill_never_reuses_a_name() {
        let dir = tempfile::tempdir().unwrap();
        let names: std::collections::HashSet<_> = (0..50)
            .map(|_| create_spill(dir.path()).unwrap().0)
            .collect();
        assert_eq!(names.len(), 50);
    }
}
