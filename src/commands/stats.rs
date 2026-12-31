//! Profile the saved branch, not the process: a rewind drops the corresponding measurements.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use futures_util::future::BoxFuture;
use serde::Deserialize;

use super::{Command, Ctx, Outcome, Spec};
use crate::conversation::message::{Message, Usage};
use crate::data;
use crate::session::transcript::Transcript;
use crate::text::{template::fill, units::usd_micros};

static SPEC: LazyLock<Spec> = super::spec!("stats");
static TEXT: LazyLock<Text> = data::load!("commands/stats.toml", "text");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    empty: String,
    summary: String,
    no_profile: String,
    profile: String,
    tool: String,
    turn: String,
    usage: String,
    missing: String,
    time: String,
}

pub struct Stats;

impl Command for Stats {
    fn spec(&self) -> &Spec {
        &SPEC
    }

    fn run<'a>(
        &'a self,
        cx: &'a Ctx<'a>,
        args: &'a [String],
    ) -> BoxFuture<'a, anyhow::Result<Outcome>> {
        Box::pin(async move {
            let turns = match args {
                [] => false,
                [flag] if flag == "--turns" => true,
                _ => return Err(cx.usage(&SPEC)),
            };
            let Some(transcript) = cx.saved_session()? else {
                return Ok(TEXT.empty.clone().into());
            };
            Ok(render(&transcript, turns).into())
        })
    }
}

#[derive(Default)]
struct ToolStats {
    calls: usize,
    elapsed: u64,
    bytes: usize,
}

fn usage(format: &str, u: Usage) -> String {
    fill(
        format,
        &[
            ("input", &u.input.to_string()),
            ("cached", &u.cached.to_string()),
            ("uncached", &u.input.saturating_sub(u.cached).to_string()),
            ("output", &u.output.to_string()),
            ("cost", &usd_micros(u.cost_micros)),
        ],
    )
}

fn render(transcript: &Transcript, detail: bool) -> String {
    let mut tools = BTreeMap::<&str, ToolStats>::new();
    let (mut turns, mut calls, mut errors, mut timed) = (0, 0, 0, 0);
    let (mut elapsed, mut saved) = (0_u64, 0_usize);
    let mut last = None;
    let mut lines = Vec::new();
    for (message, profile) in transcript.messages.iter().zip(&transcript.profiles) {
        match message {
            Message::Assistant(a) => {
                turns += 1;
                if let Some(p) = profile
                    && let Some(size) = p.request
                {
                    elapsed += p.elapsed_ms;
                    timed += 1;
                    saved += size.saved;
                    last = Some(size);
                }
                if detail {
                    let used = a.usage.map(|u| usage(&TEXT.usage, u));
                    let time =
                        profile.map(|p| fill(&TEXT.time, &[("ms", &p.elapsed_ms.to_string())]));
                    lines.push(fill(
                        &TEXT.turn,
                        &[
                            ("turn", &turns.to_string()),
                            ("model", &a.model),
                            ("usage", used.as_deref().unwrap_or(&TEXT.missing)),
                            ("elapsed", time.as_deref().unwrap_or(&TEXT.missing)),
                        ],
                    ));
                }
            }
            Message::Tool(r) => {
                calls += 1;
                errors += usize::from(r.is_error);
                if let Some(p) = profile {
                    let tool = tools.entry(&r.name).or_default();
                    tool.calls += 1;
                    tool.bytes += r.content.len();
                    tool.elapsed += p.elapsed_ms;
                }
            }
            Message::User { .. } => {}
        }
    }
    let summary = fill(
        &usage(&TEXT.summary, transcript.usage()),
        &[
            ("turns", &turns.to_string()),
            ("calls", &calls.to_string()),
            ("errors", &errors.to_string()),
        ],
    );
    let profile = last.map_or_else(
        || TEXT.no_profile.clone(),
        |s| {
            fill(
                &TEXT.profile,
                &[
                    ("count", &timed.to_string()),
                    ("elapsed", &elapsed.to_string()),
                    ("saved", &saved.to_string()),
                    ("system", &s.system.to_string()),
                    ("schemas", &s.schemas.to_string()),
                    ("messages", &s.messages.to_string()),
                    ("results", &s.tool_results.to_string()),
                ],
            )
        },
    );
    for (name, tool) in tools {
        lines.push(fill(
            &TEXT.tool,
            &[
                ("name", name),
                ("calls", &tool.calls.to_string()),
                ("elapsed", &tool.elapsed.to_string()),
                ("bytes", &tool.bytes.to_string()),
            ],
        ));
    }
    format!("{summary}\n\n{profile}\n\n{}", lines.join("\n"))
        .trim_end()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::testing::{Harness, reply, shared, text};
    use serde_json::json;

    #[tokio::test]
    async fn profiling_follows_the_saved_branch_and_stays_off_the_wire() {
        let h = Harness::new(vec![
            reply("", &[("a", "read", json!({"path":"x"}))], "tool_calls"),
            text("done"),
        ])
        .await;
        h.write("x", "hello");
        let (_, mut t, events) = h.run(&shared("manual"), |_, _| {}).await;
        let read = || Transcript::open(t.file()).unwrap().0;
        let report = render(&read(), true);
        for expected in [
            "20 input",
            "4 output",
            "`read`: calls 1",
            "Reply 2",
            "Profiled replies: 2",
        ] {
            assert!(report.contains(expected), "{report}");
        }
        assert!(!json!(events).to_string().contains("elapsed_ms"));
        assert!(!json!(h.requests()).to_string().contains("elapsed_ms"));
        t.rewind(1).unwrap();
        let (old, _) = Transcript::open(t.file()).unwrap();
        assert!(render(&old, false).contains(&TEXT.no_profile));
        assert_eq!(old.profiles.len(), 1);
    }
}
