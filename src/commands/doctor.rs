//! `/doctor`: what crowbot needs on this machine and whether it is there.

use std::sync::LazyLock;

use futures_util::future::BoxFuture;
use serde::Deserialize;

use super::{Command, Ctx, Outcome, Spec, status};
use crate::app::App;
use crate::data;
use crate::io;
use crate::release::{self, update};
use crate::snapshot;
use crate::text::template::fill;
use crate::tools::shell;

static SPEC: LazyLock<Spec> = super::spec!("doctor");
static TEXT: LazyLock<Text> = data::load!("commands/doctor.toml", "text");
static PROGRAMS: LazyLock<Vec<Program>> = data::load!("commands/doctor.toml", "program");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    body: String,
    no_config: String,
    config: String,
    no_project: String,
    project: String,
    withheld: String,
    shell: String,
    no_shell: String,
    undo: String,
    no_undo: String,
    updates_on: String,
    updates_off: String,
    updates_source: String,
    update_failed: String,
    found: String,
    missing: String,
}

/// A program some tool runs when the user has it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Program {
    name: String,
    /// Where to get it.
    from: String,
    #[serde(rename = "use")]
    used: String,
}

pub struct Doctor;

impl Command for Doctor {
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
            let (os, arch) = release::platform();
            let undo = match snapshot::repository(&cx.app.paths).await {
                Ok((_, work)) => fill(&TEXT.undo, &[("work", &work.display().to_string())]),
                Err(why) => fill(&TEXT.no_undo, &[("why", &why)]),
            };
            let programs: Vec<String> = PROGRAMS.iter().map(program).collect();
            let vars = [
                ("version", release::shown()),
                ("os", os),
                ("arch", arch),
                ("account", &status::account(cx).await?),
                ("settings", &settings(cx.app)),
                ("shell", &shell(cx.app)),
                ("undo", &undo),
                ("updates", &updates(cx.app)),
                ("programs", &programs.join("\n")),
            ];
            Ok(fill(&TEXT.body, &vars).into())
        })
    }
}

/// Which files the settings came from. One that does not parse stops crowbot before this.
fn settings(app: &App) -> String {
    let user = app.paths.user_config();
    let project = app.paths.project_config();
    let own = match io::fs::exists(&user) {
        true => &TEXT.config,
        false => &TEXT.no_config,
    };
    let config = fill(own, &[("user", &user.display().to_string())]);
    if !io::fs::exists(&project) || io::fs::same_file(&project, &user) {
        return fill(&TEXT.no_project, &[("config", &config)]);
    }
    let project = project.display().to_string();
    let vars = [("config", config.as_str()), ("project", &project)];
    match &app.settings.untrusted {
        None => fill(&TEXT.project, &vars),
        Some(untrusted) => {
            let keys = untrusted.keys.join(", ");
            fill(&TEXT.withheld, &[vars[0], vars[1], ("keys", &keys)])
        }
    }
}

fn shell(app: &App) -> String {
    let shell = shell::resolve(app.settings.shell.as_deref());
    match &shell.program {
        Some(path) => {
            let path = path.display().to_string();
            fill(&TEXT.shell, &[("name", &shell.name), ("path", &path)])
        }
        None => fill(&TEXT.no_shell, &[("note", &shell.note)]),
    }
}

fn updates(app: &App) -> String {
    let updates = match (release::tag(), app.settings.auto_update) {
        (None, _) => &TEXT.updates_source,
        (_, true) => &TEXT.updates_on,
        (_, false) => &TEXT.updates_off,
    };
    match update::last_error(&app.paths) {
        Some(error) => fill(
            &TEXT.update_failed,
            &[("updates", updates), ("error", &error)],
        ),
        None => updates.clone(),
    }
}

fn program(program: &Program) -> String {
    let path = io::proc::which(&program.name).map(|path| path.display().to_string());
    let text = if path.is_some() {
        &TEXT.found
    } else {
        &TEXT.missing
    };
    let vars = [
        ("name", program.name.as_str()),
        ("use", &program.used),
        ("from", &program.from),
        ("path", path.as_deref().unwrap_or_default()),
    ];
    fill(text, &vars)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::Scope;
    use crate::config::trust::Untrusted;

    #[tokio::test]
    async fn it_names_what_is_there_and_what_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::for_tests(dir.path());
        app.settings.shell = Some("no-such-shell".into());
        let project = app.paths.project_config();
        io::fs::write_atomic(&project, b"mode = \"auto\"", io::fs::Access::Shared).unwrap();
        app.settings.untrusted = Some(Untrusted {
            file: project,
            keys: vec!["mode = \"auto\"".into()],
        });
        let cx = Ctx {
            app: &app,
            scope: Scope::Cli,
            session: None,
        };
        let said = Doctor.run(&cx, &[]).await.unwrap().text;
        for want in [
            "Account: Not logged in",
            "none of your own",
            "without mode = \"auto\"",
            "Shell: none, so commands cannot run",
            "takes back a prompt, not its files",
            "`kuna`, for the `decompile` tool: ",
        ] {
            assert!(said.contains(want), "{want} missing from:\n{said}");
        }
        assert!(!said.contains('{'), "{said}");
    }
}
