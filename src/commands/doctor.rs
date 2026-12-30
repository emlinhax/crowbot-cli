use std::sync::LazyLock;

use futures_util::future::BoxFuture;
use serde::Deserialize;

use super::{Command, Ctx, Outcome, Spec, login};
use crate::config::trust;
use crate::data;
use crate::io::{self, proc};
use crate::mcp::{Standing, State};
use crate::release::{self, update};
use crate::text::template::fill;

static SPEC: LazyLock<Spec> = super::spec!("doctor");
static TEXT: LazyLock<Text> = data::load!("commands/doctor.toml", "text");
static PROBE: LazyLock<Vec<String>> = data::load!("commands/doctor.toml", "probe");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    body: String,
    user_present: String,
    user_absent: String,
    project_same: String,
    project_trusted: String,
    project_untrusted: String,
    project_absent: String,
    project_trust_error: String,
    auth_error: String,
    rules: String,
    shell_found: String,
    shell_missing: String,
    git_repo: String,
    git_no_repo: String,
    git_missing: String,
    tool_found: String,
    tool_missing: String,
    tools_join: String,
    mcp_none: String,
    mcp_cli: String,
    mcp_enabled: String,
    mcp_off: String,
    mcp_session: String,
    mcp_running: String,
    mcp_failed: String,
    mcp_stopped_state: String,
    mcp_join: String,
    updates_on: String,
    updates_off: String,
    updates_checked: String,
    updates_error: String,
    updates_never: String,
}

fn text() -> &'static Text {
    &TEXT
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
            Ok(render(&facts(cx)).into())
        })
    }
}

struct Facts {
    version: &'static str,
    os: &'static str,
    arch: &'static str,
    home: String,
    project: String,
    user: String,
    user_state: String,
    project_config: String,
    project_state: String,
    auth: String,
    mode: String,
    rules: String,
    shell: String,
    git: String,
    tools: String,
    mcp: String,
    updates: String,
}

fn facts(cx: &Ctx<'_>) -> Facts {
    let t = text();
    let paths = &cx.app.paths;
    let home = paths.home.display().to_string();
    let project = paths.project.display().to_string();
    let user = paths.user_config();
    let user_path = user.display().to_string();
    let user_state = if io::fs::exists(&user) {
        t.user_present.clone()
    } else {
        t.user_absent.clone()
    };
    let project_config = paths.project_config();
    let project_path = project_config.display().to_string();
    let project_state = if !io::fs::exists(&project_config) {
        t.project_absent.clone()
    } else if io::fs::same_file(&project_config, &user) {
        t.project_same.clone()
    } else {
        match trust::is_trusted(paths) {
            Ok(true) => t.project_trusted.clone(),
            Ok(false) => t.project_untrusted.clone(),
            Err(e) => fill(&t.project_trust_error, &[("error", &format!("{e:#}"))]),
        }
    };
    let auth = match login::status(cx) {
        Ok(text) => text,
        Err(e) => fill(&t.auth_error, &[("error", &format!("{e:#}"))]),
    };
    let mode = cx
        .session
        .as_ref()
        .map_or_else(|| cx.app.settings.mode.clone(), |s| s.mode.clone());
    let rules = fill(
        &t.rules,
        &[("n", &cx.app.settings.permission.len().to_string())],
    );
    let shell = {
        let resolved = crate::tools::shell::configured(&cx.app.settings);
        match &resolved.program {
            Some(program) => fill(
                &t.shell_found,
                &[
                    ("name", &resolved.name),
                    ("path", &program.display().to_string()),
                ],
            ),
            None => fill(&t.shell_missing, &[("note", &resolved.note)]),
        }
    };
    let git = match proc::which("git") {
        Some(path) => {
            let path = path.display().to_string();
            if io::fs::exists(&paths.project.join(".git")) {
                fill(&t.git_repo, &[("path", &path)])
            } else {
                fill(&t.git_no_repo, &[("path", &path)])
            }
        }
        None => t.git_missing.clone(),
    };
    let tools: Vec<String> = PROBE
        .iter()
        .map(|name| match proc::which(name) {
            Some(_) => fill(&t.tool_found, &[("name", name)]),
            None => fill(&t.tool_missing, &[("name", name)]),
        })
        .collect();
    let tools = tools.join(&t.tools_join);
    let mcp = match &cx.session {
        Some(session) => session_servers(&session.mcp),
        None => cli_servers(cx),
    };
    let updates = update_state(cx);
    Facts {
        version: release::version(),
        os: release::platform().0,
        arch: release::platform().1,
        home,
        project,
        user: user_path,
        user_state,
        project_config: project_path,
        project_state,
        auth,
        mode,
        rules,
        shell,
        git,
        tools,
        mcp,
        updates,
    }
}

fn session_servers(servers: &[Standing]) -> String {
    let t = text();
    if servers.is_empty() {
        return t.mcp_none.clone();
    }
    let lines: Vec<String> = servers
        .iter()
        .map(|server| {
            let state = match &server.state {
                State::Running { tools } => fill(&t.mcp_running, &[("n", &tools.to_string())]),
                State::Failed(why) => fill(&t.mcp_failed, &[("why", why)]),
                State::Stopped => t.mcp_stopped_state.clone(),
                State::Off => t.mcp_off.clone(),
            };
            fill(&t.mcp_session, &[("name", &server.name), ("state", &state)])
        })
        .collect();
    lines.join(&t.mcp_join)
}

fn cli_servers(cx: &Ctx<'_>) -> String {
    let t = text();
    if cx.app.settings.mcp.is_empty() {
        return t.mcp_none.clone();
    }
    let lines: Vec<String> = cx
        .app
        .settings
        .mcp
        .iter()
        .map(|(name, server)| {
            let state = if server.enabled {
                &t.mcp_enabled
            } else {
                &t.mcp_off
            };
            fill(&t.mcp_cli, &[("name", name), ("state", state)])
        })
        .collect();
    lines.join(&t.mcp_join)
}

fn update_state(cx: &Ctx<'_>) -> String {
    let t = text();
    let base = if cx.app.settings.auto_update {
        t.updates_on.clone()
    } else {
        t.updates_off.clone()
    };
    match update::health(&cx.app.paths) {
        update::Health {
            last_error: Some(error),
            ..
        } => fill(&t.updates_error, &[("base", &base), ("error", &error)]),
        update::Health {
            checked_at: Some(at),
            ..
        } => fill(
            &t.updates_checked,
            &[("base", &base), ("at", &at.to_string())],
        ),
        _ => fill(&t.updates_never, &[("base", &base)]),
    }
}

fn render(facts: &Facts) -> String {
    let t = text();
    fill(
        &t.body,
        &[
            ("version", facts.version),
            ("os", facts.os),
            ("arch", facts.arch),
            ("home", &facts.home),
            ("project", &facts.project),
            ("user", &facts.user),
            ("user_state", &facts.user_state),
            ("project_config", &facts.project_config),
            ("project_state", &facts.project_state),
            ("auth", &facts.auth),
            ("mode", &facts.mode),
            ("rules", &facts.rules),
            ("shell", &facts.shell),
            ("git", &facts.git),
            ("tools", &facts.tools),
            ("mcp", &facts.mcp),
            ("updates", &facts.updates),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::Scope;
    use crate::tools::testing::Project;

    #[tokio::test]
    async fn the_command_runs_and_reports_the_environment() {
        let project = Project::new();
        let cx = Ctx {
            app: &project.app,
            scope: Scope::Cli,
            session: None,
        };
        let out = Doctor.run(&cx, &[]).await.unwrap();
        assert!(out.text.contains("crowbot doctor — "), "{}", out.text);
        assert!(out.text.contains("Tools: "), "{}", out.text);
        assert!(
            out.text.contains("MCP: no servers in config.toml"),
            "{}",
            out.text
        );
    }

    #[test]
    fn the_report_names_every_diagnostic() {
        let facts = Facts {
            version: "0.2.0",
            os: "windows",
            arch: "x86_64",
            home: "/home/u/.crowbot".into(),
            project: "/work/app".into(),
            user: "/home/u/.crowbot/config.toml".into(),
            user_state: "present".into(),
            project_config: "/work/app/.crowbot/config.toml".into(),
            project_state: "not found".into(),
            auth: "Logged in with device key …9999.".into(),
            mode: "manual".into(),
            rules: "12 permission rules".into(),
            shell: "bash (/usr/bin/bash)".into(),
            git: "/usr/bin/git (repository)".into(),
            tools: "zword, rg, git".into(),
            mcp: "`fake` (3 tools); `gone` (not running: gone-mcp was not found)".into(),
            updates: "auto-update on; not checked yet".into(),
        };
        let text = render(&facts);
        for want in [
            "crowbot doctor — 0.2.0 (windows x86_64)",
            "Paths: home `/home/u/.crowbot`, project `/work/app`",
            "Config: user `/home/u/.crowbot/config.toml` (present); project `/work/app/.crowbot/config.toml` (not found)",
            "Auth: Logged in with device key …9999.",
            "Mode: manual",
            "Rules: 12 permission rules",
            "Shell: bash (/usr/bin/bash)",
            "Git: /usr/bin/git (repository)",
            "Tools: zword, rg, git",
            "MCP: `fake` (3 tools); `gone` (not running: gone-mcp was not found)",
            "Updates: auto-update on; not checked yet",
        ] {
            assert!(text.contains(want), "{want} missing from:\n{text}");
        }
    }
}
