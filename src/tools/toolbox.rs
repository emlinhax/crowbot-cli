//! The tools on offer while a session runs, which change as its MCP servers do. A run takes them
//! once per request, so a request and the calls that answer it go by one list.

use std::sync::{Arc, Mutex};

use super::{Registry, mcp};
use crate::live::lock::lock;
use crate::mcp::protocol::ToolInfo;
use crate::mcp::{Note, Servers};

pub struct Toolbox {
    now: Mutex<Arc<Registry>>,
    changing: Option<Changing>,
}

/// Where tools come and go.
struct Changing {
    /// crowbot's own, which the servers' follow.
    own: Registry,
    servers: Arc<Servers>,
    taken: Mutex<Taken>,
}

/// What was last taken in of the servers.
#[derive(Default)]
struct Taken {
    /// The tools each listed.
    listed: Vec<Vec<ToolInfo>>,
    left_out: Vec<Note>,
}

impl Toolbox {
    /// A box that never changes: a subagent keeps the tools it started with.
    pub fn fixed(registry: Registry) -> Self {
        Self {
            now: Mutex::new(Arc::new(registry)),
            changing: None,
        }
    }

    /// `own`, and after them the tools `servers` offer as of the last `refresh`.
    pub fn joined(own: Registry, servers: Arc<Servers>) -> Self {
        Self {
            now: Mutex::new(Arc::new(own.clone())),
            changing: Some(Changing {
                own,
                servers,
                taken: Mutex::default(),
            }),
        }
    }

    pub fn now(&self) -> Arc<Registry> {
        Arc::clone(&lock(&self.now))
    }

    /// Takes in what the servers offer by now, and hands back what the user should hear of them.
    /// Lists that are the same leave the box as it is, so the requests' bytes stay the same too.
    pub async fn refresh(&self) -> Vec<Note> {
        let Some(from) = &self.changing else {
            return Vec::new();
        };
        from.servers.relist().await;
        let listed = from.servers.enabled().iter().map(|s| s.tools()).collect();
        let mut taken = lock(&from.taken);
        if taken.listed != listed {
            let mut registry = from.own.clone();
            let left_out = mcp::join(&from.servers, &mut registry);
            let new = left_out.iter().filter(|n| !taken.left_out.contains(n));
            new.for_each(|note| from.servers.note(note.clone()));
            *taken = Taken { listed, left_out };
            *lock(&self.now) = Arc::new(registry);
        }
        from.servers.take_notes()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::agent::kinds::Kinds;
    use crate::mcp::server::Server;
    use crate::mcp::server::testing::{Played, playing};

    async fn server(name: &str, tools: &[serde_json::Value]) -> Server {
        let tools = tools
            .iter()
            .map(|t| serde_json::from_value(t.clone()).unwrap())
            .collect();
        playing(name, tools, |_, _| Played::Silent).await
    }

    #[tokio::test]
    async fn the_servers_tools_follow_crowbots_own_and_the_same_lists_change_nothing() {
        let bad = json!({"name": "bad", "inputSchema": {"type": "string"}});
        let servers = Servers::of(vec![
            server("a", &[json!({"name": "x"}), bad]).await,
            server("b", &[json!({"name": "y"})]).await,
        ]);
        let own = Registry::builtin(None, Kinds::builtin());
        let before = own.wire();
        let tools = Toolbox::joined(own, Arc::new(servers));
        assert_eq!(tools.now().wire(), before);

        let notes = tools.refresh().await;
        assert!(
            notes[0].note.contains("a's tool bad is left out"),
            "{notes:?}"
        );
        let first = tools.now();
        assert_eq!(first.wire()[..before.len()], before[..]);
        let names: Vec<&str> = first.each_name().skip(before.len()).collect();
        assert_eq!(names, ["a__x", "b__y"]);

        assert!(tools.refresh().await.is_empty());
        assert!(Arc::ptr_eq(&first, &tools.now()));
    }
}
