//! Session state shared by a run and the frontend driving it, which may change it mid-run.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use tokio_util::sync::CancellationToken;

use crate::api::account::Me;
use crate::conversation::message::Part;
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
    cancel: Mutex<CancellationToken>,
    /// A subagent's runs end with the run that started it.
    under: Option<CancellationToken>,
    steer: Mutex<VecDeque<Vec<Part>>>,
    follow: Mutex<VecDeque<Vec<Part>>>,
    /// Shared with subagents, so the frontend answers their prompts as it answers these.
    pub prompts: Arc<Prompts>,
    /// Shared with subagents, so a switch reaches them mid-run.
    mode: Arc<Mutex<&'static Mode>>,
    /// Where the account stood when the frontend last asked, for a preset's conditions; shared
    /// with subagents, as the mode is.
    account: Arc<Mutex<Option<Me>>>,
    /// The mode the model was last told about.
    reminded: Mutex<Option<&'static Mode>>,
    /// Bytes per token measured from the last reply's usage, for cutting the compaction tail.
    bytes_per_token: Arc<Mutex<Option<f64>>>,
    /// A `cd` the model made that should carry to the next bash call; `None` is the project dir.
    cwd: Mutex<Option<PathBuf>>,
    /// Whether the model has been handed the opening orientation (dir listing, git) this session.
    oriented: Mutex<bool>,
    pub files: Files,
    /// Shell commands left running in the background, by id; shared with subagents.
    pub jobs: Arc<Jobs>,
    pub agents: Arc<super::agents::Agents>,
    pub budget: Arc<super::budget::Meter>,
}

impl Shared {
    pub fn new(mode: &'static Mode) -> Self {
        Self {
            cancel: Mutex::new(CancellationToken::new()),
            under: None,
            steer: Mutex::default(),
            follow: Mutex::default(),
            prompts: Arc::default(),
            mode: Arc::new(Mutex::new(mode)),
            account: Arc::default(),
            reminded: Mutex::default(),
            bytes_per_token: Arc::default(),
            cwd: Mutex::default(),
            oriented: Mutex::new(false),
            files: Files::default(),
            jobs: Arc::new(Jobs::default()),
            agents: Arc::default(),
            budget: Arc::default(),
        }
    }

    /// A subagent's, stopped with `under`, the run that starts it. It asks the user through the
    /// same prompts, under the same mode; the messages typed for that run stay that run's.
    // CEILING: a subagent is never told its mode and learns of a lock only from a refusal.
    // Upgrade: a reminder of its own, worded for a subagent.
    pub fn child(&self, under: CancellationToken) -> Self {
        Self {
            cancel: Mutex::new(under.child_token()),
            under: Some(under),
            steer: Mutex::default(),
            follow: Mutex::default(),
            prompts: Arc::clone(&self.prompts),
            mode: Arc::clone(&self.mode),
            account: Arc::clone(&self.account),
            reminded: Mutex::new(Some(self.mode())),
            bytes_per_token: Arc::clone(&self.bytes_per_token),
            cwd: Mutex::new(self.cwd.lock().unwrap().clone()),
            // A subagent gets its own task, not the top-level orientation.
            oriented: Mutex::new(true),
            files: self.files.sharing_locks(),
            jobs: Arc::clone(&self.jobs),
            agents: Arc::clone(&self.agents),
            budget: Arc::clone(&self.budget),
        }
    }

    /// A fresh interrupt for a new run, one that stops with the run above it, if any.
    pub fn begin_run(&self) -> CancellationToken {
        let token = match &self.under {
            Some(under) => under.child_token(),
            None => CancellationToken::new(),
        };
        *self.cancel.lock().unwrap() = token.clone();
        token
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

    pub fn clear_account(&self) {
        *self.account.lock().unwrap() = None;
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

    /// The directory bash runs in, when the model `cd`'d somewhere that should stick.
    pub fn cwd(&self) -> Option<PathBuf> {
        self.cwd.lock().unwrap().clone()
    }

    /// Remembers where a bash call left the shell, so the next one starts there.
    pub fn set_cwd(&self, dir: PathBuf) {
        *self.cwd.lock().unwrap() = Some(dir);
    }

    /// Records bytes sent against the prompt tokens the reply reports, so the next compaction
    /// tail estimate uses this model's own ratio. A ratio outside 1–8 bytes per token is a
    /// stand-in server's fixed count or a broken report, not a tokenizer, and is ignored.
    pub fn calibrate(&self, bytes: usize, tokens: u64) {
        if bytes == 0 || tokens == 0 {
            return;
        }
        let ratio = bytes as f64 / tokens as f64;
        if (1.0..=8.0).contains(&ratio) {
            *self.bytes_per_token.lock().unwrap() = Some(ratio);
        }
    }

    /// Measured bytes per token, if a reply has reported usage yet.
    pub fn bytes_per_token(&self) -> Option<f64> {
        *self.bytes_per_token.lock().unwrap()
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
        self.jobs.clear();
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
