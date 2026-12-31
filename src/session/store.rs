use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::config::paths::Paths;
use crate::conversation::message::Message;
use crate::io;
use crate::release;
use crate::session::entry::{self, Entry, FORMAT_VERSION, Parent, Snap, State, Summary};

/// Where the subagents of session `parent` keep their files.
fn children(paths: &Paths, parent: &str) -> PathBuf {
    paths.sessions_dir().join(parent)
}

fn file(name: &str) -> String {
    format!("{name}.jsonl")
}

/// The file of the subagent named `name` that session `parent` started, if there is one.
pub fn child(paths: &Paths, parent: &str, name: &str) -> Option<PathBuf> {
    let dir = children(paths, parent);
    // Found among the files there, so a name that is really a path leads nowhere.
    let files = io::fs::list_dir(&dir).ok()?;
    let found = files.iter().find(|entry| entry.name == file(name))?;
    Some(dir.join(&found.name))
}

/// Append-only JSONL session file and its only writer. Nothing is written before the first message.
pub struct Store {
    /// `{stamp}_{id}`: the file's name without its extension, unique per session.
    name: String,
    path: PathBuf,
    /// Written with the first message; `None` once it is in the file.
    header: Option<Entry>,
    /// The entry the next message follows.
    head: Option<String>,
}

impl Store {
    /// A new file; a subagent's (`parent`) goes in a folder named for its parent's session, so
    /// lists of the project's sessions never show it.
    pub fn create(paths: &Paths, parent: Option<Parent>) -> Self {
        let id = entry::new_id();
        let created = io::clock::now();
        let name = format!("{}_{id}", created.strftime("%Y%m%dT%H%M%S"));
        let dir = match &parent {
            Some(parent) => children(paths, &parent.session),
            None => paths.sessions_dir(),
        };
        Self {
            path: dir.join(file(&name)),
            name,
            header: Some(Entry::Session {
                v: FORMAT_VERSION,
                id,
                created,
                cwd: paths.project.display().to_string(),
                crowbot: release::package().to_owned(),
                parent,
            }),
            head: None,
        }
    }

    /// An existing file, to go on from `head`, the last entry of its current branch.
    pub fn open(path: PathBuf, head: Option<String>) -> Self {
        let name = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        Self {
            name,
            path,
            header: None,
            head,
        }
    }

    /// Whether the file exists yet: the header goes out with the first message.
    pub fn written(&self) -> bool {
        self.header.is_none()
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Where the file is, or will be once something is said.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Writes `message` as entry `id`, following the head, which it then becomes.
    pub fn append(
        &mut self,
        id: &str,
        message: &Message,
        state: Option<State>,
        took: Option<Duration>,
    ) -> anyhow::Result<()> {
        if let Some(header) = &self.header {
            self.write(header)?;
            self.header = None;
        }
        let parent = self.head.replace(id.to_owned());
        self.write(&Entry::Message {
            id: id.to_owned(),
            parent,
            ts: io::clock::now(),
            message: message.clone(),
            state,
            took_ms: took.map(|t| t.as_millis() as u64),
        })
    }

    /// Records a summary of what precedes entry `kept`, made at entry `head`.
    pub fn compaction(&mut self, head: &str, kept: &str, summary: &Summary) -> anyhow::Result<()> {
        self.write(&Entry::Compaction {
            ts: io::clock::now(),
            head: head.to_owned(),
            kept: kept.to_owned(),
            summary: summary.clone(),
        })
    }

    /// Records prompt `of`'s snapshots; the head stays where it is.
    pub fn snapshot(&mut self, of: &str, trees: &Snap) -> anyhow::Result<()> {
        self.write(&Entry::Snapshot {
            ts: io::clock::now(),
            of: of.to_owned(),
            trees: trees.clone(),
        })
    }

    /// Moves the head back to entry `to` (`None`: before the first message). What followed it
    /// stays in the file, off the current branch.
    pub fn rewind(&mut self, to: Option<&str>) -> anyhow::Result<()> {
        if !self.written() {
            return Ok(());
        }
        let from = std::mem::replace(&mut self.head, to.map(str::to_owned));
        self.write(&Entry::Rewind {
            ts: io::clock::now(),
            to: to.map(str::to_owned),
            from,
        })
    }

    fn write(&self, entry: &Entry) -> anyhow::Result<()> {
        io::fs::append_line(&self.path, &serde_json::to_string(entry)?)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_a_header_then_linked_messages() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::at(home.path().into(), home.path().join("proj"));
        let mut store = Store::create(&paths, None);
        assert!(
            !io::fs::exists(store.path()),
            "a session that has said nothing has no file"
        );
        store
            .append("a", &Message::user_text("one"), None, None)
            .unwrap();
        store
            .append("b", &Message::user_text("two"), None, None)
            .unwrap();
        let text = io::fs::read_string(store.path()).unwrap().unwrap();
        let entries = entry::parse(&text);
        assert!(matches!(entries[0], Entry::Session { .. }));
        let (Entry::Message { id: first, .. }, Entry::Message { parent, .. }) =
            (&entries[1], &entries[2])
        else {
            panic!("two messages expected");
        };
        assert_eq!(parent.as_ref(), Some(first));
    }
}
