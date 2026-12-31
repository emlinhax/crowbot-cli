//! Manage background shell jobs without sending a prompt to the model.

use std::num::NonZeroU32;
use std::sync::LazyLock;

use futures_util::future::BoxFuture;

use super::{Command, Ctx, Outcome, Spec};
use crate::tools::shell_job;

static SPEC: LazyLock<Spec> = super::spec!("jobs");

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
            let jobs = &session.jobs;
            let output = match args {
                [] => shell_job::list(jobs),
                [arg] if arg == "list" => shell_job::list(jobs),
                [action, id] => {
                    let id = id.parse::<NonZeroU32>().map_err(|_| cx.usage(&SPEC))?;
                    match action.as_str() {
                        "output" => shell_job::output(id.get(), jobs),
                        "kill" => shell_job::kill(id.get(), jobs).await,
                        _ => return Err(cx.usage(&SPEC)),
                    }
                    .map_err(anyhow::Error::msg)?
                }
                _ => return Err(cx.usage(&SPEC)),
            };
            Ok(output.content.into())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;
    use crate::commands::{Scope, Session, lookup};

    #[tokio::test]
    async fn jobs_are_local_to_the_session_and_require_a_valid_action_and_id() {
        assert!(lookup("jobs", Scope::Cli).is_err());
        let jobs = lookup("jobs", Scope::Session).ok().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let cx = Ctx {
            app: &App::for_tests(dir.path()),
            scope: Scope::Session,
            session: Some(Session {
                jobs: Default::default(),
                agents: Default::default(),
                budget: Default::default(),
                model: String::new(),
                preset: None,
                effort: None,
                mode: String::new(),
                context_pct: None,
                cost_micros: 0,
                file: String::new(),
                snapshots_off: None,
                mcp: Vec::new(),
            }),
        };
        let words = |s: &str| s.split_whitespace().map(str::to_owned).collect::<Vec<_>>();
        for args in ["", "list"] {
            let out = jobs.run(&cx, &words(args)).await.unwrap();
            assert_eq!(out.text, "No background jobs.");
            assert!(out.effects.is_empty());
        }
        for args in ["output 1", "kill 1"] {
            let err = jobs.run(&cx, &words(args)).await.unwrap_err();
            assert_eq!(err.to_string(), "No background job 1.");
        }
        for args in ["list 1", "output", "kill 0", "kill x", "kill 1 2", "run 1"] {
            let err = jobs.run(&cx, &words(args)).await.unwrap_err();
            assert_eq!(err.to_string(), cx.usage(&SPEC).to_string());
        }
    }
}
