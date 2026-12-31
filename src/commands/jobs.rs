//! `/jobs`: what works beside the conversation, and a way to stop it.

use std::sync::LazyLock;

use futures_util::future::BoxFuture;
use serde::Deserialize;

use super::{Command, Ctx, Outcome, Spec};
use crate::data;
use crate::live::jobs::{Job, Kind};
use crate::text::template::fill;

static SPEC: LazyLock<Spec> = super::spec!("jobs");
static TEXT: LazyLock<Text> = data::load!("commands/jobs.toml", "text");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    none: String,
    subagent: String,
    command: String,
    stopped: String,
    unknown: String,
}

pub struct Jobs;

impl Command for Jobs {
    fn spec(&self) -> &Spec {
        &SPEC
    }

    fn run<'a>(
        &'a self,
        cx: &'a Ctx<'a>,
        args: &'a [String],
    ) -> BoxFuture<'a, anyhow::Result<Outcome>> {
        Box::pin(async move {
            let session = cx.session.as_ref().ok_or_else(|| cx.usage(&SPEC))?;
            match args {
                [] => {
                    let lines: Vec<String> =
                        session.jobs.all().iter().map(|job| line(job)).collect();
                    Ok(match lines.is_empty() {
                        true => TEXT.none.as_str().into(),
                        false => lines.join("\n").into(),
                    })
                }
                [stop, id] if stop == "stop" => {
                    let job = id.parse().ok().and_then(|id| session.jobs.get(id));
                    let Some(job) = job else {
                        anyhow::bail!(fill(&TEXT.unknown, &[("id", id)]));
                    };
                    job.stop();
                    Ok(fill(&TEXT.stopped, &[("id", id), ("label", &job.label)]).into())
                }
                _ => Err(cx.usage(&SPEC)),
            }
        })
    }
}

fn line(job: &Job) -> String {
    let (id, state) = (job.id.to_string(), job.standing());
    let (text, agent) = match &job.kind {
        Kind::Subagent { agent, .. } => (&TEXT.subagent, agent.as_str()),
        Kind::Command(_) => (&TEXT.command, ""),
    };
    let vars = [
        ("id", id.as_str()),
        ("agent", agent),
        ("state", &state),
        ("label", &job.label),
    ];
    fill(text, &vars)
}
