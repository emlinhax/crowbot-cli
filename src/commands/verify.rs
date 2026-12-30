//! Local preview only. Running a check is a separate, opt-in step in the agent loop.

use std::sync::LazyLock;

use futures_util::future::BoxFuture;
use serde::Deserialize;

use super::{Command, Ctx, Outcome, Spec};
use crate::agent::verify::{self, Mode};
use crate::data;
use crate::text::{controls::for_terminal, template::fill};

static SPEC: LazyLock<Spec> = super::spec!("verify");
static TEXT: LazyLock<Text> = data::load!("commands/verify.toml", "text");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    off: String,
    explicit: String,
    auto: String,
    blocked: String,
    unmatched: String,
    none: String,
    suggestions: String,
    profile: String,
    hint: String,
}

pub struct Verify;

impl Command for Verify {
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
            let paths = &cx.app.paths;
            let checks = verify::suggestions(paths)?;
            let status = match verify::mode(&cx.app.settings, paths) {
                Mode::Off => TEXT.off.clone(),
                Mode::Blocked => TEXT.blocked.clone(),
                Mode::Explicit(command) => {
                    fill(&TEXT.explicit, &[("command", &for_terminal(command))])
                }
                Mode::Auto => match checks.first() {
                    Some(check) => fill(&TEXT.auto, &[("command", check.command)]),
                    None => TEXT.unmatched.clone(),
                },
            };
            let mut lines = vec![status, String::new()];
            if cx.app.settings.isolation.is_some() {
                lines.push(crate::io::proc::isolation::DATA.note.clone());
            }
            if checks.is_empty() {
                lines.push(TEXT.none.clone());
            } else {
                lines.push(TEXT.suggestions.clone());
                lines.extend(checks.iter().map(|check| {
                    fill(
                        &TEXT.profile,
                        &[("name", check.name), ("command", check.command)],
                    )
                }));
            }
            lines.push(String::new());
            lines.push(TEXT.hint.clone());
            Ok(lines.join("\n").into())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;
    use crate::commands::Scope;
    use crate::io::fs;

    #[tokio::test]
    async fn preview_does_not_run_or_change_settings() {
        let root = tempfile::tempdir().unwrap();
        let mut app = App::for_tests(root.path());
        fs::write_atomic(&root.path().join("go.mod"), b"", fs::Access::Shared).unwrap();
        app.settings.verify = Some("echo check > ran".into());
        for scope in [Scope::Cli, Scope::Session] {
            let cx = Ctx {
                app: &app,
                scope,
                session: None,
            };
            let preview = Verify.run(&cx, &[]).await.unwrap();
            assert!(preview.text.contains("echo check > ran"));
            assert!(preview.text.contains("go test ./..."));
            assert!(preview.effects.is_empty());
            assert!(Verify.run(&cx, &["run".into()]).await.is_err());
        }
        assert!(!fs::exists(&root.path().join("ran")));
        assert!(!fs::exists(&app.paths.project_config()));
        assert!(!fs::exists(&app.paths.trusted()));
    }
}
