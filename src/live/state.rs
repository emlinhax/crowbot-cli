//! Session state shared by a run and the frontend driving it, which may change it mid-run.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use tokio_util::sync::CancellationToken;

use crate::api::account::Me;
use crate::conversation::message::Part;
use crate::live::budget::Meter;
use crate::live::files::Files;
use crate::live::jobs::Jobs;
use crate::live::prompt::Prompts;
use crate::mode::Mode;

/// A mode change the model has to hear about.
pub enum Reminder {
    /// A mode with instructions of its own.
    Entered(&'static Mode),
    /// Out of a mode with instructions, into one without, so they no longer hold.
    Left { now: &'static Mode },
    /// Still in a mode that repeats a line of its instructions with every message.
    Still(&'static Mode),
}

pub struct Shared {
    /// Ends the run under way; a subagent's ends with the run that started it.
    cancel: Mutex<CancellationToken>,
    steer: Mutex<VecDeque<Vec<Part>>>,
    follow: Mutex<VecDeque<Vec<Part>>>,
    /// Shared with subagents, so the frontend answers their prompts as it answers these.
    pub prompts: Arc<Prompts>,
    /// Shared with subagents, so a switch reaches them mid-run.
    mode: Arc<Mutex<&'static Mode>>,
    /// What works beside the conversation; shared with subagents, so `/jobs` shows theirs.
    pub jobs: Arc<Jobs>,
    /// What was spent and may be; shared with subagents, whose requests count too.
    pub budget: Arc<Meter>,
    /// Where the account stood when the frontend last asked, for a preset's conditions; shared
    /// with subagents, as the mode is.
    account: Arc<Mutex<Option<Me>>>,
    /// The mode the model was last told about.
    reminded: Mutex<Option<&'static Mode>>,
    /// A `cd` the model made that should carry to the next bash call; `None` is the project dir.
    cwd: Mutex<Option<PathBuf>>,
    /// Whether the model has been handed the opening orientation (dir listing, git) this session.
    oriented: Mutex<bool>,
    pub files: Files,
}

impl Shared {
    pub fn new(mode: &'static Mode, budget: Meter) -> Self {
        Self {
            cancel: Mutex::new(CancellationToken::new()),
            steer: Mutex::default(),
            follow: Mutex::default(),
            prompts: Arc::default(),
            mode: Arc::new(Mutex::new(mode)),
            jobs: Arc::default(),
            budget: Arc::new(budget),
            account: Arc::default(),
            reminded: Mutex::default(),
            cwd: Mutex::default(),
            oriented: Mutex::new(false),
            files: Files::default(),
        }
    }

    /// A subagent's, stopped with `under`, the run that starts it. It asks the user through the
    /// same prompts, under the same mode; the messages typed for that run stay that run's.
    // CEILING: a subagent is never told its mode and learns of a lock only from a refusal.
    // Upgrade: a reminder of its own, worded for a subagent.
    pub fn child(&self, under: CancellationToken) -> Self {
        Self {
            cancel: Mutex::new(under.child_token()),
            steer: Mutex::default(),
            follow: Mutex::default(),
            prompts: Arc::clone(&self.prompts),
            mode: Arc::clone(&self.mode),
            jobs: Arc::clone(&self.jobs),
            budget: Arc::clone(&self.budget),
            account: Arc::clone(&self.account),
            reminded: Mutex::new(Some(self.mode())),
            cwd: Mutex::new(self.cwd.lock().unwrap().clone()),
            // A subagent gets its own task, not the top-level orientation.
            oriented: Mutex::new(true),
            files: self.files.sharing_locks(),
        }
    }

    /// The frontend's next run: a fresh interrupt, which stops it from here on, and a cap of its
    /// own.
    pub fn begin_run(&self) {
        self.budget.begin_task();
        *self.cancel.lock().unwrap() = CancellationToken::new();
    }

    /// What `interrupt` fires for the run under way.
    pub fn interrupted(&self) -> CancellationToken {
        self.cancel.lock().unwrap().clone()
    }

    pub fn interrupt(&self) {
        self.cancel.lock().unwrap().cancel();
    }

    pub fn mode(&self) -> &'static Mode {
        *self.mode.lock().unwrap()
    }

    /// Switching into a mode that allows everything also approves permission prompts already
    /// waiting (questions still wait for their answer).
    pub fn set_mode(&self, mode: &'static Mode) {
        *self.mode.lock().unwrap() = mode;
        if mode.asks_nothing() {
            self.prompts.approve_permissions();
        }
    }

    pub fn account(&self) -> Option<Me> {
        self.account.lock().unwrap().clone()
    }

    pub fn set_account(&self, me: Me) {
        *self.account.lock().unwrap() = Some(me);
    }

    /// What to tell the model about the mode now: all of it when it changed since the model was
    /// last told, else the line a mode repeats, if it has one.
    pub fn take_reminder(&self) -> Option<Reminder> {
        let mode = self.mode();
        let mut reminded = self.reminded.lock().unwrap();
        if reminded.is_some_and(|m| m.id == mode.id) {
            return mode
                .reminder_again
                .is_some()
                .then_some(Reminder::Still(mode));
        }
        let left = reminded.replace(mode);
        if mode.reminder.is_some() {
            Some(Reminder::Entered(mode))
        } else if left.is_some_and(|m| m.reminder.is_some()) {
            Some(Reminder::Left { now: mode })
        } else {
            None
        }
    }

    /// What the model was told about the mode was summarised away; the next prompt tells it again.
    pub fn forget_reminded(&self) {
        *self.reminded.lock().unwrap() = None;
    }

    /// Where the last bash call left the shell, when that is not the project; a call starts at its
    /// `ToolCx::cwd`.
    pub fn cwd(&self) -> Option<PathBuf> {
        self.cwd.lock().unwrap().clone()
    }

    /// Remembers where a bash call left the shell, so the next one starts there.
    pub fn set_cwd(&self, dir: PathBuf) {
        *self.cwd.lock().unwrap() = Some(dir);
    }

    /// True the first time only, so the opening orientation is handed over once per conversation.
    pub fn orient_once(&self) -> bool {
        !std::mem::replace(&mut self.oriented.lock().unwrap(), true)
    }

    /// A new conversation: the model has been told nothing, read nothing, and nothing waits.
    pub fn start_over(&self) {
        self.forget_reminded();
        *self.cwd.lock().unwrap() = None;
        *self.oriented.lock().unwrap() = false;
        self.steer.lock().unwrap().clear();
        self.follow.lock().unwrap().clear();
        self.files.forget_all();
    }

    /// Delivered after the current tool calls finish.
    pub fn steer(&self, parts: Vec<Part>) {
        self.steer.lock().unwrap().push_back(parts);
    }

    /// Delivered when the run would otherwise stop.
    pub fn follow_up(&self, parts: Vec<Part>) {
        self.follow.lock().unwrap().push_back(parts);
    }

    pub fn drain_steer(&self) -> Vec<Vec<Part>> {
        self.steer.lock().unwrap().drain(..).collect()
    }

    pub fn drain_follow(&self) -> Vec<Vec<Part>> {
        self.follow.lock().unwrap().drain(..).collect()
    }
}
