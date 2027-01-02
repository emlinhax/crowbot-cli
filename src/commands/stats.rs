//! `/stats`: what the conversation used, by model and by tool.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::LazyLock;

use futures_util::future::BoxFuture;
use serde::Deserialize;

use super::{Command, Ctx, Outcome, Spec};
use crate::data;
use crate::session::stats::{self, Used};
use crate::text::template::fill;
use crate::text::units;

static SPEC: LazyLock<Spec> = super::spec!("stats");
static TEXT: LazyLock<Text> = data::load!("commands/stats.toml", "text");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    none: String,
    body: String,
    tools: String,
    model: String,
    tool: String,
    gone: String,
    no_time: String,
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
            cx.no_args(&SPEC, args)?;
            let session = cx.session.as_ref().ok_or_else(|| cx.usage(&SPEC))?;
            let stats = stats::read(Path::new(&session.file))?;
            Ok(stats
                .filter(|stats| !stats.models.is_empty())
                .map_or_else(|| TEXT.none.clone(), |stats| render(&stats))
                .into())
        })
    }
}

fn render(stats: &stats::Stats) -> String {
    let cost: u64 = stats.models.values().map(|m| m.usage.cost_micros).sum();
    let models = rows(&TEXT.model, &stats.models, |used| used.usage.cost_micros);
    let mut text = fill(
        &TEXT.body,
        &[("cost", &units::usd_micros(cost)), ("models", &models)],
    );
    if !stats.tools.is_empty() {
        let tools = rows(&TEXT.tool, &stats.tools, |used| used.times as u64);
        text.push_str("\n\n");
        text.push_str(&fill(&TEXT.tools, &[("tools", &tools)]));
    }
    text
}

/// A table row for each of `all`, the one with the most `by` first.
fn rows(row: &str, all: &BTreeMap<String, Used>, by: impl Fn(&Used) -> u64) -> String {
    let mut all: Vec<_> = all.iter().collect();
    all.sort_by_key(|(_, used)| Reverse(by(used)));
    let rows = all.into_iter().map(|(name, used)| {
        let name = if name.is_empty() { &TEXT.gone } else { name };
        let vars = [
            ("name", name.as_str()),
            ("times", &used.times.to_string()),
            ("failed", &used.failed.to_string()),
            ("input", &units::tokens(used.usage.input)),
            ("cached", &units::tokens(used.usage.cached)),
            ("output", &units::tokens(used.usage.output)),
            ("cost", &units::usd_micros(used.usage.cost_micros)),
            ("took", &used.took.map_or(TEXT.no_time.clone(), units::span)),
        ];
        fill(row, &vars)
    });
    rows.collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::conversation::message::Usage;

    #[test]
    fn the_dearest_model_and_the_most_called_tool_come_first() {
        let used = |times, cost_micros| Used {
            times,
            usage: Usage {
                input: 32_800,
                cost_micros,
                ..Usage::default()
            },
            took: (times > 1).then_some(Duration::from_secs(200)),
            ..Used::default()
        };
        let stats = stats::Stats {
            models: [
                ("a".into(), used(9, 10_000)),
                (String::new(), used(1, 40_000)),
            ]
            .into(),
            tools: [("bash".into(), used(1, 0)), ("read".into(), used(2, 0))].into(),
        };
        let text = render(&stats);
        let (_, tables) = text.split_once("\n\n").unwrap();
        assert!(text.starts_with("About $0.05 in all"), "{text}");
        assert_eq!(
            tables,
            "\
| Model | Requests | Failed | Tokens in | Cached | Tokens out | Cost | Time |
|---|--:|--:|--:|--:|--:|--:|--:|
| subagents without a file | 1 | 0 | 32.8K | 0 | 0 | $0.04 | – |
| a | 9 | 0 | 32.8K | 0 | 0 | $0.01 | 3m 20s |

| Tool | Calls | Failed | Time |
|---|--:|--:|--:|
| read | 2 | 0 | 3m 20s |
| bash | 1 | 0 | – |"
        );
    }
}
