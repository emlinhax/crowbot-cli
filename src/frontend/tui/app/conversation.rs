//! Which conversation the session holds: switching to a new or an earlier one, showing one read
//! back, and taking back its last prompt.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use super::{Step, Tui};
use crate::agent::setup::going_on;
use crate::conversation::message::Message;
use crate::frontend::tui::editor::Editor;
use crate::frontend::tui::feed::Feed;
use crate::frontend::tui::ui;
use crate::frontend::tui::view::View;
use crate::frontend::words;
use crate::io::clock;
use crate::session::transcript::{Resumed, Transcript};
use crate::session::undo;
use crate::snapshot::Restored;
use crate::text::template;
use crate::text::units;

/// The prompt stays here until the worker has stopped changing files.
pub(super) struct Restore {
    task: tokio::task::JoinHandle<Result<Restored, String>>,
    pub started: Instant,
    prompt: String,
    pub again: bool,
}

/// Which conversation a switch goes to.
pub(super) enum Switch {
    /// A fresh one, with a new session file.
    New,
    /// The session in this file, from where it stopped.
    Resume(PathBuf),
    /// Keep the user's current permission mode when opening a checkpoint.
    Fork(PathBuf),
}

impl<'a> Tui<'a> {
    /// A conversation read back from its file: shown as it was, with where it stood.
    pub(super) fn resumed(&mut self, messages: &[Message], resumed: &Resumed, gone: Option<&str>) {
        self.shared.budget.open(resumed.spent_micros);
        self.feed.replay(messages, &child_messages);
        self.context_tokens = last_input(messages);
        let cost = units::usd_micros(resumed.spent_micros);
        let text = template::fill(
            &ui::get().text.resumed,
            &[("path", &self.session_file), ("cost", &cost)],
        );
        self.feed.notice(&text, "muted");
        if let Some(gone) = gone {
            let text = words::model_gone(gone, self.next.choice.id());
            self.feed.notice(&text, "warn");
        }
    }

    /// Puts the conversation away and starts the one `to` names: a clean screen and nothing the
    /// model was told, then a new session file or an earlier one read back. A file that cannot
    /// be read leaves `old` as it was.
    pub(super) fn switch_to(&mut self, old: Transcript, to: Switch) -> Transcript {
        let fork = matches!(to, Switch::Fork(_));
        let (transcript, resumed) = match to {
            Switch::New => (Transcript::create(&self.app.paths), None),
            Switch::Resume(path) | Switch::Fork(path) => match Transcript::open(&path) {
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
        self.shared.budget.open(0);
        let mut gone = None;
        if let Some(resumed) = &resumed {
            match going_on(self.app, &self.catalog, resumed.state.as_ref(), true) {
                Ok(going) => {
                    if going.choice.id() != self.next.choice.id() {
                        self.next.switch(&self.app.paths, going.choice);
                        self.served = None;
                    }
                    self.next.asked = going.effort;
                    if !fork {
                        self.shared.set_mode(going.mode);
                    }
                    gone = going.gone;
                }
                Err(e) => self.feed.notice(&format!("{e:#}"), "error"),
            }
        }
        // AGENTS.md may have changed (/init writes it), and the prompt is read at a start.
        self.next.reload(&self.app.paths);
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
                self.resumed(&transcript.messages, resumed, gone.as_deref());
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
        transcript
    }

    /// With no files to restore, a retry can start immediately.
    pub(super) fn take_back(&mut self, transcript: &mut Transcript, again: bool) -> Option<String> {
        // A command can finish after another command has opened a session card.
        if self.restore.is_some() || self.panel.is_some() {
            self.feed.notice(&ui::get().text.busy, "warn");
            return None;
        }
        let words = &ui::get().undo;
        let Some(undone) = undo::undo(transcript) else {
            self.feed.notice(&words.nothing, "muted");
            return None;
        };
        // What the model read or was told belongs to the turns taken back.
        self.shared.start_over();
        self.feed = Feed::new();
        self.feed.set_welcome(self.welcome());
        self.feed.replay(&transcript.messages, &child_messages);
        self.view = View::default();
        self.context_tokens = last_input(&transcript.messages);
        if let Some(unsaved) = &undone.unsaved {
            let text = template::fill(
                &words::get().unsaved,
                &[
                    ("path", &unsaved.path.display().to_string()),
                    ("error", &unsaved.error),
                ],
            );
            self.feed.notice(&text, "warn");
        }
        let Some(snapshot) = undone.snapshot else {
            return self.finish_undo(undone.prompt, again);
        };
        let shadow = Arc::clone(self.shadow);
        self.restore = Some(Restore {
            task: tokio::spawn(async move {
                shadow
                    .restore(&snapshot.before, snapshot.after.as_deref())
                    .await
            }),
            started: clock::instant(),
            prompt: undone.prompt,
            again,
        });
        None
    }

    /// Losing a select to input or a frame tick must leave both the task and prompt intact.
    pub(super) async fn finish_restore(&mut self, quitting: bool) -> Step<'a> {
        let restore = self
            .restore
            .as_mut()
            .expect("guarded by the branch condition");
        let result = (&mut restore.task).await;
        let restore = self.restore.take().expect("completed restore");
        if quitting {
            return Step::Quit;
        }
        self.restored(result.unwrap_or_else(|error| Err(error.to_string())));
        match self.finish_undo(restore.prompt, restore.again) {
            Some(prompt) => Step::Send(prompt),
            None => Step::Continue,
        }
    }

    fn finish_undo(&mut self, prompt: String, again: bool) -> Option<String> {
        if again {
            self.feed.user(&prompt);
            return Some(prompt);
        }
        put_back(&mut self.editor, prompt);
        self.feed.notice(&ui::get().undo.done, "done");
        None
    }

    fn restored(&mut self, restored: Result<Restored, String>) {
        let words = &ui::get().undo;
        match restored {
            Ok(restored) => {
                let text = words.restored.of(restored.files);
                self.feed.notice(&text, "done");
                if !restored.kept.is_empty() {
                    let paths = restored.kept.join(", ");
                    let text = template::fill(&words.kept, &[("paths", &paths)]);
                    self.feed.notice(&text, "warn");
                }
                for failed in restored.failed {
                    let text = template::fill(&words.failed, &[("what", &failed)]);
                    self.feed.notice(&text, "warn");
                }
            }
            Err(why) => {
                let text = template::fill(&words.not_restored, &[("why", &why)]);
                self.feed.notice(&text, "warn");
            }
        }
    }
}

/// Read the draft at completion, not when the restore started.
fn put_back(editor: &mut Editor, mut prompt: String) {
    if !editor.is_empty() {
        prompt.push('\n');
        prompt.push_str(&editor.text());
    }
    editor.set_text(&prompt);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;
    use crate::io::term::{Input, KeyCode, KeyEvent, KeyModifiers};
    use crate::live::state::Shared;
    use crate::mcp::Servers;
    use crate::models::choice::Choice;
    use crate::models::{self, Catalog, Source};
    use crate::session::entry::Snap;
    use crate::snapshot::Shadow;
    use futures_util::FutureExt;
    use tokio::sync::oneshot;

    #[tokio::test]
    async fn restore_keeps_input_live_and_releases_the_prompt_only_when_finished() {
        let dir = tempfile::tempdir().unwrap();
        let app = App::for_tests(dir.path());
        let shared = Shared::new(crate::mode::get("manual").unwrap());
        let shadow = Arc::new(Shadow::none("offline".into()));
        let catalog = Catalog {
            models: models::snapshot(),
            source: Source::Snapshot,
            fetched_at: None,
            note: None,
        };
        let choice = Choice::Model(catalog.models[0].clone());
        let mut transcript = Transcript::create(&app.paths);
        let mut tui = Tui::new(
            &app,
            catalog,
            (choice, None),
            (&shared, &shadow, Servers::empty()),
            None,
            transcript.file().display().to_string(),
            false,
        );
        transcript.push(Message::user_text("earlier")).unwrap();
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        for (again, quitting) in [(false, false), (true, false), (true, true)] {
            let (release, wait) = oneshot::channel();
            tui.restore = Some(Restore {
                task: tokio::spawn(async move {
                    wait.await.unwrap();
                    Ok(Restored::default())
                }),
                started: clock::instant(),
                prompt: "original".into(),
                again,
            });
            assert!(tui.finish_restore(false).now_or_never().is_none());
            assert!(tui.take_back(&mut transcript, true).is_none());
            assert_eq!(transcript.messages.len(), 1);
            for draft in ["/new", "/res", "/checkpoint", "/retry", "next turn"] {
                tui.editor.set_text(draft);
                assert!(matches!(tui.key(&enter, false, false), Step::Continue));
                assert_eq!(tui.editor.text(), draft);
            }
            if quitting {
                tui.editor.set_text("/exit");
                assert!(matches!(tui.key(&enter, false, false), Step::Quit));
                assert!(tui.finish_restore(true).now_or_never().is_none());
            } else {
                tui.input(Input::Paste("\nmore".into()), false, false);
            }
            release.send(()).unwrap();
            let step = tui.finish_restore(quitting).await;
            assert!(tui.restore.is_none());
            if quitting {
                assert!(matches!(step, Step::Quit));
            } else if again {
                assert!(matches!(step, Step::Send(text) if text == "original"));
                assert_eq!(tui.editor.text(), "next turn\nmore");
            } else {
                assert!(matches!(step, Step::Continue));
                assert_eq!(tui.editor.text(), "original\nnext turn\nmore");
            }
        }

        // Even a failed restore must be joined before retry; no snapshot needs no worker.
        transcript.push(Message::user_text("latest")).unwrap();
        let id = transcript.last_id().unwrap().to_owned();
        transcript
            .snapshot(
                &id,
                Snap {
                    before: "tree".into(),
                    after: None,
                },
            )
            .unwrap();
        assert!(tui.take_back(&mut transcript, true).is_none());
        assert!(matches!(tui.finish_restore(false).await, Step::Send(text) if text == "latest"));
        assert_eq!(
            tui.take_back(&mut transcript, true).as_deref(),
            Some("earlier")
        );
        assert!(tui.restore.is_none());
    }
}
