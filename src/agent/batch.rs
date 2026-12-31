//! One reply's tool calls: cleared one by one in the order the model made them (prompts stay
//! in order), then run together, with results kept in call order. An edit ends a group: what comes
//! after it is cleared once it has landed, and so sees the file as it left it.
//! CEILING: a file that a shell command or a subagent writes is not waited for. Upgrade: compare
//! the paths a later call names with what they changed.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures_util::future::join_all;
use serde_json::Value;

use crate::agent::Run;
use crate::agent::doom_loop;
use crate::agent::model_text;
use crate::conversation::message::{Message, ToolCall, ToolResult};
use crate::io;
use crate::live::event::AgentEvent;
use crate::live::prompt::{Prompt, Reply};
use crate::mode::{self, DoomLoop};
use crate::permission::catalog;
use crate::permission::gate::{self, Ask, By, Decision};
use crate::permission::rule::Rule;
use crate::text::template::fill;
use crate::tools::{self, AnyTool, Output, Refusal, Registry, ToolCx};

pub struct Batch {
    /// Each call's result, and how long it ran.
    pub results: Vec<(ToolResult, Duration)>,
    /// The user declined without a word: stop the run.
    pub stop: bool,
}

/// A call that may run, and what it was cleared for.
struct Cleared {
    tool: Arc<dyn AnyTool>,
    args: Value,
    asks: Vec<Ask>,
    /// Where it was checked, and so where it runs.
    cwd: PathBuf,
}

impl Cleared {
    fn asks(&self, of: impl Fn(&Ask) -> bool) -> bool {
        self.asks.iter().any(of)
    }
}

/// Why a call does not run: what the model is told, and whether the run stops there.
struct Refused {
    why: String,
    /// Recorded with the result; see `ToolResult::refused`.
    kind: &'static str,
    /// What it needed permission for, when it got as far as asking.
    asks: Vec<Ask>,
    stop: bool,
}

impl Refused {
    fn new(kind: &'static str, why: String) -> Self {
        Self {
            why,
            kind,
            asks: Vec::new(),
            stop: false,
        }
    }

    fn asked(self, asks: Vec<Ask>) -> Self {
        Self { asks, ..self }
    }
}

/// A call cleared to run, or why it does not.
type Slot = Result<Cleared, Refused>;

/// Each mode's locks, filled once a batch for the mode in force at each call.
type Locks = HashMap<&'static str, Vec<Rule>>;

/// `tools` are the ones the request these calls answer offered.
pub(super) async fn run<'a>(
    run: &'a Run<'a>,
    tools: &Registry,
    history: &[Message],
    calls: &'a [ToolCall],
) -> Batch {
    let mut results = Vec::with_capacity(calls.len());
    let mut group = Vec::new();
    let mut locks = Locks::new();
    let mut stop = false;
    for (i, call) in calls.iter().enumerate() {
        let slot = if stop {
            Err(Refused::new("rejected", model_text::get().rejected.clone()))
        } else {
            let looping = doom_loop::looping(history, calls, i);
            clear(run, tools, &mut locks, looping, call).await
        };
        let edits = match &slot {
            Ok(cleared) => cleared.asks(|a| a.permission == catalog::EDIT.name),
            Err(refused) => {
                stop |= refused.stop;
                false
            }
        };
        group.push(slot);
        if edits || i + 1 == calls.len() {
            if group.iter().flatten().any(|c| c.asks(Ask::changes_things)) {
                run.root().changed.store(true, Ordering::Relaxed);
                snapshot(run).await;
            }
            let group = std::mem::take(&mut group);
            let (done, declined) = settle(run, &calls[results.len()..=i], group).await;
            results.extend(done);
            stop |= declined;
        }
    }
    Batch { results, stop }
}

/// Keeps the files as they are, before the first call that may change them runs. When the
/// shadow fails here, the frontend hears it once.
async fn snapshot(run: &Run<'_>) {
    if run.root().before.get().is_some() {
        return;
    }
    let shadow = run.cx.shadow;
    let was_on = shadow.off().is_none();
    // Subagents changing files at once wait for the one snapshot rather than take their own.
    let taken = run
        .root()
        .before
        .get_or_try_init(|| async { shadow.take().await.ok_or(()) })
        .await;
    if taken.is_err()
        && let Some(why) = shadow.off().filter(|_| was_on)
    {
        (run.cx.emit)(AgentEvent::SnapshotOff { why });
    }
}

/// None of the calls run, each refused with `why`, recorded as `kind`; they still get their start
/// and end.
pub(super) async fn refuse_all<'a>(
    run: &'a Run<'a>,
    calls: &'a [ToolCall],
    kind: &'static str,
    why: &str,
) -> Batch {
    let slots = calls
        .iter()
        .map(|_| Err(Refused::new(kind, why.to_owned())))
        .collect();
    Batch {
        results: settle(run, calls, slots).await.0,
        stop: false,
    }
}

/// Polled in order, so tools start, and results come back, in the order they were called.
/// A refused call gets its start and end too, so a frontend shows every call's fate. `true` when
/// a call says the run should stop (a subagent the user turned down).
async fn settle<'a>(
    run: &'a Run<'a>,
    calls: &'a [ToolCall],
    slots: Vec<Slot>,
) -> (Vec<(ToolResult, Duration)>, bool) {
    let settled = join_all(slots.into_iter().zip(calls).map(|(slot, call)| async move {
        let mut stop = false;
        (run.cx.emit)(AgentEvent::ToolStart {
            call_id: call.id.clone(),
            name: call.name.clone(),
            arguments: call.arguments.clone(),
        });
        let started = io::clock::instant();
        let done = match slot {
            Err(refused) => ToolResult {
                asks: refused.asks,
                refused: Some(refused.kind.to_owned()),
                ..result(call, Output::error(refused.why))
            },
            Ok(cleared) => {
                let tcx = tool_cx(run, &call.id, cleared.cwd);
                let out = if cleared.tool.stops_on_cancel() {
                    cleared.tool.run(cleared.args, &tcx).await
                } else {
                    tokio::select! {
                        out = cleared.tool.run(cleared.args, &tcx) => out,
                        () = run.cancel.cancelled() => Output::cancelled(),
                    }
                };
                stop = out.stop;
                ToolResult {
                    asks: cleared.asks,
                    ..result(call, out)
                }
            }
        };
        (run.cx.emit)(AgentEvent::ToolEnd {
            result: done.clone(),
        });
        ((done, started.elapsed()), stop)
    }))
    .await;
    let stop = settled.iter().any(|(_, stop)| *stop);
    (settled.into_iter().map(|(done, _)| done).collect(), stop)
}

/// Everything a call must pass before it runs, in order: not cancelled, a known tool, valid
/// JSON, not a loop, the tool's own check, then the permission policy (asking if it says so).
/// The mode is read per call: a switch at one call's prompt governs the calls after it.
async fn clear<'a>(
    run: &'a Run<'a>,
    offered: &Registry,
    locks: &mut Locks,
    looping: Option<usize>,
    call: &'a ToolCall,
) -> Slot {
    let (cx, shared) = (run.cx, run.shared);
    let mode = shared.mode();
    let text = model_text::get();
    if run.cancel.is_cancelled() {
        return Err(Refused::new("cancelled", tools::text().cancelled.clone()));
    }
    let tool = offered.get(&call.name).ok_or_else(|| {
        Refused::new(
            "unknown_tool",
            fill(
                &text.unknown_tool,
                &[("name", &call.name), ("available", &offered.names())],
            ),
        )
    })?;
    let args: Value = serde_json::from_str(&call.arguments).map_err(|e| {
        Refused::new(
            "bad_json",
            fill(&text.bad_json, &[("error", &e.to_string())]),
        )
    })?;

    let mut asks = Vec::new();
    if let Some(count) = looping {
        match mode.doom_loop {
            DoomLoop::TellModel => {
                return Err(Refused::new(
                    "doom_loop",
                    fill(&text.doom_loop, &[("count", &count.to_string())]),
                ));
            }
            DoomLoop::Ask => asks.push(Ask::new(catalog::DOOM_LOOP.name, call.name.clone())),
        }
    }
    let project = || cx.app.paths.project.clone();
    let tcx = tool_cx(run, &call.id, shared.cwd().unwrap_or_else(project));
    let check = tool.check(&args, &tcx).map_err(|refusal| match refusal {
        Refusal::InvalidArgs(error) => Refused::new(
            "invalid_arguments",
            fill(
                &text.invalid_arguments,
                &[("name", &call.name), ("error", &error)],
            ),
        ),
        Refusal::Refused(why) => Refused::new("check", why),
    })?;
    asks.extend(check.asks);

    let lock = locks
        .entry(mode.id.as_str())
        .or_insert_with(|| mode.locks(&run.plan_file));
    let policy = mode.policy(&cx.app.settings.permission, lock);
    let decision = match policy.decide(&asks) {
        Decision::Allow if check.confirm => Decision::Ask,
        decision => decision,
    };
    let cleared = |asks| Cleared {
        tool: tool.clone(),
        args,
        asks,
        cwd: tcx.cwd.clone(),
    };
    match decision {
        Decision::Allow => Ok(cleared(asks)),
        Decision::Deny { what, by } => {
            let why = match by {
                By::Rule => &text.denied,
                By::Mode => &text.locked,
            };
            let why = fill(why, &[("what", &what), ("mode", &mode.label)]);
            Err(Refused::new("denied", why).asked(asks))
        }
        Decision::Ask => {
            let prompt = Prompt::Permission {
                tool: call.name.clone(),
                asks: asks.clone(),
                preview: check.preview,
                confirm: check.confirm,
            };
            let refused = match tcx.ask(prompt).await {
                Some(Reply::Yes) => return Ok(cleared(asks)),
                Some(Reply::No { feedback: Some(f) } | Reply::Text(f)) => Refused::new(
                    "rejected_with_feedback",
                    fill(&text.rejected_with_feedback, &[("feedback", &f)]),
                ),
                Some(Reply::No { feedback: None } | Reply::Choice(_) | Reply::Answers(_)) => {
                    Refused {
                        stop: true,
                        ..Refused::new("rejected", text.rejected.clone())
                    }
                }
                Some(Reply::Unavailable) => {
                    let (kind, why) = if check.confirm {
                        ("unconfirmed", &text.unconfirmed)
                    } else {
                        ("non_interactive", &text.non_interactive)
                    };
                    let mode = &mode::unattended().id;
                    let what = gate::describe(&asks);
                    Refused::new(kind, fill(why, &[("what", &what), ("mode", mode)]))
                }
                None => Refused::new("cancelled", tools::text().cancelled.clone()),
            };
            Err(refused.asked(asks))
        }
    }
}

fn tool_cx<'a>(run: &'a Run<'a>, call_id: &'a str, cwd: PathBuf) -> ToolCx<'a> {
    ToolCx {
        app: run.cx.app,
        shared: run.shared,
        emit: run.cx.emit,
        call_id,
        cwd,
        plan_file: &run.plan_file,
        cancel: run.cancel.clone(),
        run: Some(run),
    }
}

fn result(call: &ToolCall, out: Output) -> ToolResult {
    ToolResult {
        call_id: call.id.clone(),
        name: call.name.clone(),
        content: out.content,
        is_error: out.is_error,
        details: out.details,
        asks: Vec::new(),
        refused: None,
        usage: out.usage,
    }
}
