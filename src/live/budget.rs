//! A task and all its child runs share counters. Never hold the counter lock across an await.
use std::sync::{LazyLock, Mutex};

use serde::Deserialize;

use super::event::AgentEvent;
use crate::config::settings::{Budget, OnLimit};
use crate::data;
use crate::text::template::fill;

static TEXT: LazyLock<Notice> = data::load!("commands/budget.toml", "notice");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Notice {
    warning: String,
    paused: String,
    stopped: String,
    exhausted: String,
    refused: String,
    session: String,
    task: String,
    turns: String,
    tools: String,
}

pub fn refused() -> &'static str {
    &TEXT.refused
}

#[derive(Default, Clone, Copy)]
pub struct Counts {
    pub session: u64,
    pub task: u64,
    pub turns: u64,
    pub tools: u64,
}

#[derive(Default)]
struct State {
    counts: Counts,
    warned: bool,
    blocked: Option<String>,
}

#[derive(Default)]
pub struct Meter {
    state: Mutex<State>,
    // When limits are enabled, settle each reply before admitting another billable request.
    pub(crate) request: tokio::sync::Mutex<()>,
}

pub(crate) enum Step {
    Request,
    Batch(u64),
    Charge(u64),
}

impl Meter {
    pub fn counts(&self) -> Counts {
        self.state.lock().unwrap().counts
    }

    pub fn open(&self, session: u64) {
        *self.state.lock().unwrap() = State {
            counts: Counts {
                session,
                ..Counts::default()
            },
            ..State::default()
        };
    }

    pub(crate) fn begin(&self, session: u64, b: &Budget) {
        let mut state = self.state.lock().unwrap();
        if b.on_limit == OnLimit::Pause || !b.enabled {
            state.blocked = None;
        }
        state.warned = false;
        state.counts = Counts {
            session: session.max(state.counts.session),
            ..Counts::default()
        };
    }

    pub(crate) fn blocked(&self) -> bool {
        self.state.lock().unwrap().blocked.is_some()
    }

    pub(crate) fn admit(&self, b: &Budget, step: Step, emit: &dyn Fn(AgentEvent)) -> bool {
        let mut state = self.state.lock().unwrap();
        let before = state.counts;
        let mut next = before;
        match step {
            Step::Request => next.turns = next.turns.saturating_add(1),
            Step::Batch(n) => next.tools = next.tools.saturating_add(n),
            Step::Charge(cost) => {
                next.task = next.task.saturating_add(cost);
                next.session = next.session.saturating_add(cost);
            }
        }
        if !b.enabled {
            state.counts = next;
            return true;
        }
        if let Some(note) = state.blocked.clone() {
            if matches!(step, Step::Charge(_)) {
                state.counts = next;
            }
            let repeat = !state.warned;
            state.warned = true;
            drop(state);
            if repeat {
                emit(AgentEvent::Budget {
                    note,
                    blocked: true,
                });
            }
            return false;
        }
        // Charges are observations, not reservations: always record a reply even if it overshot.
        let denied = if matches!(step, Step::Charge(_)) {
            None
        } else if before.session >= b.session_micros {
            Some(TEXT.exhausted.clone())
        } else {
            let resource = if before.task >= b.task_micros {
                Some(&TEXT.task)
            } else if next.turns > b.max_turns_per_task {
                Some(&TEXT.turns)
            } else if next.tools > b.max_tool_calls_per_task {
                Some(&TEXT.tools)
            } else {
                None
            };
            resource.map(|name| {
                fill(
                    match b.on_limit {
                        OnLimit::Pause => &TEXT.paused,
                        OnLimit::Stop => &TEXT.stopped,
                    },
                    &[("resource", name)],
                )
            })
        };
        if let Some(note) = denied {
            state.blocked = Some(note.clone());
            state.warned = true;
            drop(state);
            emit(AgentEvent::Budget {
                note,
                blocked: true,
            });
            return false;
        }
        state.counts = next;
        if !state.warned
            && let Some((_, _, resource)) = [
                (next.session, b.session_micros, &TEXT.session),
                (next.task, b.task_micros, &TEXT.task),
                (next.turns, b.max_turns_per_task, &TEXT.turns),
                (next.tools, b.max_tool_calls_per_task, &TEXT.tools),
            ]
            .into_iter()
            .find(|&(used, cap, _)| {
                cap > 0 && u128::from(used) * 100 >= u128::from(cap) * u128::from(b.warning_percent)
            })
        {
            state.warned = true;
            drop(state);
            let note = fill(
                &TEXT.warning,
                &[
                    ("resource", resource),
                    ("percent", &b.warning_percent.to_string()),
                ],
            );
            emit(AgentEvent::Budget {
                note,
                blocked: false,
            });
        }
        true
    }
}
