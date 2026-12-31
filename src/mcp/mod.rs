//! MCP servers the user names in config.toml (`[mcp.<name>]`): started with the session, in
//! parallel, each within `mcp.start_secs`; those that fail are said once and shown in /status.
// CEILING: tools and their instructions only; a server's resources, prompts, sampling and roots
// are not used. Upgrade: each as its own capability, behind the same `Server`.

pub mod config;
pub mod discover;
mod http;
pub mod protocol;
mod rpc;
mod running;
pub mod schema;
pub mod server;

use std::sync::Arc;

use futures_util::future::{BoxFuture, join_all};

use crate::config::paths::Paths;
use crate::config::settings::Settings;
use crate::io::http::Http;
use crate::text::template::fill;
use protocol::DATA;
use running::Running;
use server::Server;

/// The session's servers, by name.
pub struct Servers {
    enabled: Vec<Arc<Server>>,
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

impl Servers {
    /// Starts every enabled server, all at once.
    pub async fn start(settings: &Settings, paths: &Paths, web: &Http) -> Self {
        let (enabled, off): (Vec<_>, Vec<_>) =
            settings.mcp.iter().partition(|(_, cfg)| cfg.enabled);
        let started = enabled.iter().map(|(name, cfg)| {
            let (cfg, paths, web) = ((*cfg).clone(), paths.clone(), web.clone());
            let start = move || -> BoxFuture<'static, _> {
                let (cfg, paths, web) = (cfg.clone(), paths.clone(), web.clone());
                Box::pin(async move { Running::start(&cfg, &paths, &web).await })
            };
            Server::start(name, Box::new(start))
        });
        let enabled: Vec<_> = join_all(started).await.into_iter().map(Arc::new).collect();
        let mut servers = Self {
            off: off.into_iter().map(|(name, _)| name.clone()).collect(),
            notes: settings.found_notes.clone(),
            from: settings
                .mcp
                .iter()
                .filter_map(|(name, cfg)| Some((name.clone(), cfg.from.clone()?)))
                .collect(),
            enabled: enabled.clone(),
        };
        for server in enabled {
            if let State::Failed(why) = server.state() {
                let vars = [("server", server.name.as_str()), ("why", &why)];
                servers.note(&server.name, fill(&DATA.text.not_running, &vars));
            }
        }
        servers
    }

    /// Those the session uses, in name order.
    pub fn enabled(&self) -> &[Arc<Server>] {
        &self.enabled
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

    /// Stops every server, all at once.
    pub async fn stop(&self) {
        join_all(self.enabled.iter().map(|s| s.stop())).await;
    }
}
