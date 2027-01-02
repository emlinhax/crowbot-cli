//! The `bash_job` tool: lists, reads and stops the commands bash runs in the background.

use std::sync::{Arc, LazyLock};

use futures_util::future::BoxFuture;
use serde::Deserialize;

use super::{Check, Output, Refusal, Spec, Tool, ToolCx, bash};
use crate::data;
use crate::live::jobs::{Command, Job, Jobs};
use crate::live::lock::lock;
use crate::text::template::fill;

static SPEC: LazyLock<Spec> = super::spec!("bash_job");

static TEXT: LazyLock<Text> = data::load!("tools/bash_job.toml");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    line: String,
    state: String,
    quiet: String,
    none: String,
    no_job: String,
    unknown: String,
}

#[derive(Deserialize)]
pub struct Args {
    action: Action,
    #[serde(default)]
    job: Option<u64>,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    List,
    Output,
    Kill,
}

pub struct BashJob;

impl Tool for BashJob {
    type Args = Args;

    fn spec(&self) -> &Spec {
        &SPEC
    }

    /// Asks nothing: it only reaches commands that were let through when they started.
    fn check(&self, args: &Args, _cx: &ToolCx<'_>) -> Result<Check, Refusal> {
        if args.job.is_none() && !matches!(args.action, Action::List) {
            let action = format!("{:?}", args.action).to_lowercase();
            let why = fill(&TEXT.no_job, &[("action", &action)]);
            return Err(Refusal::InvalidArgs(why));
        }
        Ok(Check::new(Vec::new()))
    }

    fn run<'a>(&'a self, args: Args, cx: &'a ToolCx<'a>) -> BoxFuture<'a, Result<Output, String>> {
        Box::pin(async move {
            let jobs = &cx.shared.jobs;
            let Some(id) = args.job.filter(|_| !matches!(args.action, Action::List)) else {
                return Ok(Output::ok(listed(jobs)));
            };
            let job = jobs.get(id);
            let Some((job, command)) = job.as_deref().and_then(|j| Some((j, j.command()?))) else {
                let vars = [("id", id.to_string()), ("jobs", listed(jobs))];
                return Err(fill(
                    &TEXT.unknown,
                    &vars.each_ref().map(|(k, v)| (*k, v.as_str())),
                ));
            };
            if matches!(args.action, Action::Kill) {
                job.stop();
                command.over().await;
            }
            Ok(Output::ok(read(job, command)))
        })
    }
}

/// What `command` printed since the model last looked, and how it stands.
fn read(job: &Job, command: &Command) -> String {
    // Taken first: once a command is said to have ended, its output is all in.
    let state = [("id", job.id.to_string()), ("state", job.standing())];
    let state = fill(
        &TEXT.state,
        &state.each_ref().map(|(k, v)| (*k, v.as_str())),
    );
    let new = bash::noted(&lock(&command.printed).read());
    let new = if new.is_empty() { &TEXT.quiet } else { &new };
    format!("{new}\n{state}")
}

fn listed(jobs: &Jobs) -> String {
    let line = |job: Arc<Job>| {
        job.command()?;
        let (id, state) = (job.id.to_string(), job.standing());
        let vars = [
            ("id", id.as_str()),
            ("state", &state),
            ("command", &job.label),
        ];
        Some(fill(&TEXT.line, &vars))
    };
    let lines: Vec<String> = jobs.all().into_iter().filter_map(line).collect();
    match lines.is_empty() {
        true => TEXT.none.clone(),
        false => lines.join("\n"),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::config::limits;
    use crate::live::jobs::NotStarted;
    use crate::tools::testing::Project;

    fn bash() -> bash::Bash {
        bash::Bash::new(bash::shell::resolve(None))
    }

    async fn start(project: &Project, command: &str) -> Arc<Job> {
        let args = json!({"command": command, "background": true});
        let out = project.run(&bash(), args).await;
        assert!(!out.is_error, "{}", out.content);
        let id = out.details.unwrap()["job"].as_u64().unwrap();
        project.shared.jobs.get(id).unwrap()
    }

    async fn job(project: &Project, action: &str, id: u64) -> Output {
        let args = json!({"action": action, "job": id});
        project.run(&BashJob, args).await
    }

    #[tokio::test]
    async fn a_background_command_is_read_in_parts_until_it_is_killed() {
        let project = Project::new();
        start(&project, "echo up; sleep 300 & sleep 300").await;
        let up = async {
            loop {
                let out = job(&project, "output", 1).await.content;
                if out.starts_with("up\n") {
                    break out;
                }
                crate::io::clock::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        let limit = std::time::Duration::from_secs(20);
        let out = crate::io::clock::timeout(limit, up).await.unwrap();
        assert!(out.contains("[job 1: running for "), "{out}");
        let out = job(&project, "output", 1).await.content;
        assert!(out.starts_with("(nothing new)\n"), "{out}");
        let out = job(&project, "kill", 1).await.content;
        assert!(out.contains("[job 1: stopped after "), "{out}");
        assert!(project.shared.jobs.stop_commands().is_empty());
    }

    #[tokio::test]
    async fn one_that_ends_by_itself_says_how_and_is_listed_until_then_and_after() {
        let project = Project::new();
        let started = start(&project, "echo bye; exit 3").await;
        started.command().unwrap().over().await;
        let out = job(&project, "output", 1).await.content;
        assert!(out.starts_with("bye\n[job 1: ended after "), "{out}");
        assert!(out.ends_with(" with exit code 3]"), "{out}");
        let list = project.run(&BashJob, json!({"action": "list"})).await;
        assert!(
            list.content.ends_with(": echo bye; exit 3"),
            "{}",
            list.content
        );

        let out = job(&project, "kill", 9).await;
        assert!(out.is_error && out.content.contains("no background command 9"));
        let none = project.check(&BashJob, &json!({"action": "kill"}));
        assert!(matches!(none, Err(Refusal::InvalidArgs(_))));
    }

    #[tokio::test]
    async fn past_the_limit_the_oldest_that_ended_makes_room_or_none_starts() {
        let project = Project::new();
        let jobs = &project.shared.jobs;
        let ended = start(&project, "true").await;
        ended.command().unwrap().over().await;
        for _ in 1..limits::get().jobs.max.value {
            start(&project, "sleep 300").await;
        }
        start(&project, "sleep 300").await;
        assert!(jobs.get(ended.id).is_none());
        let args = json!({"command": "sleep 300", "background": true});
        let out = project.run(&bash(), args).await;
        assert!(out.is_error, "{}", out.content);
        let printed = crate::live::printed::Printed::new(project.app.paths.tmp_dir());
        let never = || unreachable!("no room, so nothing is started");
        assert!(matches!(
            jobs.command("x", printed, never),
            Err(NotStarted::Full)
        ));
        jobs.end().await;
        assert!(jobs.all().is_empty());
    }

    #[test]
    fn a_background_command_asks_as_the_same_command_does_and_says_so() {
        let project = Project::new();
        let check = |background: bool| {
            let args = json!({"command": "npm run dev", "background": background});
            project.check(&bash(), &args).unwrap()
        };
        let (plain, background) = (check(false), check(true));
        assert_eq!(plain.asks, background.asks);
        let preview = background.preview.unwrap();
        assert!(
            preview.starts_with("$ npm run dev\n(in the background"),
            "{preview}"
        );
        assert_eq!(plain.preview.unwrap(), "$ npm run dev");
    }
}
