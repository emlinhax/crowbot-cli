//! The tools on offer while a session runs, which can change as its MCP servers do. A run takes
//! them once per request, so a request and the calls that answer it go by one list.

use std::sync::Arc;

use super::Registry;

pub struct Toolbox {
    now: Arc<Registry>,
}

impl Toolbox {
    pub fn new(registry: Registry) -> Self {
        Self {
            now: Arc::new(registry),
        }
    }

    pub fn now(&self) -> Arc<Registry> {
        Arc::clone(&self.now)
    }
}
