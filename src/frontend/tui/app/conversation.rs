//! Which conversation the session holds: switching to a new or an earlier one, showing one read
//! back, and taking back its last prompt.

use std::path::PathBuf;

use futures_util::future::BoxFuture;

use super::Tui;
use crate::agent::setup::going_on;
use crate::conversation::message::Message;
use crate::frontend::tui::feed::Feed;
use crate::frontend::tui::ui;
use crate::frontend::tui::view::View;
use crate::frontend::words;
use crate::models::choice::Gone;
use crate::session::transcript::{Resumed, Transcript};
use crate::session::undo::{self, Undone};
use crate::snapshot::Restored;
use crate::text::template;
use crate::text::units;

/// Which conversation a switch goes to.
pub(super) enum Switch {
    /// A fresh one, with a new session file.
    New,
    /// The session in this file, from where it stopped.
    Resume(PathBuf),
}

impl<'a> Tui<'a> {
    /// A conversation read back from its file: shown as it was, with where it stood.
    pub(super) fn resumed(&mut self, messages: &[Message], resumed: &Resumed) {
        self.feed.replay(messages, &child_messages);
        self.context_tokens = last_input(messages);
        let cost = units::usd_micros(resumed.spent_micros);
        let text = template::fill(
            &ui::get().text.resumed,
            &[("path", &self.session_file), ("cost", &cost)],
        );
        self.feed.notice(&text, "muted");
    }

    /// Says that the session's model stands in for what is `gone`, if anything is.
    pub(super) fn gave_way(&mut self, gone: &[Gone]) {
        if let Some(text) = words::gave_way(gone, self.next.choice.id()) {
            self.feed.notice(&text, "warn");
        }
    }

    /// Puts the conversation away and starts the one `to` names: a clean screen and nothing the
    /// model was told, then a new session file or an earlier one read back. A file that cannot
    /// be read leaves `old` as it was.
    pub(super) fn switch_to(&mut self, old: Transcript, to: Switch) -> Transcript {
        let (transcript, resumed) = match to {
            Switch::New => (Transcript::create(&self.app.paths), None),
            Switch::Resume(path) => match Transcript::open(&path) {
                Ok((transcript, resumed)) => (transcript, Some(resumed)),
                Err(e) => {
                    self.feed.notice(&format!("{e:#}"), "error");
                    return old;
                }
            },
        };
        let put_away = std::mem::replace(
            &mut self.session_file,
            transcript.file().display().to_string(),
        );
        // Going on with a session put away earlier: it is saved once, as the last one.
        self.earlier.retain(|path| *path != self.session_file);
        self.shared.start_over();
        let stopped = self.shared.jobs.stop_commands().len();
        let mut gone = Vec::new();
        if let Some(resumed) = &resumed {
            match going_on(self.app, &self.catalog, resumed.state.as_ref(), true) {
                Ok(going) => {
                    if going.choice.id() != self.next.choice.id() {
                        self.next.switch(going.choice);
                        self.served = None;
                    }
                    self.next.asked = going.effort;
                    self.shared.set_mode(going.mode);
                    gone = going.gone;
                }
                Err(e) => self.feed.notice(&format!("{e:#}"), "error"),
            }
        }
        // AGENTS.md may have changed (/init writes it), and the prompt is read at a start.
        self.next.reload();
        self.feed = Feed::new();
        self.feed.set_welcome(self.welcome());
        self.view = View::default();
        self.queue.clear();
        self.context_tokens = None;
        let saved = old.path().is_some();
        if saved {
            self.earlier.push(put_away.clone());
        }
        let text = &ui::get().text;
        match &resumed {
            Some(resumed) => {
                self.resumed(&transcript.messages, resumed);
                self.gave_way(&gone);
                if saved {
                    let said = template::fill(&ui::get().resume.saved, &[("path", &put_away)]);
                    self.feed.notice(&said, "muted");
                }
            }
            None if saved => self.feed.notice(
                &template::fill(&text.new_saved, &[("path", &put_away)]),
                "muted",
            ),
            None => self.feed.notice(&text.new_conversation, "muted"),
        }
        if stopped > 0 {
            self.feed.notice(&text.jobs_stopped.of(stopped), "muted");
        }
        transcript
    }

    /// Takes the last prompt and what followed it off the conversation and the screen; `None`
    /// when there is none. Its files are still to be put back.
    pub(super) fn take_back(&mut self, transcript: &mut Transcript) -> Option<Undone> {
        let Some(undone) = undo::undo(transcript) else {
            self.feed.notice(&ui::get().undo.nothing, "muted");
            return None;
        };
        // What the model read or was told belongs to the turns taken back.
        self.shared.start_over();
        self.feed = Feed::new();
        self.feed.set_welcome(self.welcome());
        self.feed.replay(&transcript.messages, &child_messages);
        self.view = View::default();
        self.context_tokens = last_input(&transcript.messages);
        Some(undone)
    }

    /// Puts back the files `undone` changed, holding the transcript so that nothing is sent
    /// before they are; its prompt is to be sent `again`, or goes in the editor.
    pub(super) fn put_back(
        &mut self,
        undone: Undone,
        transcript: Transcript,
        again: bool,
    ) -> BoxFuture<'a, TakenBack> {
        self.undoing = true;
        let shadow = self.shadow;
        Box::pin(async move {
            let files = match &undone.snapshot {
                Some(snap) => Some(shadow.restore(&snap.before, snap.after.as_deref()).await),
                None => None,
            };
            TakenBack {
                transcript,
                undone,
                files,
                again,
            }
        })
    }

    /// Says how the undo went, and returns the transcript with the prompt when it is to be sent
    /// again; otherwise that goes in the editor.
    pub(super) fn taken_back(&mut self, back: TakenBack) -> (Transcript, Option<String>) {
        self.undoing = false;
        match back.files {
            Some(Ok(restored)) => self.restored(&restored),
            Some(Err(why)) => {
                let text = template::fill(&ui::get().undo.not_restored, &[("why", &why)]);
                self.feed.notice(&text, "warn");
            }
            None => {}
        }
        if let Some(unsaved) = &back.undone.unsaved {
            let text = template::fill(
                &words::get().unsaved,
                &[
                    ("path", &unsaved.path.display().to_string()),
                    ("error", &unsaved.error),
                ],
            );
            self.feed.notice(&text, "warn");
        }
        let prompt = back.undone.prompt;
        if back.again {
            self.feed.user(&prompt);
            return (back.transcript, Some(prompt));
        }
        let draft = self.editor.text();
        let text = match draft.trim().is_empty() {
            true => prompt,
            false => format!("{prompt}\n{draft}"),
        };
        self.editor.set_text(&text);
        self.feed.notice(&ui::get().undo.done, "done");
        (back.transcript, None)
    }

    fn restored(&mut self, restored: &Restored) {
        let words = &ui::get().undo;
        self.feed.notice(&words.restored.of(restored.files), "done");
        if !restored.kept.is_empty() {
            let paths = restored.kept.join(", ");
            let text = template::fill(&words.kept, &[("paths", &paths)]);
            self.feed.notice(&text, "warn");
        }
        for failed in &restored.failed {
            let text = template::fill(&words.failed, &[("what", failed)]);
            self.feed.notice(&text, "warn");
        }
    }
}

/// An undo whose files are back, or could not be.
pub(super) struct TakenBack {
    pub transcript: Transcript,
    undone: Undone,
    /// `None` when the run changed no files.
    files: Option<Result<Restored, String>>,
    again: bool,
}

/// Input tokens of the last request in `messages`, for the bar's share of the window.
fn last_input(messages: &[Message]) -> Option<u64> {
    messages.iter().rev().find_map(|m| match m {
        Message::Assistant(reply) => reply.usage.map(|u| u.input),
        _ => None,
    })
}

/// A subagent's messages, from the session file its `task` result linked, so replay can show its
/// calls under the task; empty when the file is gone or unreadable, leaving that task flat.
fn child_messages(path: &str) -> Vec<Message> {
    Transcript::open(std::path::Path::new(path))
        .map(|(transcript, _)| transcript.messages)
        .unwrap_or_default()
}
