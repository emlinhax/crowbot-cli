//! Folder trust also gates local tools when a project has no crowbot config.
use std::sync::LazyLock;

use futures_util::future::BoxFuture;
use serde::Deserialize;

use super::{Command, Ctx, Outcome, Spec};
use crate::config::trust;
use crate::data;
use crate::io::term;
use crate::text::{controls, template::fill};

static SPEC: LazyLock<Spec> = super::spec!("trust");
static TEXT: LazyLock<Text> = data::load!("commands/trust.toml", "text");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    status: String,
    terminal: String,
    question: String,
    changed: String,
}

pub struct Trust;

impl Command for Trust {
    fn spec(&self) -> &Spec {
        &SPEC
    }

    fn run<'a>(
        &'a self,
        cx: &'a Ctx<'a>,
        args: &'a [String],
    ) -> BoxFuture<'a, anyhow::Result<Outcome>> {
        Box::pin(async move {
            let paths = &cx.app.paths;
            let project = controls::for_terminal(&paths.project.display().to_string()).into_owned();
            let before = trust::is_trusted(paths)?;
            match args {
                [] => (),
                [action] if action == "status" => (),
                [action] if action == "revoke" => trust::revoke(paths)?,
                [action] if action == "allow" => {
                    if !before {
                        anyhow::ensure!(
                            term::stdin_is_terminal() && term::stdout_is_terminal(),
                            "{}",
                            TEXT.terminal
                        );
                        let question = fill(&TEXT.question, &[("project", &project)]);
                        if term::confirm(&question, false)? == Some(true) {
                            trust::trust(paths)?;
                        }
                    }
                }
                _ => return Err(cx.usage(&SPEC)),
            }
            let after = trust::is_trusted(paths)?;
            let mut status = fill(
                &TEXT.status,
                &[("project", &project), ("trusted", &after.to_string())],
            );
            if before != after {
                status.push('\n');
                status.push_str(&TEXT.changed);
            }
            Ok(status.into())
        })
    }
}
