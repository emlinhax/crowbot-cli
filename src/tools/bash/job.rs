//! Background shell jobs, shared by the bash_job tool and the session's /jobs command.

use std::path::Path;
use std::sync::LazyLock;

use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde_json::json;

use crate::config::limits;
use crate::data;
use crate::io::proc::Ended;
use crate::io::{self, clock};
use crate::live::jobs::Jobs;
use crate::permission::catalog;
use crate::permission::gate::Ask;
use crate::text::controls;
use crate::text::shorten;
use crate::text::template::fill;
use crate::text::truncate::{self, Keep};
use crate::tools::{Check, Output, Refusal, Spec, Tool, ToolCx};

static SPEC: LazyLock<Spec> = crate::tools::spec!("bash_job");

static TEXT: LazyLock<Text> = data::load!("tools/bash_job.toml");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    need_id: String,
    no_job: String,
    empty: String,
    item: String,
    running: String,
    exited_ok: String,
    exit_code: String,
    signal: String,
    timed_out: String,
    cancelled: String,
    tail: String,
    output: String,
    no_output: String,
    stopped: String,
    still_running: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Args {
    action: Action,
    #[serde(default)]
    id: Option<u32>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Action {
    List,
    Output,
    Kill,
}

impl Action {
    fn name(self) -> &'static str {
        match self {
            Self::List => "list",
            Self::Output => "output",
            Self::Kill => "kill",
        }
    }
}

pub struct BashJob;

impl Tool for BashJob {
    type Args = Args;

    fn spec(&self) -> &Spec {
        &SPEC
    }

    fn check(&self, args: &Self::Args, _cx: &ToolCx<'_>) -> Result<Check, Refusal> {
        if args.action != Action::List && args.id.is_none() {
            return Err(Refusal::InvalidArgs(TEXT.need_id.clone()));
        }
        let what = match args.id {
            Some(id) => format!("bash_job {} {id}", args.action.name()),
            None => format!("bash_job {}", args.action.name()),
        };
        Ok(Check::new(vec![Ask::new(catalog::BASH.name, what.clone())]).with_preview(what))
    }

    fn run<'a>(
        &'a self,
        args: Self::Args,
        cx: &'a ToolCx<'a>,
    ) -> BoxFuture<'a, Result<Output, String>> {
        Box::pin(async move {
            let jobs = &cx.shared.jobs;
            match args.action {
                Action::List => Ok(list(jobs)),
                Action::Output => output(args.id.unwrap_or_default(), jobs),
                Action::Kill => kill(args.id.unwrap_or_default(), jobs).await,
            }
        })
    }
}

fn status(ended: Option<Ended>) -> String {
    match ended {
        None => TEXT.running.clone(),
        Some(Ended::Exited(Some(0))) => TEXT.exited_ok.clone(),
        Some(Ended::Exited(Some(code))) => fill(&TEXT.exit_code, &[("code", &code.to_string())]),
        Some(Ended::Exited(None)) => TEXT.signal.clone(),
        Some(Ended::TimedOut) => TEXT.timed_out.clone(),
        Some(Ended::Cancelled) => TEXT.cancelled.clone(),
    }
}

pub(crate) fn list(jobs: &Jobs) -> Output {
    let jobs = jobs.all();
    if jobs.is_empty() {
        return Output::ok(TEXT.empty.clone()).with_details(json!({"jobs": 0}));
    }
    let lines: Vec<String> = jobs
        .iter()
        .map(|job| {
            fill(
                &TEXT.item,
                &[
                    ("id", &job.id.to_string()),
                    ("status", &status(job.ended())),
                    ("command", &controls::for_terminal(&job.command)),
                ],
            )
        })
        .collect();
    Output::ok(lines.join("\n")).with_details(json!({"jobs": jobs.len()}))
}

fn log_tail(path: &Path) -> Result<String, String> {
    let limits = &limits::get().tools;
    let (raw, omitted) = io::fs::read_tail(path, limits.bash_memory_bytes.value).map_err(|e| {
        fill(
            &crate::tools::text().item_failed,
            &[
                ("item", &controls::for_terminal(&path.display().to_string())),
                ("error", &controls::for_terminal(&e.to_string())),
            ],
        )
    })?;
    let mut text = controls::as_printed(&String::from_utf8_lossy(&raw));
    text.retain(|c| c == '\n' || !c.is_control());
    // `cut` shows the start of an oversized line; a job log needs the latest bytes instead.
    let max = limits.max_bytes.value;
    let last = text.lines().next_back().unwrap_or_default();
    if last.len() >= max {
        let keep = max.saturating_sub(shorten::MARK.len());
        let start = last.ceil_char_boundary(last.len() - keep);
        return Ok(format!("{}{}", shorten::MARK, &last[start..]));
    }
    let cut = truncate::cut(&text, Keep::Tail, limits.max_lines.value, max);
    if omitted || cut.truncated() {
        let mut total = cut.total_lines.to_string();
        if omitted {
            total.push('+');
        }
        let note = fill(
            &TEXT.tail,
            &[("kept", &cut.kept_lines.to_string()), ("total", &total)],
        );
        Ok(format!("{note}\n{}", cut.text))
    } else if cut.text.is_empty() {
        Ok(TEXT.no_output.clone())
    } else {
        Ok(cut.text)
    }
}

pub(crate) fn output(id: u32, jobs: &Jobs) -> Result<Output, String> {
    let Some(job) = jobs.get(id) else {
        return Err(fill(&TEXT.no_job, &[("id", &id.to_string())]));
    };
    let ended = job.ended();
    let body = log_tail(&job.log)?;
    let content = fill(
        &TEXT.output,
        &[
            ("id", &id.to_string()),
            ("status", &status(ended)),
            ("command", &controls::for_terminal(&job.command)),
            ("body", &body),
        ],
    );
    Ok(Output::ok(content).with_details(json!({"id": id, "running": ended.is_none()})))
}

pub(crate) async fn kill(id: u32, jobs: &Jobs) -> Result<Output, String> {
    let Some(job) = jobs.get(id) else {
        return Err(fill(&TEXT.no_job, &[("id", &id.to_string())]));
    };
    if job.ended().is_none() {
        let mut changed = job.subscribe();
        job.cancel();
        let wait = limits::get().tools.bash_stop_ms.ms();
        if changed.borrow().is_none() {
            let _ = clock::timeout(wait, changed.changed()).await;
        }
    }
    let ended = job.ended();
    let content = match ended {
        Some(_) => fill(
            &TEXT.stopped,
            &[("id", &id.to_string()), ("status", &status(ended))],
        ),
        None => fill(&TEXT.still_running, &[("id", &id.to_string())]),
    };
    Ok(Output::ok(content).with_details(json!({"id": id, "running": ended.is_none()})))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::testing::Project;

    #[test]
    fn model_actions_still_ask_for_shell_permission() {
        let project = Project::new();
        for action in ["list", "output", "kill"] {
            let args = json!({"action": action, "id": 1});
            let check = project.check(&BashJob, &args).unwrap();
            let what = format!("bash_job {action} 1");
            assert_eq!(check.asks, [Ask::new(catalog::BASH.name, what)]);
        }
        assert!(project.check(&BashJob, &json!({"action": "kill"})).is_err());
    }

    #[test]
    fn log_tail_marks_omissions_and_keeps_the_end_without_terminal_controls() {
        let project = Project::new();
        let path = project.app.paths.project.join("job.log");
        let limits = &limits::get().tools;
        let prefix = "x".repeat(limits.bash_memory_bytes.value);
        let log = format!("{prefix}\rdone\x07\x1b[2J\u{9b}\0");
        project.write("job.log", &log);
        let tail = log_tail(&path).unwrap();
        assert_eq!(tail, "[Showing the last 1 of 1+ lines.]\ndone");
        project.write("job.log", &format!("{prefix}end"));
        let tail = log_tail(&path).unwrap();
        assert!(tail.starts_with(shorten::MARK));
        assert!(tail.ends_with("end"));
        assert!(tail.len() <= limits.max_bytes.value);
    }
}
