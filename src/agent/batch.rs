//! Clear calls in reply order and run independent neighbours together. A dependent call's
//! checks (including edit previews) must see the results of the calls it follows.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use futures_util::future::join_all;
use serde_json::Value;

use crate::agent::Run;
use crate::agent::child;
use crate::agent::doom_loop;
use crate::agent::model_text;
use crate::conversation::message::{Message, ToolCall, ToolResult};
use crate::live::event::AgentEvent;
use crate::live::prompt::{Prompt, Reply};
use crate::mode::{self, DoomLoop};
use crate::permission::catalog;
use crate::permission::gate::{self, Ask, Decision};
use crate::permission::rule::{self, Action, Rule};
use crate::text::template::fill;
use crate::tools::{self, AnyTool, Output, Refusal, ToolCx};

pub struct Batch {
    pub results: Vec<(ToolResult, u64)>,
    /// The user declined without a word: stop the run.
    pub stop: bool,
}

/// A call that may run, and what it was cleared for.
struct Cleared {
    tool: Arc<dyn AnyTool>,
    args: Value,
    asks: Vec<Ask>,
}

/// A shell can change the working directory even when its asks only name reads. Unknown
/// effects and interactive tools also run alone. Tasks have their own bounded parallelism.
fn independent(a: &Cleared, b: &Cleared) -> bool {
    let (left, right) = (a.tool.spec().name.as_str(), b.tool.spec().name.as_str());
    if left == tools::TASK || right == tools::TASK {
        return left == right
            && (a.args["task_id"].is_null() || a.args["task_id"] != b.args["task_id"]);
    }
    if [left, right].contains(&catalog::BASH.name) {
        return false;
    }
    let known = |call: &Cleared| {
        !call.asks.is_empty()
            && call.asks.iter().all(|ask| {
                [
                    catalog::READ.name,
                    catalog::SEARCH.name,
                    catalog::EDIT.name,
                    catalog::EXTERNAL_DIRECTORY.name,
                    catalog::DOOM_LOOP.name,
                    catalog::OBSCURA.name,
                    catalog::FORUM.name,
                    catalog::GITHUB.name,
                    catalog::MCP.name,
                ]
                .contains(&ask.permission.as_str())
            })
    };
    known(a) && known(b) && !overwrites(a, b) && !overwrites(b, a)
}

/// Targets have already been resolved by the tool. A directory covers its whole subtree;
/// a read-only MCP tool does not tell us which files it might look at.
fn overwrites(writer: &Cleared, other: &Cleared) -> bool {
    writer
        .asks
        .iter()
        .filter(|a| a.permission == catalog::EDIT.name)
        .flat_map(|a| &a.patterns)
        .any(|target| {
            other.asks.iter().any(|ask| {
                ask.permission == catalog::MCP.name
                    || ([catalog::READ.name, catalog::SEARCH.name, catalog::EDIT.name]
                        .contains(&ask.permission.as_str())
                        && ask.patterns.iter().any(|path| overlaps(target, path)))
            })
        })
}

fn overlaps(a: &str, b: &str) -> bool {
    // Missing targets may not have a canonical case yet on case-insensitive volumes.
    let (a, b) = (a.to_lowercase(), b.to_lowercase());
    let (left, right) = (Path::new(&a), Path::new(&b));
    a == "."
        || b == "."
        || left.is_absolute() != right.is_absolute()
        || left.starts_with(right)
        || right.starts_with(left)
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

pub(super) async fn run<'a>(run: &'a Run<'a>, history: &[Message], calls: &'a [ToolCall]) -> Batch {
    let mut results = Vec::with_capacity(calls.len());
    let mut locks = Locks::new();
    let mut stop = false;
    while results.len() < calls.len() {
        let remaining = &calls[results.len()..];
        // A child in the previous group may have exhausted the shared budget.
        if !run.shared.budget.admit(
            &run.cx.app.settings.budget,
            crate::live::budget::Step::Batch(0),
            run.cx.emit,
        ) {
            let refused =
                refuse_all(run, remaining, "budget", crate::live::budget::refused()).await;
            results.extend(refused.results);
            break;
        }
        let mut group = Vec::new();
        for call in remaining {
            let slot = if stop {
                Err(Refused::new("rejected", model_text::get().rejected.clone()))
            } else {
                let i = results.len() + group.len();
                let looping = doom_loop::looping(history, calls, i);
                let Some(slot) = clear(run, &mut locks, looping, call, history, &group).await
                else {
                    break;
                };
                slot
            };
            if let Err(refused) = &slot {
                stop |= refused.stop;
            }
            group.push(slot);
        }
        let changes = group.iter().flatten().any(|c| {
            c.asks
                .iter()
                .any(|a| catalog::changes_things(&a.permission))
        });
        if changes && run.root().before.get().is_none() {
            snapshot(run).await;
        }
        let (done, declined) = settle(run, remaining, group).await;
        results.extend(done);
        stop |= declined;
    }
    Batch { results, stop }
}

/// Snapshots cover every command. Verification skips the session plan and commands known
/// to leave project sources alone, including PLAN's inspections and checks.
fn changes_project(tool: &str, asks: &[Ask], plan_file: &str) -> bool {
    asks.iter().any(|ask| {
        let permission = ask.permission.as_str();
        if permission == catalog::EDIT.name {
            return ask.patterns.iter().any(|path| path != plan_file);
        }
        if permission == catalog::BASH.name {
            // LSP lookups and job controls also ask for shell permission.
            let plan = mode::all().iter().find(|m| m.plan_exit);
            return tool == catalog::BASH.name
                && ask.patterns.iter().any(|command| {
                    plan.is_none_or(|m| {
                        rule::evaluate(&m.lock, permission, command) != Action::Allow
                    })
                });
        }
        catalog::changes_things(permission)
    })
}

/// Keeps the files as they are, before the first call that may change them runs. When the
/// shadow fails here, the frontend hears it once.
async fn snapshot(run: &Run<'_>) {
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
) -> (Vec<(ToolResult, u64)>, bool) {
    let settled = join_all(slots.into_iter().zip(calls).map(|(slot, call)| async move {
        let mut stop = false;
        (run.cx.emit)(AgentEvent::ToolStart {
            call_id: call.id.clone(),
            name: call.name.clone(),
            arguments: call.arguments.clone(),
        });
        let start = crate::io::clock::instant();
        let done = match slot {
            Err(refused) => ToolResult {
                asks: refused.asks,
                refused: Some(refused.kind.to_owned()),
                ..result(call, Output::error(refused.why))
            },
            Ok(cleared) => {
                let tcx = tool_cx(run, &call.id);
                let out = if cleared.tool.stops_on_cancel() {
                    cleared.tool.run(cleared.args, &tcx).await
                } else {
                    tokio::select! {
                        biased;
                        () = run.cancel.cancelled() => Output::cancelled(),
                        out = cleared.tool.run(cleared.args, &tcx) => out,
                    }
                };
                stop = out.stop;
                let disposable =
                    run.cx.app.settings.isolation.is_some() && call.name == catalog::BASH.name;
                if !disposable
                    && !out.is_error
                    && changes_project(&call.name, &cleared.asks, &run.plan_file)
                {
                    run.root().changed.store(true, Ordering::Relaxed);
                }
                ToolResult {
                    asks: cleared.asks,
                    ..result(call, out)
                }
            }
        };
        let elapsed_ms = start.elapsed().as_millis() as u64;
        (run.cx.emit)(AgentEvent::ToolEnd {
            result: done.clone(),
        });
        ((done, elapsed_ms), stop)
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
    locks: &mut Locks,
    looping: Option<usize>,
    call: &'a ToolCall,
    history: &[Message],
    group: &[Slot],
) -> Option<Slot> {
    let (cleared, preview, confirm) = match prepare(run, looping, call, history) {
        Ok(checked) => checked,
        // An earlier write may make an invalid call valid. Check again after it lands.
        Err(_) if group.iter().any(Result::is_ok) => return None,
        Err(why) => return Some(Err(why)),
    };
    if group.iter().flatten().any(|c| !independent(c, &cleared)) {
        return None;
    }
    Some(approve(run, locks, call, cleared, preview, confirm).await)
}

fn prepare<'a>(
    run: &'a Run<'a>,
    looping: Option<usize>,
    call: &'a ToolCall,
    history: &[Message],
) -> Result<(Cleared, Option<String>, bool), Refused> {
    let (cx, shared) = (run.cx, run.shared);
    let mode = shared.mode();
    let text = model_text::get();
    if run.cancel.is_cancelled() {
        return Err(Refused::new("cancelled", tools::text().cancelled.clone()));
    }
    let tool = cx.tools.get(&call.name).ok_or_else(|| {
        Refused::new(
            "unknown_tool",
            fill(
                &text.unknown_tool,
                &[
                    ("name", &call.name),
                    ("available", &cx.tools.names_for(mode)),
                ],
            ),
        )
    })?;
    let mut args: Value = serde_json::from_str(&call.arguments).map_err(|e| {
        Refused::new(
            "bad_json",
            fill(&text.bad_json, &[("error", &e.to_string())]),
        )
    })?;

    if call.name == tools::TASK
        && let Some(Value::String(id)) = args.get_mut("task_id")
    {
        *id = child::task_id(history, id).to_owned();
    }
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
    let tcx = tool_cx(run, &call.id);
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
    Ok((Cleared { tool, args, asks }, check.preview, check.confirm))
}

async fn approve<'a>(
    run: &'a Run<'a>,
    locks: &mut Locks,
    call: &'a ToolCall,
    cleared: Cleared,
    preview: Option<String>,
    confirm: bool,
) -> Slot {
    let mode = run.shared.mode();
    let text = model_text::get();
    let asks = &cleared.asks;
    let lock = locks
        .entry(mode.id.as_str())
        .or_insert_with(|| mode.locks(&run.plan_file));
    let policy = mode.policy(&run.cx.app.settings.permission, lock);
    let decision = match policy.decide(asks) {
        Decision::Allow if confirm => Decision::Ask,
        decision => decision,
    };
    match decision {
        Decision::Allow => Ok(cleared),
        Decision::Deny(what) => {
            let why = fill(&text.denied, &[("what", &what)]);
            Err(Refused::new("denied", why).asked(cleared.asks))
        }
        Decision::Ask => {
            let prompt = Prompt::Permission {
                tool: call.name.clone(),
                asks: asks.clone(),
                preview,
                confirm,
            };
            let refused = match tool_cx(run, &call.id).ask(prompt).await {
                Some(Reply::Yes) => return Ok(cleared),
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
                    let (kind, why) = if confirm {
                        ("unconfirmed", &text.unconfirmed)
                    } else {
                        ("non_interactive", &text.non_interactive)
                    };
                    let mode = &mode::unattended().id;
                    let what = gate::describe(asks);
                    Refused::new(kind, fill(why, &[("what", &what), ("mode", mode)]))
                }
                None => Refused::new("cancelled", tools::text().cancelled.clone()),
            };
            Err(refused.asked(cleared.asks))
        }
    }
}

fn tool_cx<'a>(run: &'a Run<'a>, call_id: &'a str) -> ToolCx<'a> {
    ToolCx {
        app: run.cx.app,
        shared: run.shared,
        emit: run.cx.emit,
        call_id,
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::agent::testing::{Harness, last_message, reply, shared, text};

    #[test]
    fn verification_distinguishes_inspection_from_possible_changes() {
        for (tool, permission, target, changed) in [
            ("bash", "bash", "git status", false),
            ("bash", "bash", "cargo check", false),
            ("bash", "bash", "cargo clippy --fix", true),
            ("bash", "bash_write", "echo hi > out", true),
            ("lsp", "bash", "rust-analyzer", false),
            ("bash_job", "bash", "bash_job list", false),
            ("server__call", "mcp", "server__call", false),
            ("server__call", "mcp_write", "server__call", true),
            ("write", "edit", "plan.md", false),
            ("write", "edit", "src/main.rs", true),
        ] {
            let asks = [Ask::new(permission, target)];
            assert_eq!(changes_project(tool, &asks, "plan.md"), changed, "{target}");
        }
    }

    #[test]
    fn edits_conflict_with_ancestors_and_descendants_but_not_siblings() {
        let tools = tools::Registry::builtin(None);
        let call = |name, permission, path: &str| Cleared {
            tool: tools.get(name).unwrap(),
            args: json!({}),
            asks: vec![Ask::new(permission, path)],
        };
        let edit = call("write", "edit", "src/a");
        let search = call("grep", "search", "src");
        let read = call("read", "read", "src/a");
        assert!(independent(&read, &search));
        assert!(independent(&edit, &call("write", "edit", "src/abc")));
        assert!(!independent(&edit, &search));
        assert!(!independent(&read, &edit));
        assert!(!independent(&edit, &call("fs", "edit", "src/a/b")));
        assert!(!independent(&search, &call("bash", "bash", "cd src")));
    }

    #[tokio::test]
    async fn dependent_checks_see_earlier_changes_in_the_same_reply() {
        let calls = [
            ("a", "write", json!({"path": "a", "content": "old"})),
            (
                "b",
                "edit",
                json!({"path": "a", "old_text": "old", "new_text": "new"}),
            ),
            ("c", "fs", json!({"action": "move", "path": "a", "to": "b"})),
            ("d", "read", json!({"path": "b"})),
        ];
        let h = Harness::new(vec![reply("", &calls, "tool_calls"), text("done")]).await;
        let (_, _, events) = h.run(&shared("auto"), |_, _| {}).await;
        let last = last_message(&h.requests()[1]);
        assert!(last["content"].as_str().unwrap().contains("new"), "{last}");
        let started: Vec<_> = events
            .iter()
            .filter(|e| e["type"] == "tool_start")
            .map(|e| e["call_id"].as_str().unwrap())
            .collect();
        assert_eq!(started, ["a", "b", "c", "d"]);
    }
}
