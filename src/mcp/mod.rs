//! MCP servers the user names in config.toml (`[mcp.<name>]`): started beside the session, in
//! parallel, each within `mcp.start_secs`; those that fail are said once and shown in /status.
// CEILING: tools and their instructions only; a server's resources, prompts, sampling and roots
// are not used. Upgrade: each as its own capability, behind the same `Server`.

pub mod config;
pub mod discover;
mod headers;
mod http;
pub mod protocol;
mod rpc;
mod running;
pub mod schema;
pub mod server;
mod why;

use std::sync::{Arc, Mutex};

use futures_util::future::{BoxFuture, join_all};
use serde::Serialize;
use tokio::sync::watch;

use crate::config::paths::Paths;
use crate::config::settings::Settings;
use crate::io::http::Http;
use crate::live::lock::lock;
use crate::text::template::fill;
use protocol::DATA;
use running::Running;
use server::Server;
use why::Why;

/// What the user hears once of a server.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Note {
    pub server: String,
    /// Whole sentences.
    pub note: String,
    /// All the server printed, when `note` says only what matters of it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub printed: Option<String>,
}

impl Note {
    pub fn new(server: &str, note: String) -> Self {
        Self {
            server: server.to_owned(),
            note,
            printed: None,
        }
    }

    /// `words` about `server`, which failed because of `why`.
    fn of(server: &str, words: &str, why: &Why) -> Self {
        Self {
            printed: why.printed.clone(),
            ..Self::new(
                server,
                fill(words, &[("server", server), ("why", &why.line)]),
            )
        }
    }
}

/// The session's servers, by name.
pub struct Servers {
    enabled: Vec<Arc<Server>>,
    off: Vec<String>,
    /// What the user has yet to hear of them.
    notes: Mutex<Vec<Note>>,
    /// The apps listing each server found in their settings, by name.
    from: std::collections::BTreeMap<String, String>,
    /// Whether each has started, or failed to.
    settled: watch::Sender<bool>,
}

/// A running server as the system prompt names it.
#[derive(Clone, Debug)]
pub struct Connected {
    pub name: String,
    /// What it said of how to use its tools, when it said anything.
    pub instructions: Option<String>,
}

/// One server as /status shows it: its name, where it was found, and how it stands.
pub struct Standing {
    pub name: String,
    pub from: Option<String>,
    pub state: State,
}

/// How one server stands, for /status.
pub enum State {
    Starting,
    Running {
        tools: usize,
    },
    Failed(Why),
    /// It started, then stopped.
    Stopped,
    Off,
}

impl Servers {
    /// The servers `settings` names, not started yet.
    pub fn new(settings: &Settings, paths: &Paths, web: &Http) -> Self {
        let (enabled, off): (Vec<_>, Vec<_>) =
            settings.mcp.iter().partition(|(_, cfg)| cfg.enabled);
        let enabled = enabled.into_iter().map(|(name, cfg)| {
            let (cfg, paths, web) = (cfg.clone(), paths.clone(), web.clone());
            let start = move || -> BoxFuture<'static, _> {
                let (cfg, paths, web) = (cfg.clone(), paths.clone(), web.clone());
                Box::pin(async move { Running::start(&cfg, &paths, &web).await })
            };
            Arc::new(Server::new(name, Box::new(start)))
        });
        Self {
            enabled: enabled.collect(),
            off: off.into_iter().map(|(name, _)| name.clone()).collect(),
            notes: Mutex::new(settings.found_notes.clone()),
            from: settings
                .mcp
                .iter()
                .filter_map(|(name, cfg)| Some((name.clone(), cfg.from.clone()?)))
                .collect(),
            settled: watch::Sender::new(false),
        }
    }

    /// Starts them all at once, and notes those that did not. Dropping this ends the ones still
    /// on their way.
    pub async fn start(&self) {
        join_all(self.enabled.iter().map(|s| s.start())).await;
        for server in &self.enabled {
            if let State::Failed(why) = server.state() {
                self.note(Note::of(&server.name, &DATA.text.not_running, &why));
            }
        }
        self.settled.send_replace(true);
    }

    /// Waits until `start` is through.
    pub async fn settled(&self) {
        // The sender lives as long as `self`, so this only ends once it is so.
        let _ = self.settled.subscribe().wait_for(|settled| *settled).await;
    }

    /// Those the session uses, in name order.
    pub fn enabled(&self) -> &[Arc<Server>] {
        &self.enabled
    }

    /// Keeps `note` for whoever next asks what there is to say.
    pub fn note(&self, note: Note) {
        lock(&self.notes).push(note);
    }

    /// What the user has yet to hear, handed over once.
    pub fn take_notes(&self) -> Vec<Note> {
        std::mem::take(&mut lock(&self.notes))
    }

    /// Asks each server that has said its tools changed for them again, all at once.
    pub async fn relist(&self) {
        join_all(self.enabled.iter().map(|s| s.relist())).await;
    }

    /// Every server and how it stands, by name.
    pub fn report(&self) -> Vec<Standing> {
        let enabled = self.enabled.iter().map(|s| (s.name.clone(), s.state()));
        let off = self.off.iter().map(|name| (name.clone(), State::Off));
        let mut report: Vec<(String, State)> = enabled.chain(off).collect();
        report.sort_by(|a, b| a.0.cmp(&b.0));
        report
            .into_iter()
            .map(|(name, state)| Standing {
                from: self.from.get(&name).cloned(),
                name,
                state,
            })
            .collect()
    }

    /// Each running server, for the system prompt: its name and what it said of its tools.
    pub fn connected(&self) -> Vec<Connected> {
        let running = self.enabled.iter().filter_map(|s| Some((s, s.latest()?)));
        running
            .map(|(server, run)| Connected {
                name: server.name.clone(),
                instructions: run.instructions.clone(),
            })
            .collect()
    }

    /// These servers, already started, for a test that plays them.
    #[cfg(test)]
    pub fn of(servers: Vec<Server>) -> Self {
        Self {
            enabled: servers.into_iter().map(Arc::new).collect(),
            off: Vec::new(),
            notes: Mutex::default(),
            from: std::collections::BTreeMap::new(),
            settled: watch::Sender::new(true),
        }
    }

    /// Stops every server, all at once.
    pub async fn stop(&self) {
        join_all(self.enabled.iter().map(|s| s.stop())).await;
    }
}
