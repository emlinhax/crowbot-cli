//! Offline, in-process benchmarks. Only the durations should vary between runs of a build.

mod mcp;
mod output;
mod render;
mod scratch;
mod search;
mod serialize;
mod session;
mod symbols;
#[cfg(test)]
mod tests;

use std::hint::black_box;
use std::sync::LazyLock;

use anyhow::{Result, ensure};
use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Command, Ctx, Outcome, Scope, Spec};
use crate::agent::context;
use crate::api::wire::{Replay, WireMessage};
use crate::config::settings;
use crate::conversation::message::{Assistant, Finish, Message, Part, ToolCall, ToolResult};
use crate::io::clock;
use crate::text::template::fill;
use crate::tools::Registry;
use crate::{data, mode, models};
use scratch::Scratch;

static SPEC: LazyLock<Spec> = super::spec!("benchmark", "suites" => WORK.suites.join("|"));
static WORK: LazyLock<Workload> = data::load!("commands/benchmark.toml", "workload");
static TEXT: LazyLock<Text> = data::load!("commands/benchmark.toml", "text");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Workload {
    suites: Vec<String>,
    iterations: usize,
    turns: usize,
    read_lines: usize,
    files: usize,
    blocks: usize,
    schemas: usize,
    declarations: usize,
    render_width: usize,
    render_sections: usize,
    markdown: String,
    output_lines: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    invalid: String,
    unstable: String,
    session: String,
}

pub struct Benchmark;

impl Command for Benchmark {
    fn spec(&self) -> &Spec {
        &SPEC
    }

    fn run<'a>(&'a self, cx: &'a Ctx<'a>, args: &'a [String]) -> BoxFuture<'a, Result<Outcome>> {
        Box::pin(async move {
            let suites = match args {
                [] => WORK.suites.as_slice(),
                [only] if WORK.suites.contains(only) => args,
                _ => return Err(cx.usage(&SPEC)),
            };
            let dir = cx.app.paths.tmp_dir();
            let mut rows = Vec::new();
            for suite in suites {
                let name = suite.as_str();
                let mut scratch = Scratch::new(&dir);
                let row = match name {
                    "context" => {
                        let input = transcript();
                        measure(
                            name,
                            || async { Ok(context::build(None, &input)) },
                            |out| context_counts(&input, out),
                        )
                        .await?
                    }
                    "search" => search::run(&mut scratch).await?,
                    "startup" => {
                        measure(name, || async { startup() }, |counts| Ok(counts.clone())).await?
                    }
                    "mcp" => mcp::run().await?,
                    "symbols" => {
                        let [cold, warm] = symbols::run(&mut scratch).await?;
                        rows.push(cold.to_string());
                        warm
                    }
                    "session" => session::run(&mut scratch).await?,
                    "render" => render::run().await?,
                    "serialize" => serialize::run().await?,
                    "output" => output::run().await?,
                    _ => return Err(cx.usage(&SPEC)),
                };
                scratch.clean()?;
                rows.push(row.to_string());
            }
            let report = rows.join("\n");
            Ok(match cx.scope {
                Scope::Cli => report,
                Scope::Session => fill(&TEXT.session, &[("report", &report)]),
            }
            .into())
        })
    }
}

fn invalid(name: &str) -> String {
    fill(&TEXT.invalid, &[("name", name)])
}

// Warm up lazy catalogs and filesystem caches. Compare counters outside each timed region.
async fn measure<T, F: Future<Output = Result<T>>>(
    name: &str,
    run: impl Fn() -> F,
    counts: impl Fn(&T) -> Result<Value>,
) -> Result<Value> {
    let expected = counts(&run().await?)?;
    let mut samples = Vec::with_capacity(WORK.iterations);
    for _ in 0..WORK.iterations {
        let start = clock::instant();
        let result = black_box(run().await?);
        samples.push(start.elapsed().as_nanos());
        ensure!(
            counts(&result)? == expected,
            "{}",
            fill(&TEXT.unstable, &[("name", name)])
        );
    }
    samples.sort_unstable();
    Ok(json!({
        "benchmark": name, "iterations": samples.len(),
        "median_ns": samples[samples.len() / 2], "counts": expected,
    }))
}

fn transcript() -> Vec<Message> {
    let body = (1..=WORK.read_lines)
        .map(|i| format!("{i:>6}\tpub const VALUE_{i}: usize = {i};"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut messages = vec![Message::User {
        parts: vec![Part::Text {
            text: "Compare the latest revisions.".into(),
        }],
    }];
    for i in 0..WORK.turns {
        let file = i.min(WORK.turns - 2);
        let call = ToolCall {
            id: i.to_string(),
            name: "read".into(),
            arguments: json!({"path": format!("src/file_{file}.rs")}).to_string(),
        };
        let result = ToolResult {
            call_id: call.id.clone(),
            name: call.name.clone(),
            content: body.clone(),
            is_error: false,
            details: None,
            asks: Vec::new(),
            refused: None,
            usage: None,
        };
        messages.push(Message::Assistant(Assistant {
            parts: vec![Part::ToolCall(call)],
            model: "offline".into(),
            finish: Finish::ToolCalls,
            effort: None,
            usage: None,
            error: None,
            request_id: None,
        }));
        messages.push(Message::Tool(result));
    }
    messages
}

fn context_counts(input: &[Message], out: &[Message]) -> Result<Value> {
    let tool_bytes = |messages: &[Message]| {
        messages
            .iter()
            .filter_map(|m| match m {
                Message::Tool(r) => Some(r.content.len()),
                _ => None,
            })
            .sum::<usize>()
    };
    let before = tool_bytes(input);
    let after = tool_bytes(out);
    ensure!(
        out.len() == input.len() && after > 0 && after < before,
        "{}",
        invalid("context")
    );
    let replay = Replay {
        model: "offline",
        reasoning: false,
    };
    let wire: Vec<_> = out
        .iter()
        .map(|m| WireMessage::from_message(m, &replay))
        .collect();
    Ok(json!({
        "messages": out.len(), "input_tool_bytes": before, "output_tool_bytes": after,
        "wire_messages_bytes": serde_json::to_vec(&wire)?.len(),
    }))
}

// A directory is never a runnable shell, and a multi-component path avoids probing PATH.
fn registry() -> Registry {
    Registry::builtin(Some("./.."))
}

fn startup() -> Result<Value> {
    let rules = settings::default_rules();
    let models = models::snapshot();
    let modes = mode::all();
    let tools = registry();
    let wire = tools.wire();
    ensure!(
        !rules.is_empty() && !models.is_empty() && !modes.is_empty() && !wire.is_empty(),
        "{}",
        invalid("startup")
    );
    Ok(json!({
        "rules": rules.len(), "models": models.len(), "modes": modes.len(),
        "tools": wire.len(), "wire_tools_bytes": serde_json::to_vec(wire.as_ref())?.len(),
    }))
}
