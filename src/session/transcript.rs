use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::Context;

use crate::config::paths::Paths;
use crate::conversation::message::{Assistant, Message, ToolResult, Usage};
use crate::io;
use crate::session::entry::{self, Parent, Profile, Snap, State, Summary};
use crate::session::reader;
use crate::session::store::Store;

/// The conversation in memory, mirrored to its session file.
pub struct Transcript {
    pub messages: Vec<Message>,
    /// Each message's entry id in the file, in step with `messages`.
    ids: Vec<String>,
    pub(crate) profiles: Vec<Option<Profile>>,
    /// Each prompt's snapshots, by its entry id.
    snapshots: HashMap<String, Snap>,
    /// Summaries of earlier turns, oldest first; the model is sent the latest and what follows.
    compactions: Vec<Compaction>,
    /// Failed summary charges, anchored to the branch length at the attempt.
    failed_summaries: Vec<(usize, Usage)>,
    spent_micros: u64,
    store: Store,
    /// A write failed; the file stopped being written and no longer holds everything.
    unsaved: bool,
}

/// A summary in force while message `head` is still in the conversation.
struct Compaction {
    head: usize,
    /// The first message sent word for word after it.
    kept: usize,
    summary: Summary,
}

/// What a reopened session brings beyond its messages.
pub struct Resumed {
    /// What its last prompt went out with, or its last reply's model and effort in a file too old
    /// to say.
    pub state: Option<State>,
    /// What the whole file cost, including branches left behind, in micro-dollars.
    pub spent_micros: u64,
}

/// Why the session file stopped being written.
#[derive(Debug)]
pub struct Unsaved {
    pub path: PathBuf,
    pub error: String,
}

impl Transcript {
    /// A new conversation, with a session file that is written from its first message.
    pub fn create(paths: &Paths) -> Self {
        Self::started(Store::create(paths, None))
    }

    /// A subagent's conversation, in a file kept with `parent`'s.
    pub fn child(paths: &Paths, parent: Parent) -> Self {
        Self::started(Store::create(paths, Some(parent)))
    }

    fn started(store: Store) -> Self {
        Self {
            messages: Vec::new(),
            ids: Vec::new(),
            profiles: Vec::new(),
            snapshots: HashMap::new(),
            compactions: Vec::new(),
            failed_summaries: Vec::new(),
            spent_micros: 0,
            store,
            unsaved: false,
        }
    }

    /// The session in the file at `path`, to go on from the end of its current branch.
    pub fn open(path: &Path) -> anyhow::Result<(Self, Resumed)> {
        let text = io::fs::read_string(path)
            .with_context(|| format!("reading {}", path.display()))?
            .with_context(|| format!("{} is gone", path.display()))?;
        let loaded = reader::read(&text);
        let head = loaded.branch.last().map(|(id, _)| id.clone());
        let (ids, messages): (Vec<String>, Vec<Message>) = loaded.branch.into_iter().unzip();
        let replies = || {
            messages.iter().filter_map(|m| match m {
                Message::Assistant(a) => Some(a),
                _ => None,
            })
        };
        let state = loaded.state.or_else(|| {
            replies().next_back().map(|a| State {
                model: a.model.clone(),
                effort: a.effort.clone(),
                mode: None,
            })
        });
        let compactions = loaded
            .compactions
            .into_iter()
            .map(|(head, kept, summary)| Compaction {
                head,
                kept,
                summary,
            })
            .collect();
        let transcript = Self {
            messages,
            ids,
            profiles: loaded.profiles,
            snapshots: loaded.snapshots,
            compactions,
            failed_summaries: loaded.failed_summaries,
            spent_micros: loaded.spent_micros,
            store: Store::open(path.to_path_buf(), head),
            unsaved: false,
        };
        let spent_micros = transcript.spent_micros();
        Ok((
            transcript,
            Resumed {
                state,
                spent_micros,
            },
        ))
    }

    /// The session file, once it exists and while it holds the whole conversation.
    pub fn path(&self) -> Option<&Path> {
        (self.store.written() && !self.unsaved).then(|| self.store.path())
    }

    /// Where the session file goes, written or not.
    pub fn file(&self) -> &Path {
        self.store.path()
    }

    /// Names this session's files (plans).
    pub fn id(&self) -> &str {
        self.store.name()
    }

    /// Keeps `message`, then writes it. The first failed write is returned and stops saving; later
    /// messages stay in memory.
    pub fn push(&mut self, message: Message) -> Result<(), Unsaved> {
        self.keep(message, None, None)
    }

    /// `push` for a prompt, with what it is sent under.
    pub fn push_prompt(&mut self, message: Message, state: State) -> Result<(), Unsaved> {
        self.keep(message, Some(state), None)
    }

    pub(crate) fn measured(&mut self, message: Message, profile: Profile) -> Result<(), Unsaved> {
        self.keep(message, None, Some(profile))
    }

    fn keep(
        &mut self,
        message: Message,
        state: Option<State>,
        profile: Option<Profile>,
    ) -> Result<(), Unsaved> {
        let id = entry::new_id();
        let written = self.saved(|store| store.append(&id, &message, state, profile));
        entry::charge(&mut self.spent_micros, entry::message_usage(&message));
        self.profiles.push(profile);
        self.messages.push(message);
        self.ids.push(id);
        written
    }

    /// Only the active branch counts; a failed update cannot replace a working task list.
    pub fn tasks(&self) -> Option<&ToolResult> {
        self.messages
            .iter()
            .rev()
            .find_map(|message| match message {
                Message::Tool(r) if r.name == "todowrite" && !r.is_error => Some(r),
                _ => None,
            })
    }

    pub fn open_tasks(&self) -> Option<&str> {
        let result = self.tasks()?;
        let todos = result.details.as_ref()?.get("todos")?.as_array()?;
        todos
            .iter()
            .any(|t| matches!(t["status"].as_str(), Some("pending" | "in_progress")))
            .then_some(result.content.as_str())
    }

    /// What the model is sent: the latest summary, if any, and the messages after it.
    pub fn context(&self) -> (Option<&str>, &[Message]) {
        match self.compactions.last() {
            Some(c) => (Some(&c.summary.summary), &self.messages[c.kept..]),
            None => (None, &self.messages),
        }
    }

    /// The messages since the latest summary was made: what tells whether another is due.
    pub fn since_summary(&self) -> &[Message] {
        match self.compactions.last() {
            Some(c) => &self.messages[c.head + 1..],
            None => &self.messages,
        }
    }

    /// The last reply since the latest summary that says what it used: how full the context is.
    pub fn last_used(&self) -> Option<(&Assistant, Usage)> {
        self.since_summary().iter().rev().find_map(|m| match m {
            Message::Assistant(reply) => reply.usage.map(|usage| (reply, usage)),
            _ => None,
        })
    }

    /// Where the messages not yet summarised start.
    pub fn summarised(&self) -> usize {
        self.compactions.last().map_or(0, |c| c.kept)
    }

    /// Records `summary` of the messages before `kept`, made now.
    pub fn compact(&mut self, kept: usize, summary: Summary) -> Result<(), Unsaved> {
        let head = self.messages.len().saturating_sub(1);
        let (head_id, kept_id) = (self.ids[head].clone(), self.ids[kept].clone());
        let written = self.saved(|store| store.compaction(&head_id, &kept_id, &summary));
        entry::charge(&mut self.spent_micros, summary.usage);
        self.compactions.push(Compaction {
            head,
            kept,
            summary,
        });
        written
    }

    /// Keeps a charge without changing the summary in force or what follows it.
    pub(crate) fn failed_summary(&mut self, usage: Usage) -> Result<(), Unsaved> {
        entry::charge(&mut self.spent_micros, Some(usage));
        self.failed_summaries.push((self.messages.len(), usage));
        self.saved(|store| store.failed_summary(usage))
    }

    /// Rewinding a branch does not refund its requests.
    pub(crate) fn spent_micros(&self) -> u64 {
        self.spent_micros
    }

    /// The current branch's replies, subagents and summary attempts.
    pub fn usage(&self) -> Usage {
        let mut total = Usage::default();
        let used = self.messages.iter().filter_map(entry::message_usage);
        let summaries = self.compactions.iter().filter_map(|c| c.summary.usage);
        let failed = self.failed_summaries.iter().map(|&(_, usage)| usage);
        for usage in used.chain(summaries).chain(failed) {
            total += usage;
        }
        total
    }

    /// The entry id of the last message, the run's prompt right after it is said.
    pub fn last_id(&self) -> Option<&str> {
        self.ids.last().map(String::as_str)
    }

    /// Records prompt `of`'s snapshots, in memory and in the file.
    pub fn snapshot(&mut self, of: &str, trees: Snap) -> Result<(), Unsaved> {
        let written = self.saved(|store| store.snapshot(of, &trees));
        self.snapshots.insert(of.to_owned(), trees);
        written
    }

    /// The snapshots of the message at `index`, when it is a prompt that changed files.
    pub fn snapshot_at(&self, index: usize) -> Option<&Snap> {
        self.snapshots.get(self.ids.get(index)?)
    }

    /// Takes back every message from `len` on; the file keeps them off its current branch.
    pub fn rewind(&mut self, len: usize) -> Result<(), Unsaved> {
        self.messages.truncate(len);
        self.ids.truncate(len);
        self.profiles.truncate(len);
        // A summary made after the turns taken back speaks of them.
        self.compactions.retain(|c| c.head < len);
        self.failed_summaries.retain(|&(at, _)| at <= len);
        let to = self.ids.last().cloned();
        self.saved(|store| store.rewind(to.as_deref()))
    }

    /// Runs `write` while the file is still written; the first failure stops saving.
    fn saved(
        &mut self,
        write: impl FnOnce(&mut Store) -> anyhow::Result<()>,
    ) -> Result<(), Unsaved> {
        if self.unsaved {
            return Ok(());
        }
        let written = write(&mut self.store).map_err(|e| Unsaved {
            path: self.store.path().to_path_buf(),
            error: format!("{e:#}"),
        });
        self.unsaved |= written.is_err();
        written
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::message::Finish;
    use crate::io;

    fn charge(cost_micros: u64) -> Usage {
        Usage {
            input: 10,
            cost_micros,
            ..Usage::default()
        }
    }

    #[test]
    fn there_is_no_file_to_name_until_something_is_said() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::at(root.path().join("home"), root.path().into());
        let mut transcript = Transcript::create(&paths);
        assert!(transcript.path().is_none());
        assert!(transcript.push(Message::user_text("one")).is_ok());
        assert!(
            transcript
                .path()
                .is_some_and(|p| p.starts_with(paths.sessions_dir()))
        );
    }

    #[test]
    fn a_failed_write_keeps_the_message_and_is_reported_once() {
        let root = tempfile::tempdir().unwrap();
        // A file where the home directory should be: every append fails.
        let blocker = root.path().join("blocker");
        io::fs::write_atomic(&blocker, b"", io::fs::Access::Shared).unwrap();
        let paths = Paths::at(blocker.join("home"), root.path().into());
        let mut transcript = Transcript::create(&paths);

        let first = transcript.push(Message::user_text("one"));
        assert!(first.is_err_and(|u| u.path.starts_with(&blocker)));
        assert!(transcript.push(Message::user_text("two")).is_ok());
        assert!(transcript.failed_summary(charge(7)).is_ok());
        assert_eq!(transcript.spent_micros(), 7);
        assert_eq!(transcript.messages.len(), 2);
        assert!(transcript.path().is_none());
    }

    #[test]
    fn a_reopened_session_goes_on_from_its_last_message_and_says_what_it_ran_under() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("20260930T120000_a1b2c3d4.jsonl");
        let v1 = include_str!("../../tests/fixtures/session/v1.jsonl");
        io::fs::write_atomic(&path, v1.as_bytes(), io::fs::Access::Private).unwrap();

        let (mut transcript, resumed) = Transcript::open(&path).unwrap();
        assert_eq!(transcript.messages.len(), 10);
        assert_eq!(transcript.id(), "20260930T120000_a1b2c3d4");
        // v1 recorded no state, so the last reply's model stands in for it.
        assert_eq!(resumed.state.as_ref().map(|s| s.model.as_str()), Some("m"));
        assert_eq!(resumed.spent_micros, 4840);

        let state = State {
            model: "crow-2".into(),
            effort: Some("high".into()),
            mode: Some("auto".into()),
        };
        transcript
            .push_prompt(Message::user_text("again"), state.clone())
            .unwrap();
        let text = io::fs::read_string(&path).unwrap().unwrap();
        let last: serde_json::Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
        assert_eq!(last["parent"], "m6");
        let (reopened, resumed) = Transcript::open(&path).unwrap();
        assert_eq!(reopened.messages.len(), 11);
        assert_eq!(resumed.state, Some(state));
    }

    #[test]
    fn a_rewind_takes_messages_back_and_the_next_one_follows_where_it_went() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::at(root.path().join("home"), root.path().into());
        let mut transcript = Transcript::create(&paths);
        for text in ["one", "reply", "two", "reply two"] {
            transcript.push(Message::user_text(text)).unwrap();
        }
        transcript.rewind(2).unwrap();
        assert_eq!(transcript.messages.len(), 2);
        let path = transcript.path().unwrap().to_path_buf();
        let (reopened, _) = Transcript::open(&path).unwrap();
        assert_eq!(reopened.messages, transcript.messages);

        transcript.push(Message::user_text("two again")).unwrap();
        let (reopened, _) = Transcript::open(&path).unwrap();
        assert_eq!(reopened.messages.len(), 3);
        assert_eq!(reopened.messages[2], Message::user_text("two again"));
        // The taken-back pair stays in the file.
        let text = io::fs::read_string(&path).unwrap().unwrap();
        assert!(text.contains("reply two"));
    }

    #[test]
    fn rewound_replies_and_subagents_stay_spent_across_resume() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::at(root.path().join("home"), root.path().into());
        let mut transcript = Transcript::create(&paths);
        transcript.push(Message::user_text("one")).unwrap();
        let mut reply = Assistant::stub(Finish::ToolCalls, Vec::new());
        reply.usage = Some(charge(3));
        transcript.push(Message::Assistant(reply)).unwrap();
        let result = ToolResult {
            call_id: "c1".into(),
            name: "task".into(),
            content: "done".into(),
            is_error: false,
            details: None,
            asks: Vec::new(),
            refused: None,
            usage: Some(charge(5)),
        };
        transcript.push(Message::Tool(result)).unwrap();
        assert_eq!(transcript.spent_micros(), 8);
        transcript.rewind(1).unwrap();
        assert_eq!(transcript.usage(), Usage::default());
        assert_eq!(transcript.spent_micros(), 8);

        let (mut reopened, resumed) = Transcript::open(transcript.path().unwrap()).unwrap();
        assert_eq!(resumed.spent_micros, 8);
        assert_eq!(reopened.spent_micros(), 8);
        assert_eq!(reopened.usage(), Usage::default());
        let mut retry = Assistant::stub(Finish::Done, Vec::new());
        retry.usage = Some(charge(7));
        reopened.push(Message::Assistant(retry)).unwrap();
        assert_eq!(reopened.usage(), charge(7));
        assert_eq!(reopened.spent_micros(), 15);
    }

    #[test]
    fn a_summary_stands_for_what_it_covers_until_a_rewind_takes_its_turns_back() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::at(root.path().join("home"), root.path().into());
        let mut transcript = Transcript::create(&paths);
        for text in ["one", "two", "three", "four"] {
            transcript.push(Message::user_text(text)).unwrap();
        }
        let summary = Summary {
            summary: "one and two happened".into(),
            auto: true,
            overflow: false,
            model: "m".into(),
            usage: Some(charge(11)),
        };
        transcript.compact(2, summary).unwrap();
        assert_eq!(transcript.usage(), charge(11));
        transcript.failed_summary(charge(7)).unwrap();
        assert_eq!(transcript.usage().input, 20);
        assert_eq!(transcript.usage().cost_micros, 18);
        assert_eq!(transcript.spent_micros(), 18);
        let (said, tail) = transcript.context();
        assert_eq!(said, Some("one and two happened"));
        assert_eq!(tail.len(), 2);

        let path = transcript.path().unwrap().to_path_buf();
        let (reopened, resumed) = Transcript::open(&path).unwrap();
        assert_eq!(reopened.context(), transcript.context());
        assert_eq!(reopened.messages, transcript.messages);
        assert_eq!(reopened.summarised(), 2);
        assert_eq!(reopened.usage(), transcript.usage());
        assert_eq!(resumed.spent_micros, 18);

        // Taking back the turn it was made after leaves it behind.
        transcript.rewind(3).unwrap();
        assert_eq!(transcript.context(), (None, &transcript.messages[..]));
        assert_eq!(transcript.usage(), Usage::default());
        assert_eq!(transcript.spent_micros(), 18);
        transcript.push(Message::user_text("four again")).unwrap();
        let (reopened, resumed) = Transcript::open(&path).unwrap();
        assert_eq!(reopened.context().0, None);
        assert_eq!(reopened.usage(), Usage::default());
        assert_eq!(resumed.spent_micros, 18);
    }
}
