//! Live task invocations, numbered independently of model call IDs and saved branches.

use std::collections::BTreeMap;
use std::sync::Mutex;

use tokio_util::sync::CancellationToken;

use super::event::AgentEvent;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum State {
    Queued,
    Running,
    Stopping,
}

#[derive(Clone)]
pub(crate) struct Status {
    pub id: u64,
    pub kind: String,
    pub state: State,
    pub turns: u32,
    pub calls: usize,
}

#[derive(Default)]
struct Registry {
    next: u64,
    live: BTreeMap<u64, (Status, CancellationToken)>,
}

#[derive(Default)]
pub struct Agents(Mutex<Registry>);

pub(crate) struct Registration<'a> {
    agents: &'a Agents,
    id: u64,
    pub cancel: CancellationToken,
}

impl Agents {
    pub(crate) fn register(&self, kind: &str, parent: &CancellationToken) -> Registration<'_> {
        let cancel = parent.child_token();
        let mut registry = self.0.lock().unwrap();
        registry.next += 1;
        let id = registry.next;
        let status = Status {
            id,
            kind: kind.to_owned(),
            state: State::Queued,
            turns: 0,
            calls: 0,
        };
        registry.live.insert(id, (status, cancel.clone()));
        Registration {
            agents: self,
            id,
            cancel,
        }
    }

    pub(crate) fn all(&self) -> Vec<Status> {
        let registry = self.0.lock().unwrap();
        registry
            .live
            .values()
            .map(|(status, cancel)| {
                let mut row = status.clone();
                if cancel.is_cancelled() {
                    row.state = State::Stopping;
                }
                row
            })
            .collect()
    }

    pub(crate) fn stop(&self, id: u64) -> bool {
        let cancel = {
            let registry = self.0.lock().unwrap();
            registry.live.get(&id).map(|(_, cancel)| cancel.clone())
        };
        let Some(cancel) = cancel else { return false };
        cancel.cancel();
        true
    }
}

impl Registration<'_> {
    fn update(&self, change: impl FnOnce(&mut Status)) {
        let mut registry = self.agents.0.lock().unwrap();
        if let Some((status, _)) = registry.live.get_mut(&self.id) {
            change(status);
        }
    }

    pub(crate) fn running(&self) {
        self.update(|status| status.state = State::Running);
    }

    pub(crate) fn observe(&self, event: &AgentEvent) {
        match event {
            AgentEvent::MessageEnd { .. } => self.update(|status| status.turns += 1),
            AgentEvent::ToolEnd { .. } => self.update(|status| status.calls += 1),
            _ => {}
        }
    }
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        self.agents.0.lock().unwrap().live.remove(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stopping_a_queued_task_spares_its_parent_and_siblings_and_ids_are_not_reused() {
        let agents = Agents::default();
        let parent = CancellationToken::new();
        let first = agents.register("explore", &parent);
        let second = agents.register("explore", &parent);
        first.running();
        assert_eq!(agents.all()[1].state, State::Queued);
        assert!(agents.stop(second.id));
        assert!(second.cancel.is_cancelled());
        assert!(!first.cancel.is_cancelled() && !parent.is_cancelled());
        assert_eq!(agents.all()[1].state, State::Stopping);
        let old = second.id;
        drop(second);
        let next = agents.register("general", &parent);
        assert!(!agents.stop(old));
        assert!(!next.cancel.is_cancelled());
        parent.cancel();
        assert!(first.cancel.is_cancelled() && next.cancel.is_cancelled());
        drop((first, next));
        assert!(agents.all().is_empty());
    }
}
