//! A turn: what it is sent with (the model, the effort asked for, the system prompt written for
//! that model), and starting one with the transcript lent to it.

use std::sync::{Arc, OnceLock};

use super::{Tui, Turn, Turns};
use crate::agent::{RunCtx, compact, run, system_prompt};
use crate::config::paths::Paths;
use crate::conversation::message::Part;
use crate::frontend::tui::progress::Progress;
use crate::io::clock;
use crate::mcp::Servers;
use crate::models::choice::Choice;
use crate::session::transcript::Transcript;

/// What a turn does with the transcript it is lent.
pub(super) enum Job {
    /// Answer this prompt.
    Prompt(String),
    /// Summarise earlier turns, keeping this in mind.
    Compact(Option<String>),
}

impl<'a> Tui<'a> {
    /// Starts a turn doing `job`, lending it the transcript until it hands it back.
    pub(super) fn start(&mut self, job: Job, mut owned: Transcript, turns: &Turns<'a>) -> Turn<'a> {
        let progress = Progress::start(clock::instant(), self.last_verb, &mut self.rng);
        self.last_verb = Some(progress.verb());
        self.progress = Some(progress);
        let (app, shared, shadow) = (self.app, self.shared, self.shadow);
        let (tools, emit, mcp) = (turns.tools, turns.emit, self.mcp);
        let next = self.next.clone();
        shared.begin_run();
        Box::pin(async move {
            // The prompt names the servers, so the first turn waits for them. Interrupted before,
            // the run ends at once, keeping what was typed, and the prompt is still to write.
            let interrupted = shared.interrupted();
            let system = tokio::select! {
                () = mcp.settled() => next.system(&app.paths, mcp),
                () = interrupted.cancelled() => "",
            };
            let cx = RunCtx {
                app,
                model: next.choice.model(),
                effort: next.asked.as_deref(),
                preset: next.choice.preset(),
                agent: None,
                system,
                tools,
                emit,
                shadow,
            };
            let ended = match job {
                Job::Prompt(text) => {
                    run::run(&cx, &mut owned, shared, vec![Part::Text { text }]).await
                }
                Job::Compact(focus) => {
                    compact::run(&cx, &mut owned, shared, focus.as_deref()).await
                }
            };
            (owned, ended)
        })
    }
}

#[derive(Clone)]
pub struct NextTurn {
    pub choice: Choice,
    /// The effort asked for: the setting until `/effort` changes it.
    pub asked: Option<String>,
    /// The system prompt, once a turn has written it. It names the choice, not a preset's pick, so
    /// it stays the same for a whole conversation; the clones a turn runs on share it.
    system: Arc<OnceLock<String>>,
}

impl NextTurn {
    pub fn new(choice: Choice, asked: Option<String>) -> Self {
        Self {
            choice,
            asked,
            system: Arc::default(),
        }
    }

    /// The effort the model is sent: the one asked for, when the model takes it.
    pub fn effort(&self) -> Option<&str> {
        self.choice.model().effort(self.asked.as_deref())
    }

    /// Uses `choice` from the next turn on, with a prompt written for it.
    pub fn switch(&mut self, choice: Choice) {
        self.choice = choice;
        self.reload();
    }

    /// Has the next turn write the prompt again, since what it names (AGENTS.md, the forums) may
    /// have changed.
    pub fn reload(&mut self) {
        self.system = Arc::default();
    }

    fn system(&self, paths: &Paths, servers: &Servers) -> &str {
        self.system.get_or_init(|| {
            system_prompt::build(paths, self.choice.id(), &servers.connected(), false)
        })
    }
}
