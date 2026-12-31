//! MCP servers the user names in config.toml (`[mcp.<name>]`): started with the session, in
//! parallel, each within `mcp.start_secs`; those that fail are said once and shown in /status.
// CEILING: resources and prompts are listed at the handshake and not refreshed on their
// list_changed notifications; sampling, roots and resource templates are not used. Upgrade:
// each capability refreshes behind the same `Server`.

pub mod config;
pub mod discover;
mod http;
pub mod protocol;
mod rpc;
mod schema;
pub mod server;

use futures_util::future::join_all;

use crate::config::paths::Paths;
use crate::config::settings::Settings;
use crate::io::http::Http;
use crate::text::template::fill;
use protocol::DATA;
use server::Server;

/// The session's servers: those running, and why the others are not.
pub struct Servers {
    running: Vec<Server>,
    failed: Vec<(String, String)>,
    off: Vec<String>,
    /// What is said of a server once, when the session starts: by its name, whole sentences.
    notes: Vec<(String, String)>,
    /// The apps listing each server found in their settings, by name.
    from: std::collections::BTreeMap<String, String>,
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
    Running {
        tools: usize,
    },
    Failed(String),
    /// It started, then stopped.
    Stopped,
    Off,
}

async fn start_owned(
    mcp: std::collections::BTreeMap<String, config::Server>,
    found_notes: Vec<(String, String)>,
    paths: Paths,
    web: Http,
) -> Servers {
    let (enabled, off): (Vec<_>, Vec<_>) = mcp.iter().partition(|(_, cfg)| cfg.enabled);
    let started = join_all(enabled.iter().map(|(name, cfg)| {
        let (paths, web) = (&paths, &web);
        async move { (name, Server::start(name, cfg, paths, web).await) }
    }))
    .await;
    let mut servers = Servers {
        running: Vec::new(),
        failed: Vec::new(),
        off: off.into_iter().map(|(name, _)| name.clone()).collect(),
        notes: found_notes,
        from: mcp
            .iter()
            .filter_map(|(name, cfg)| Some((name.clone(), cfg.from.clone()?)))
            .collect(),
    };
    for (name, started) in started {
        match started {
            Ok(server) => servers.running.push(server),
            Err(why) => {
                let note = fill(&DATA.text.not_running, &[("server", name), ("why", &why)]);
                servers.note(name, note);
                servers.failed.push((name.to_string(), why));
            }
        }
    }
    servers
}

impl Servers {
    /// No servers yet, while startup runs behind the session.
    pub fn empty() -> Self {
        Self {
            running: Vec::new(),
            failed: Vec::new(),
            off: Vec::new(),
            notes: Vec::new(),
            from: std::collections::BTreeMap::new(),
        }
    }

    /// Starts every enabled server, all at once.
    pub async fn start(settings: &Settings, paths: &Paths, web: &Http) -> Self {
        start_owned(
            settings.mcp.clone(),
            settings.found_notes.clone(),
            paths.clone(),
            web.clone(),
        )
        .await
    }

    /// Starts every enabled server in a background task, for the session frontend to join when
    /// ready instead of holding the first screen.
    pub fn spawn(settings: &Settings, paths: &Paths, web: &Http) -> tokio::task::JoinHandle<Self> {
        let (mcp, notes) = (settings.mcp.clone(), settings.found_notes.clone());
        let (paths, web) = (paths.clone(), web.clone());
        tokio::spawn(async move { start_owned(mcp, notes, paths, web).await })
    }

    /// Those running, in name order.
    pub fn running(&self) -> &[Server] {
        &self.running
    }

    /// What is said of the servers once, when the session starts: those that did not start,
    /// and tools left out.
    pub fn notes(&self) -> &[(String, String)] {
        &self.notes
    }

    pub fn note(&mut self, server: &str, note: String) {
        self.notes.push((server.to_owned(), note));
    }

    /// Every server and how it stands, by name.
    pub fn report(&self) -> Vec<Standing> {
        let mut report: Vec<(String, State)> = self
            .running
            .iter()
            .map(|s| {
                let state = match s.stopped() {
                    true => State::Stopped,
                    false => State::Running {
                        tools: s.tools().len() + s.resources().len() + s.prompts().len(),
                    },
                };
                (s.name.clone(), state)
            })
            .chain(
                self.failed
                    .iter()
                    .map(|(n, why)| (n.clone(), State::Failed(why.clone()))),
            )
            .chain(self.off.iter().map(|n| (n.clone(), State::Off)))
            .collect();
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
        self.running
            .iter()
            .map(|s| Connected {
                name: s.name.clone(),
                instructions: s.instructions.clone(),
            })
            .collect()
    }

    /// Stops every server, all at once.
    pub async fn stop(self) {
        join_all(self.running.into_iter().map(Server::stop)).await;
    }
}
