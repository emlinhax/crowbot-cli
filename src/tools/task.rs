//! Hands one job to a subagent of one of the session's kinds and gives back its reply. The kinds
//! and what each is for fill the description and the schema's choices, so a new kind needs no edit
//! here.

use std::sync::{Arc, LazyLock};

use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde_json::json;

use super::{Check, Output, Refusal, Spec, Tool, ToolCx};
use crate::agent::child::{self, Done, Job, Unavailable};
use crate::agent::kinds::{Kind, Kinds};
use crate::data;
use crate::live::event::Outcome;
use crate::permission::catalog;
use crate::permission::gate::Ask;
use crate::text::template::fill;

/// The tool's name, which a subagent at the depth limit is never given.
pub const NAME: &str = "task";

static TEXT: LazyLock<Text> = data::load!("tools/task.toml");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    agent: String,
    unknown_agent: String,
    no_answer: String,
    turn_limit: String,
    failed: String,
    stopped: String,
    budget: String,
    rejected: String,
    no_run: String,
    id: String,
    unknown_id: String,
    busy: String,
}

#[derive(Deserialize)]
pub struct Args {
    description: String,
    prompt: String,
    subagent_type: String,
    #[serde(default)]
    task_id: Option<String>,
}

pub struct Task {
    kinds: Arc<Kinds>,
    spec: Spec,
}

impl Task {
    pub fn new(kinds: Arc<Kinds>) -> Self {
        let agents: Vec<String> = kinds
            .all()
            .iter()
            .map(|k| fill(&TEXT.agent, &[("id", &k.id), ("summary", &k.summary)]))
            .collect();
        let description = fill(
            data::raw!("tools/task.md"),
            &[("agents", &agents.join("\n"))],
        );
        let mut spec = Spec::load(NAME, &description, data::raw!("tools/task.schema.json"));
        let ids: Vec<&str> = kinds.all().iter().map(|k| k.id.as_str()).collect();
        spec.parameters["properties"]["subagent_type"]["enum"] = json!(ids);
        Self { kinds, spec }
    }

    fn kind(&self, id: &str) -> Result<&Kind, Refusal> {
        self.kinds.get(id).ok_or_else(|| {
            let ids = self.kinds.all().iter().map(|k| format!("`{}`", k.id));
            let ids = ids.collect::<Vec<_>>().join(", ");
            Refusal::Refused(fill(&TEXT.unknown_agent, &[("id", id), ("kinds", &ids)]))
        })
    }
}

impl Tool for Task {
    type Args = Args;

    fn spec(&self) -> &Spec {
        &self.spec
    }

    /// The subagent stops with its parent, so its last turn and its cost are kept.
    fn stops_on_cancel(&self) -> bool {
        true
    }

    fn check(&self, args: &Args, _cx: &ToolCx<'_>) -> Result<Check, Refusal> {
        let kind = self.kind(&args.subagent_type)?;
        Ok(Check::new(vec![Ask::new(
            catalog::TASK.name,
            kind.id.clone(),
        )]))
    }

    fn run<'a>(&'a self, args: Args, cx: &'a ToolCx<'a>) -> BoxFuture<'a, Result<Output, String>> {
        Box::pin(async move {
            let run = cx.run.ok_or_else(|| TEXT.no_run.clone())?;
            let kind = self.kind(&args.subagent_type).map_err(|e| e.to_string())?;
            let job = Job {
                call_id: cx.call_id,
                kind,
                label: &args.description,
                prompt: args.prompt,
                id: args.task_id.as_deref(),
            };
            let done = child::run_child(run, job).await.map_err(|why| {
                let text = match why {
                    Unavailable::Unknown => &TEXT.unknown_id,
                    Unavailable::Busy => &TEXT.busy,
                };
                fill(text, &[("id", args.task_id.as_deref().unwrap_or_default())])
            })?;
            let mut out = match done.ended.outcome {
                Outcome::Aborted if !cx.cancel.is_cancelled() => stopped(&done),
                _ => said(&done),
            };
            if let Some(id) = &done.id {
                out.content = fill(&TEXT.id, &[("answer", &out.content), ("id", id)]);
            }
            Ok(out.with_usage(done.usage).with_details(json!({
                "agent": kind.id,
                "description": args.description,
                "session": done.session.display().to_string(),
                "messages": [done.messages.start, done.messages.end],
                "outcome": done.ended.outcome,
                "turns": done.ended.turns,
                "calls": done.calls,
            })))
        })
    }
}

/// The user stopped the subagent and not the run, which goes on with what there is.
fn stopped(done: &Done) -> Output {
    let answer = done.answer.clone().unwrap_or_default();
    Output::error(fill(&TEXT.stopped, &[("answer", &answer)]))
}

/// What the model is told of the subagent's run: its reply, or why there is none.
fn said(done: &Done) -> Output {
    let answer = done.answer.clone();
    match done.ended.outcome {
        Outcome::Done => Output::ok(answer.unwrap_or_else(|| TEXT.no_answer.clone())),
        Outcome::TurnLimit => {
            let turns = done.ended.turns.to_string();
            let answer = answer.unwrap_or_default();
            Output::error(fill(
                &TEXT.turn_limit,
                &[("turns", &turns), ("answer", &answer)],
            ))
        }
        Outcome::Failed => {
            let error = done.error.clone().unwrap_or_default();
            Output::error(fill(&TEXT.failed, &[("error", &error)]))
        }
        // A plain No to the subagent is a No to the run that started it.
        Outcome::Rejected => Output::error(TEXT.rejected.clone()).stopping(),
        // The run that started it stops at the same cap, before its next request.
        Outcome::Budget => Output::error(TEXT.budget.clone()),
        Outcome::Aborted => Output::cancelled(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    #[test]
    fn the_kinds_fill_the_description_and_the_choices() {
        let spec = Task::new(Arc::new(Kinds::builtin())).spec;
        assert!(
            spec.description.contains("- `explore`: "),
            "{}",
            spec.description
        );
        let choices = &spec.parameters["properties"]["subagent_type"]["enum"];
        assert_eq!(choices, &Value::from(vec!["explore", "general"]));
    }
}
