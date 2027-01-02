//! `crowbot trust`: whether the project's own config may loosen settings.

use std::sync::LazyLock;

use futures_util::future::BoxFuture;
use serde::Deserialize;

use super::{Command, Ctx, Outcome, Spec};
use crate::app::App;
use crate::config::trust;
use crate::data;
use crate::io::term;
use crate::text::template::fill;

static SPEC: LazyLock<Spec> = super::spec!("trust");
static TEXT: LazyLock<Text> = data::load!("commands/trust.toml", "text");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    trusted: String,
    untrusted: String,
    nothing: String,
    no_terminal: String,
    revoked: String,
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
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            match args[..] {
                [] | ["status"] => Ok(status(cx.app)?.into()),
                ["allow"] => allow(cx.app),
                ["revoke"] => {
                    trust::revoke(&cx.app.paths)?;
                    Ok(said(&TEXT.revoked, cx.app).into())
                }
                _ => Err(cx.usage(&SPEC)),
            }
        })
    }
}

fn said(text: &str, app: &App) -> String {
    let project = app.paths.project.display().to_string();
    fill(text, &[("project", &project)])
}

fn status(app: &App) -> anyhow::Result<String> {
    if trust::is_trusted(&app.paths)? {
        return Ok(said(&TEXT.trusted, app));
    }
    let Some(untrusted) = &app.settings.untrusted else {
        return Ok(said(&TEXT.nothing, app));
    };
    let keys: Vec<String> = (untrusted.keys.iter())
        .map(|key| format!("\n- `{key}`"))
        .collect();
    Ok(said(&TEXT.untrusted, app) + "\n" + &keys.concat())
}

/// Asks as a session's start does, and only where a person can answer: the model's own commands
/// must not be able to trust the folder they run in.
fn allow(app: &App) -> anyhow::Result<Outcome> {
    match &app.settings.untrusted {
        None => Ok(status(app)?.into()),
        Some(_) if !(term::stdin_is_terminal() && term::stdout_is_terminal()) => {
            anyhow::bail!(TEXT.no_terminal.clone())
        }
        Some(untrusted) => Ok(match trust::settle(&app.paths, untrusted, true)? {
            true => said(&TEXT.trusted, app).into(),
            false => Outcome::default(),
        }),
    }
}
