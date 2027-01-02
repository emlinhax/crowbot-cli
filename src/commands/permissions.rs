//! `/permissions`: what the rules and the mode would make of a call, without making it.

use std::path::Path;
use std::sync::LazyLock;

use futures_util::future::BoxFuture;
use serde::Deserialize;

use super::{Command, Ctx, Outcome, Spec};
use crate::data;
use crate::mode::{self, Mode};
use crate::permission::catalog;
use crate::permission::gate::{By, Decision};
use crate::permission::rule::{self, Action, Rule};
use crate::text::template::fill;
use crate::tools;

static SPEC: LazyLock<Spec> = super::spec!("permissions");
static TEXT: LazyLock<Text> = data::load!("commands/permissions.toml", "text");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    unknown: String,
    allow: String,
    ask: String,
    denied: String,
    locked: String,
    rule: String,
    no_rule: String,
    lock: String,
    allows: String,
    asks: String,
    denies: String,
}

pub struct Permissions;

impl Command for Permissions {
    fn spec(&self) -> &Spec {
        &SPEC
    }

    fn run<'a>(
        &'a self,
        cx: &'a Ctx<'a>,
        args: &'a [String],
    ) -> BoxFuture<'a, anyhow::Result<Outcome>> {
        Box::pin(async move {
            let [permission, target @ ..] = args else {
                return Err(cx.usage(&SPEC));
            };
            if target.is_empty() {
                return Err(cx.usage(&SPEC));
            }
            let (paths, settings) = (&cx.app.paths, &cx.app.settings);
            let (mode, plan_file) = match &cx.session {
                Some(session) => {
                    let id = Path::new(&session.file).file_stem().unwrap_or_default();
                    let id = id.to_string_lossy();
                    (session.mode, tools::plan_file(paths, &id))
                }
                None => (mode::find(&settings.mode)?, String::new()),
            };
            let asks = tools::asks::of(paths, known(permission)?, &target.join(" "))
                .map_err(anyhow::Error::msg)?;
            let locks = mode.locks(&plan_file);
            let mut decision = mode.policy(&settings.permission, &locks).decide(&asks);
            // The user confirms every post, whatever the rules and the mode allow.
            if permission == catalog::FORUM_POST.name && decision == Decision::Allow {
                decision = Decision::Ask;
            }
            let mut lines = Vec::new();
            for ask in &asks {
                for on in &ask.patterns {
                    let rules = &settings.permission;
                    lines.push(explain(rules, &locks, mode, &ask.permission, on));
                }
            }
            Ok(format!("{}\n\n{}", verdict(&decision, mode), lines.join("\n")).into())
        })
    }
}

fn known(permission: &str) -> anyhow::Result<&'static str> {
    let find = catalog::names().find(|name| *name == permission);
    find.ok_or_else(|| {
        let all: Vec<&str> = catalog::names().collect();
        let vars = [("permission", permission), ("all", &all.join(", "))];
        anyhow::anyhow!(fill(&TEXT.unknown, &vars))
    })
}

fn verdict(decision: &Decision, mode: &Mode) -> String {
    let (text, what) = match decision {
        Decision::Allow => (&TEXT.allow, ""),
        Decision::Ask => (&TEXT.ask, ""),
        Decision::Deny { what, by: By::Rule } => (&TEXT.denied, what.as_str()),
        Decision::Deny { what, by: By::Mode } => (&TEXT.locked, what.as_str()),
    };
    fill(text, &[("mode", &mode.label), ("what", what)])
}

/// The rule that decides about `permission` on `on`, and the mode's lock when it has one.
fn explain(rules: &[Rule], locks: &[Rule], mode: &Mode, permission: &str, on: &str) -> String {
    let what = format!("{permission} {on}");
    let mut said = match rule::last_match(rules, permission, on) {
        Some(rule) => {
            let pattern = format!("{} {}", rule.permission, rule.pattern);
            let vars = [
                ("what", what.as_str()),
                ("pattern", &pattern),
                ("action", word(rule.action)),
            ];
            fill(&TEXT.rule, &vars)
        }
        None => fill(&TEXT.no_rule, &[("what", &what)]),
    };
    if let Some(lock) = rule::last_match(locks, permission, on) {
        let vars = [("mode", mode.label.as_str()), ("action", word(lock.action))];
        said.push_str(&fill(&TEXT.lock, &vars));
    }
    said
}

fn word(action: Action) -> &'static str {
    match action {
        Action::Allow => &TEXT.allows,
        Action::Ask => &TEXT.asks,
        Action::Deny => &TEXT.denies,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;
    use crate::commands::Scope;

    async fn said(mode: &str, line: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::for_tests(dir.path());
        app.settings.mode = mode.into();
        app.settings.permission.push(Rule {
            permission: "bash".into(),
            pattern: "rm *".into(),
            action: Action::Deny,
        });
        let cx = Ctx {
            app: &app,
            scope: Scope::Cli,
            session: None,
        };
        let args: Vec<String> = line.split(' ').map(str::to_owned).collect();
        match Permissions.run(&cx, &args).await {
            Ok(outcome) => outcome.text,
            Err(e) => e.to_string(),
        }
    }

    #[tokio::test]
    async fn it_says_what_would_happen_and_which_rule_decides() {
        for (mode, line, wants) in [
            ("manual", "bash git status", vec!["allows it", "rule `bash"]),
            ("manual", "bash make x", vec!["MANUAL asks first"]),
            // Each command of a line counts, as when the tool runs it.
            (
                "manual",
                "bash make x && rm y",
                vec!["A rule refuses it: `bash rm y`", "`bash rm *` says deny"],
            ),
            (
                "plan",
                "edit a.rs",
                vec!["PLAN refuses it", "; PLAN says deny"],
            ),
            // Windows puts its drive in front of the path.
            (
                "manual",
                "read /etc/hosts",
                vec![
                    "`external_directory ",
                    "/etc/hosts`: the rule `* *` says ask",
                ],
            ),
            ("auto", "forum_post some.forum", vec!["AUTO asks first"]),
            // AUTO passes over deny rules too, and the rule it passes over is named.
            ("auto", "bash rm y", vec!["AUTO allows it", "says deny"]),
            ("manual", "nope x", vec!["no permission `nope`", "webfetch"]),
            ("manual", "bash", vec!["usage: crowbot permissions"]),
        ] {
            let said = said(mode, line).await;
            for want in wants {
                assert!(said.contains(want), "{mode} {line}: {want} not in\n{said}");
            }
        }
    }
}
