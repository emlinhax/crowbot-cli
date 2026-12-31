//! Local reports. Only reports about a conversation open the saved branch.

use std::path::Path;
use std::sync::LazyLock;

use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde_json::json;

use super::{Command, Ctx, Outcome, Spec};
use crate::agent::kinds;
use crate::config::{limits, trust};
use crate::conversation::message::{Message, Part, Usage};
use crate::io::search::{cache, cache::Operation, symbols};
use crate::io::{clock, fs};
use crate::mcp::State;
use crate::permission::{
    catalog,
    gate::{Ask, Decision},
    rule::{self, Action},
};
use crate::session::{list, reader, transcript::Transcript};
use crate::text::{controls, shorten, template::fill, units::usd_micros};
use crate::{data, mode};

pub struct Insight {
    spec: LazyLock<Spec>,
    render: fn(&Ctx, &[String]) -> anyhow::Result<String>,
}

impl Command for Insight {
    fn spec(&self) -> &Spec {
        &self.spec
    }

    fn run<'a>(
        &'a self,
        cx: &'a Ctx<'a>,
        args: &'a [String],
    ) -> BoxFuture<'a, anyhow::Result<Outcome>> {
        Box::pin(async move {
            if std::ptr::eq(self, &CACHE) && args == ["rebuild"] {
                return rebuild(cx).await.map(Into::into);
            }
            Ok((self.render)(cx, args)?.into())
        })
    }
}

macro_rules! report {
    ($id:ident, $name:literal, $render:expr) => {
        pub static $id: Insight = Insight {
            spec: super::spec!($name),
            render: |cx, args| {
                cx.no_args($id.spec(), args)?;
                let show: fn(&Ctx) -> anyhow::Result<String> = $render;
                show(cx)
            },
        };
    };
}

report!(DASHBOARD, "dashboard", |cx| overview(cx, false));
report!(EXPORT, "export", |cx| overview(cx, true));
report!(CONTEXT, "context", context);
pub static CACHE: Insight = Insight {
    spec: super::spec!("cache"),
    render: cache_report,
};
report!(REVIEW, "review", |cx| changes(cx, false));
report!(DIFF, "diff", |cx| changes(cx, true));
pub static AGENTS: Insight = Insight {
    spec: super::spec!("agents"),
    render: agents,
};
report!(MCP, "mcp", |cx| Ok(mcp(cx)));
pub static PERMISSIONS: Insight = Insight {
    spec: super::spec!("permissions"),
    render: permissions,
};
report!(SETTINGS, "settings", settings);

pub static HISTORY: Insight = Insight {
    spec: super::spec!("history"),
    render: |cx, args| Ok(history(cx, &args.join(" ").to_lowercase())),
};

fn active_mode(cx: &Ctx) -> anyhow::Result<&'static mode::Mode> {
    if let Some(session) = &cx.session
        && let Some(active) = mode::all().iter().find(|m| m.label == session.mode)
    {
        return Ok(active);
    }
    mode::find(&cx.app.settings.mode)
}

// Model IDs and preset names can be arbitrary project config strings.
fn model(cx: &Ctx) -> String {
    let id = cx
        .session
        .as_ref()
        .map_or(&cx.app.settings.model, |s| &s.model);
    crate::models::snapshot()
        .into_iter()
        .find(|m| m.id == *id)
        .map_or_else(|| trust::mask().to_owned(), |m| m.id)
}

fn overview(cx: &Ctx, export: bool) -> anyhow::Result<String> {
    static BODY: LazyLock<String> = data::load!("commands/dashboard.toml", "body");
    let saved = cx.saved_session()?;
    let mut tools = 0_usize;
    let mut errors = 0;
    let messages = saved.as_ref().map_or(&[] as &[Message], |t| &t.messages);
    for message in messages {
        if let Message::Tool(result) = message {
            tools += 1;
            errors += usize::from(result.is_error);
        }
    }
    let tasks = saved.as_ref().and_then(Transcript::open_tasks).is_some();
    let usage = saved
        .as_ref()
        .map_or_else(Usage::default, Transcript::usage);
    if export {
        // Allowlist counts, not session identifiers, user strings or tool metadata.
        return Ok(json!({
            "saved": saved.is_some(), "messages": messages.len(), "tool_results": tools,
            "tool_errors": errors, "open_tasks": tasks, "usage": usage,
        })
        .to_string());
    }
    Ok(fill(
        &BODY,
        &[
            ("model", &model(cx)),
            ("mode", &active_mode(cx)?.label),
            ("messages", &messages.len().to_string()),
            ("tools", &tools.to_string()),
            ("errors", &errors.to_string()),
            ("tasks", &tasks.to_string()),
            ("input", &usage.input.to_string()),
            ("cached", &usage.cached.to_string()),
            ("output", &usage.output.to_string()),
            ("cost", &usd_micros(usage.cost_micros)),
        ],
    ))
}

fn context(cx: &Ctx) -> anyhow::Result<String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Text {
        body: String,
        profile: String,
        empty: String,
        unknown: String,
    }
    static TEXT: LazyLock<Text> = data::load!("commands/context.toml", "text");
    let saved = cx.saved_session()?;
    let t = saved.as_ref();
    let input = t
        .and_then(Transcript::last_used)
        .map(|(_, u)| u.input.to_string());
    let window = cx
        .session
        .as_ref()
        .and_then(|s| s.context_pct)
        .map(|n| format!("{n}%"));
    let profile = t
        .and_then(|t| t.profiles.iter().rev().flatten().find_map(|p| p.request))
        .map(|p| {
            fill(
                &TEXT.profile,
                &[
                    ("system", &p.system.to_string()),
                    ("schemas", &p.schemas.to_string()),
                    ("messages", &p.messages.to_string()),
                    ("tools", &p.tool_results.to_string()),
                    ("saved", &p.saved.to_string()),
                ],
            )
        });
    let threshold = limits::get().compaction.threshold_pct.value;
    Ok(fill(
        &TEXT.body,
        &[
            ("tail", &t.map_or(0, |t| t.context().1.len()).to_string()),
            (
                "summarised",
                &t.map_or(0, Transcript::summarised).to_string(),
            ),
            ("threshold", &threshold.to_string()),
            ("input", input.as_ref().unwrap_or(&TEXT.unknown)),
            ("window", window.as_ref().unwrap_or(&TEXT.unknown)),
            ("profile", profile.as_ref().unwrap_or(&TEXT.empty)),
        ],
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CacheText {
    body: String,
    unknown: String,
    disabled: String,
    denied: String,
    unavailable: String,
    removed: String,
    rebuilt: String,
}

static CACHE_TEXT: LazyLock<CacheText> = data::load!("commands/cache.toml", "text");

async fn rebuild(cx: &Ctx<'_>) -> anyhow::Result<String> {
    anyhow::ensure!(cx.app.settings.cache.enabled, "{}", CACHE_TEXT.disabled);
    let permission = catalog::SEARCH.name;
    let mode = active_mode(cx)?;
    // This is a local command, not a tool call. Even AUTO must respect an explicit deny.
    anyhow::ensure!(
        rule::evaluate(&cx.app.settings.permission, permission, ".") == Action::Allow
            && rule::last_match(&mode.lock, permission, ".").is_none_or(|a| a == Action::Allow),
        "{}",
        CACHE_TEXT.denied
    );
    let root = cx.app.paths.project.clone();
    let result = tokio::task::spawn_blocking(move || symbols::rebuild(&root))
        .await?
        .ok_or_else(|| anyhow::anyhow!("{}", CACHE_TEXT.unavailable))?;
    Ok(fill(
        &CACHE_TEXT.rebuilt,
        &[
            ("symbols", &result.matches.to_string()),
            ("files", &result.files.to_string()),
            ("skipped", &result.skipped.to_string()),
            ("partial", &result.partial.to_string()),
        ],
    ))
}

fn cache_report(cx: &Ctx, args: &[String]) -> anyhow::Result<String> {
    let op = match args {
        [] => Operation::Status,
        [arg] if arg == "status" => Operation::Status,
        [arg] if arg == "clear" => Operation::Clear,
        [arg] if arg == "prune" => Operation::Prune,
        _ => return Err(cx.usage(CACHE.spec())),
    };
    let paths = &cx.app.paths;
    let config = &cx.app.settings.cache;
    anyhow::ensure!(
        op == Operation::Status || config.enabled,
        "{}",
        CACHE_TEXT.disabled
    );
    let status = cache::maintain(paths, config, op);
    let root = if cache::plain_dir(&paths.project) {
        fs::canonical(&paths.project)
    } else {
        paths.project.clone()
    };
    if op != Operation::Status {
        symbols::clear(&root);
        return Ok(fill(
            &CACHE_TEXT.removed,
            &[
                ("removed", &status.removed.to_string()),
                ("skipped", &status.skipped.to_string()),
            ],
        ));
    }
    let (files, symbols) = symbols::counts(&root);
    let safe_session = cx.session.as_ref().map_or_else(
        || paths.sessions_dir().parent().is_some_and(cache::plain_dir),
        |s| cache::regular(Path::new(&s.file)),
    );
    let u = if safe_session {
        cx.saved_session()?
            .as_ref()
            .map_or_else(Usage::default, Transcript::usage)
    } else {
        Usage::default()
    };
    let rate = (u.input > 0).then(|| format!("{:.1}%", u.cached as f64 * 100.0 / u.input as f64));
    Ok(fill(
        &CACHE_TEXT.body,
        &[
            ("cached", &u.cached.to_string()),
            ("input", &u.input.to_string()),
            ("uncached", &u.input.saturating_sub(u.cached).to_string()),
            ("rate", rate.as_ref().unwrap_or(&CACHE_TEXT.unknown)),
            ("models", &status.models.to_string()),
            ("decompile", &status.answers.to_string()),
            ("bytes", &status.bytes.to_string()),
            ("files", &files.to_string()),
            ("symbols", &symbols.to_string()),
            ("enabled", &config.enabled.to_string()),
            ("size", &config.max_size_mb.to_string()),
            ("days", &config.retention_days.to_string()),
        ],
    ))
}

fn changes(cx: &Ctx, patches: bool) -> anyhow::Result<String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Text {
        empty: String,
        body: String,
        row: String,
    }
    static TEXT: LazyLock<Text> = data::load!("commands/review.toml", "text");
    static PATCH: LazyLock<String> = data::load!("commands/diff.toml", "patch");
    let mut rows = Vec::new();
    for message in cx.saved_session()?.into_iter().flat_map(|t| t.messages) {
        let Message::Tool(r) = message else { continue };
        let semantic_edit =
            r.name == "lsp" && r.details.as_ref().is_some_and(|d| d["diff"].is_string());
        if r.is_error || !(semantic_edit || matches!(r.name.as_str(), "edit" | "write" | "fs")) {
            continue;
        }
        rows.push(fill(
            &TEXT.row,
            &[
                ("tool", &r.name),
                ("result", &controls::for_terminal(&r.content)),
            ],
        ));
        if patches && let Some(diff) = r.details.as_ref().and_then(|d| d["diff"].as_str()) {
            rows.push(fill(&PATCH, &[("diff", &controls::as_printed(diff))]));
        }
    }
    Ok(if rows.is_empty() {
        TEXT.empty.clone()
    } else {
        fill(&TEXT.body, &[("changes", &rows.join("\n\n"))])
    })
}

fn history(cx: &Ctx, query: &str) -> String {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Text {
        empty: String,
        row: String,
        time: String,
    }
    static TEXT: LazyLock<Text> = data::load!("commands/history.toml", "text");
    // list::list refreshes the resume index on disk. History must not write it.
    let mut rows = Vec::new();
    for (modified, path) in list::history_files(&cx.app.paths) {
        let Ok(Some(text)) = fs::read_string(&path) else {
            continue;
        };
        let messages = reader::messages(&text);
        let mut prompts = messages.iter().filter_map(|m| match m {
            Message::User { parts } => Some(parts),
            _ => None,
        });
        let Some(first) = prompts.next() else {
            continue;
        };
        let prompt = Part::text_of(first);
        let id = path.file_stem().unwrap_or_default().to_string_lossy();
        if !id.to_lowercase().contains(query) && !prompt.to_lowercase().contains(query) {
            continue;
        }
        let when = modified
            .and_then(|t| jiff::Timestamp::try_from(t).ok())
            .map(|t| clock::local(t, &TEXT.time))
            .unwrap_or_default();
        let prompt = controls::for_terminal(&prompt);
        let preview = shorten::line(&prompt, limits::get().print.note_chars.value);
        rows.push(fill(
            &TEXT.row,
            &[
                ("id", &controls::for_terminal(&id)),
                ("when", &when),
                ("count", &(1 + prompts.count()).to_string()),
                ("prompt", &preview),
            ],
        ));
    }
    if rows.is_empty() {
        TEXT.empty.clone()
    } else {
        rows.join("\n")
    }
}

// Only display generated session names, never arbitrary stems or call IDs from the log.
fn task_id(session: &str) -> Option<&str> {
    let stem = session.rsplit(['/', '\\']).next()?.strip_suffix(".jsonl")?;
    let (stamp, id) = stem.split_once('_')?;
    let (date, time) = stamp.split_once('T')?;
    (date.len() == 8
        && time.len() == 6
        && date.bytes().chain(time.bytes()).all(|b| b.is_ascii_digit())
        && matches!(id.len(), 8 | 16)
        && id.bytes().all(|b| b.is_ascii_hexdigit()))
    .then_some(stem)
}

fn agents(cx: &Ctx, args: &[String]) -> anyhow::Result<String> {
    use crate::live::agents::State as AgentState;

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Text {
        live: String,
        empty: String,
        queued: String,
        running: String,
        stopping: String,
        requested: String,
        missing: String,
        session_only: String,
        body: String,
        kind: String,
        task: String,
        unknown: String,
        outcomes: Vec<String>,
        unavailable: String,
    }
    static TEXT: LazyLock<Text> = data::load!("commands/agents.toml", "text");
    let session = cx
        .session
        .as_ref()
        .filter(|_| cx.scope == super::Scope::Session);
    match args {
        [] => {}
        [action, id] if action == "stop" && id.bytes().all(|b| b.is_ascii_digit()) => {
            let id = id
                .parse::<std::num::NonZeroU64>()
                .map_err(|_| cx.usage(AGENTS.spec()))?;
            let session = session.ok_or_else(|| anyhow::anyhow!("{}", TEXT.session_only))?;
            let message = |template: &str| fill(template, &[("id", &id.to_string())]);
            anyhow::ensure!(session.agents.stop(id.get()), "{}", message(&TEXT.missing));
            return Ok(message(&TEXT.requested));
        }
        _ => return Err(cx.usage(AGENTS.spec())),
    }
    let live = session.map(|session| {
        let mut rows = Vec::new();
        for agent in session.agents.all() {
            let state = match agent.state {
                AgentState::Queued => &TEXT.queued,
                AgentState::Running => &TEXT.running,
                AgentState::Stopping => &TEXT.stopping,
            };
            let kind = kinds::get(&agent.kind).map_or(&TEXT.unknown, |kind| &kind.id);
            rows.push(fill(
                &TEXT.task,
                &[
                    ("id", &agent.id.to_string()),
                    ("kind", kind),
                    ("outcome", state),
                    ("turns", &agent.turns.to_string()),
                    ("calls", &agent.calls.to_string()),
                ],
            ));
        }
        if rows.is_empty() {
            TEXT.empty.clone()
        } else {
            fill(&TEXT.live, &[("rows", &rows.join("\n"))])
        }
    });
    let kinds = kinds::all()
        .iter()
        .map(|k| fill(&TEXT.kind, &[("id", &k.id), ("summary", &k.summary)]))
        .collect::<Vec<_>>()
        .join("\n");
    let saved = match cx.saved_session() {
        Ok(saved) => saved,
        Err(_) => match live {
            Some(live) => return Ok(format!("{live}\n\n{}", TEXT.unavailable)),
            None => anyhow::bail!("{}", TEXT.unavailable),
        },
    };
    let mut total = 0_usize;
    let mut errors = 0_usize;
    let mut rows = Vec::new();
    for message in saved.iter().flat_map(|t| &t.messages).rev() {
        let Message::Tool(r) = message else { continue };
        if r.name != crate::tools::TASK {
            continue;
        }
        total += 1;
        errors += usize::from(r.is_error);
        if rows.len() >= limits::get().session.resume_list.value {
            continue;
        }
        let details = r.details.as_ref().unwrap_or(&serde_json::Value::Null);
        let id = details["session"].as_str().and_then(task_id);
        let kind = details["agent"].as_str().and_then(kinds::get);
        let outcome = details["outcome"]
            .as_str()
            .filter(|&s| TEXT.outcomes.iter().any(|o| o == s));
        let count = |key: &str| {
            details[key]
                .as_u64()
                .map_or_else(|| TEXT.unknown.clone(), |n| n.to_string())
        };
        rows.push(fill(
            &TEXT.task,
            &[
                ("id", id.unwrap_or(&TEXT.unknown)),
                ("kind", kind.map_or(&TEXT.unknown, |k| &k.id)),
                ("outcome", outcome.unwrap_or(&TEXT.unknown)),
                ("turns", &count("turns")),
                ("calls", &count("calls")),
            ],
        ));
    }
    let report = fill(
        &TEXT.body,
        &[
            ("kinds", &kinds),
            ("total", &total.to_string()),
            ("errors", &errors.to_string()),
            ("shown", &rows.len().to_string()),
            ("tasks", &rows.join("\n")),
        ],
    );
    Ok(match live {
        Some(live) => format!("{live}\n\n{report}"),
        None => report,
    })
}

fn mcp(cx: &Ctx) -> String {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Text {
        empty: String,
        row: String,
        running: String,
        enabled: String,
        off: String,
        stopped: String,
        failed: String,
    }
    static TEXT: LazyLock<Text> = data::load!("commands/mcp.toml", "text");
    let mut rows = Vec::new();
    let mut add = |name: &str, state: &str| {
        rows.push(fill(&TEXT.row, &[("name", name), ("state", state)]));
    };
    if let Some(session) = &cx.session {
        for server in &session.mcp {
            let state = match &server.state {
                State::Running { tools } => fill(&TEXT.running, &[("count", &tools.to_string())]),
                State::Failed(_) => TEXT.failed.clone(),
                State::Off => TEXT.off.clone(),
                State::Stopped => TEXT.stopped.clone(),
            };
            add(&server.name, &state);
        }
    } else {
        for (name, server) in &cx.app.settings.mcp {
            let state = if server.enabled {
                &TEXT.enabled
            } else {
                &TEXT.off
            };
            add(name, state);
        }
    }
    if rows.is_empty() {
        TEXT.empty.clone()
    } else {
        rows.join("\n")
    }
}

fn permissions(cx: &Ctx, args: &[String]) -> anyhow::Result<String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Text {
        body: String,
        check: String,
        none: String,
    }
    static TEXT: LazyLock<Text> = data::load!("commands/permissions.toml", "text");
    let mode = active_mode(cx)?;
    let rules = &cx.app.settings.permission;
    if let Some((name, words)) = args.split_first() {
        let target = words.join(" ");
        if target.trim().is_empty() || !catalog::ALL.iter().any(|p| p.name == name) {
            return Err(cx.usage(PERMISSIONS.spec()));
        }
        let plan = cx
            .session
            .as_ref()
            .and_then(|s| Path::new(&s.file).file_stem()?.to_str())
            .map(|id| crate::tools::plan_file(&cx.app.paths, id))
            .unwrap_or_default();
        let locks = mode.locks(&plan);
        let action = rule::evaluate(rules, name, &target);
        let lock = rule::last_match(&locks, name, &target)
            .map_or_else(|| TEXT.none.clone(), |a| format!("{a:?}"));
        // Decision::Deny carries the raw target in its explanation.
        let verdict = match mode.policy(rules, &locks).decide(&[Ask::new(name, target)]) {
            Decision::Allow => Action::Allow,
            Decision::Ask => Action::Ask,
            Decision::Deny(_) => Action::Deny,
        };
        return Ok(fill(
            &TEXT.check,
            &[
                ("mode", &mode.label),
                ("permission", name),
                ("action", &format!("{action:?}")),
                ("lock", &lock),
                ("verdict", &format!("{verdict:?}")),
            ],
        ));
    }
    let names: Vec<_> = catalog::ALL.iter().map(|p| p.name).collect();
    let count = |action| {
        rules
            .iter()
            .filter(|r| r.action == action)
            .count()
            .to_string()
    };
    Ok(fill(
        &TEXT.body,
        &[
            ("mode", &mode.label),
            ("names", &names.join(", ")),
            ("allow", &count(Action::Allow)),
            ("ask", &count(Action::Ask)),
            ("deny", &count(Action::Deny)),
            ("locks", &mode.lock.len().to_string()),
            ("on_ask", &format!("{:?}", mode.verdicts.ask)),
            ("on_deny", &format!("{:?}", mode.verdicts.deny)),
        ],
    ))
}

fn settings(cx: &Ctx) -> anyhow::Result<String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Text {
        body: String,
        default: String,
    }
    static TEXT: LazyLock<Text> = data::load!("commands/settings.toml", "text");
    let s = &cx.app.settings;
    let effort = cx.session.as_ref().map_or(&s.effort, |live| &live.effort);
    let effort = match effort {
        Some(id) => crate::effort::get(id).map_or(trust::mask(), |level| level.id.as_str()),
        None => &TEXT.default,
    };
    let withheld = s.untrusted.as_ref().map_or(0, |u| u.keys.len());
    Ok(fill(
        &TEXT.body,
        &[
            ("model", &model(cx)),
            ("mode", &active_mode(cx)?.label),
            ("effort", effort),
            ("shell", &s.shell.is_some().to_string()),
            ("isolated", &s.isolation.is_some().to_string()),
            ("verify", &s.verify.is_some().to_string()),
            ("update", &s.auto_update.to_string()),
            ("discovery", &s.mcp_discovery.to_string()),
            ("servers", &s.mcp.len().to_string()),
            ("rules", &s.permission.len().to_string()),
            ("withheld", &withheld.to_string()),
        ],
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;
    use crate::commands::Scope;

    #[tokio::test]
    async fn permission_checks_use_one_raw_target_and_hide_it_even_on_denial() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::for_tests(dir.path());
        app.settings.permission.push(rule::Rule {
            permission: catalog::BASH.name.into(),
            pattern: "git log private-marker".into(),
            action: Action::Deny,
        });
        for (mode, lock, verdict) in [
            ("manual", "none", "Deny"),
            ("plan", "Allow", "Deny"),
            ("auto", "none", "Allow"),
        ] {
            app.settings.mode = mode.into();
            let cx = Ctx {
                app: &app,
                scope: Scope::Cli,
                session: None,
            };
            let args = ["bash", "git", "log", "private-marker"].map(String::from);
            let text = PERMISSIONS.run(&cx, &args).await.unwrap().text;
            assert!(
                text.contains(&format!(
                    "Rule action: Deny. Mode lock: {lock}. Verdict: {verdict}."
                )),
                "{text}"
            );
            assert!(!text.contains("private-marker"));
            for bad in [&args[..1], &args[2..]] {
                let error = PERMISSIONS.run(&cx, bad).await.unwrap_err();
                assert!(!error.to_string().contains("private-marker"));
            }
        }
    }

    #[tokio::test]
    async fn only_a_live_session_can_stop_a_numbered_agent() {
        let dir = tempfile::tempdir().unwrap();
        let app = App::for_tests(dir.path());
        let mut cx = Ctx {
            app: &app,
            scope: Scope::Cli,
            session: None,
        };
        let stop = ["stop", "1"].map(String::from);
        assert!(AGENTS.run(&cx, &stop).await.is_err());
        cx.scope = Scope::Session;
        let agents = std::sync::Arc::new(crate::live::agents::Agents::default());
        cx.session = Some(crate::commands::Session {
            agents: agents.clone(),
            jobs: Default::default(),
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
        });
        let parent = tokio_util::sync::CancellationToken::new();
        let first = agents.register("explore", &parent);
        first.running();
        let other = agents.register("private-marker", &parent);
        let text = AGENTS.run(&cx, &[]).await.unwrap().text;
        assert!(text.contains("`1` · explore · running"));
        assert!(text.contains("queued") && !text.contains("private-marker"));
        assert!(text.contains("Saved task runs"));
        for args in [
            "stop", "stop 0", "stop +1", "stop x", "stop 3", "stop 1 2", "kill 1",
        ] {
            let args: Vec<_> = args.split_whitespace().map(str::to_owned).collect();
            assert!(AGENTS.run(&cx, &args).await.is_err());
        }
        assert!(!first.cancel.is_cancelled());
        let out = AGENTS.run(&cx, &stop).await.unwrap();
        assert!(out.effects.is_empty());
        assert!(first.cancel.is_cancelled() && !other.cancel.is_cancelled());
        assert!(
            AGENTS
                .run(&cx, &[])
                .await
                .unwrap()
                .text
                .contains("stopping")
        );
        drop(first);
        assert!(AGENTS.run(&cx, &stop).await.is_err());
    }

    #[tokio::test]
    async fn agents_show_only_recent_safe_task_metadata_on_the_saved_branch() {
        let dir = tempfile::tempdir().unwrap();
        let app = App::for_tests(dir.path());
        let cx = Ctx {
            app: &app,
            scope: Scope::Cli,
            session: None,
        };
        let mut t = Transcript::create(&app.paths);
        t.push(Message::user_text("private-marker")).unwrap();
        let task = |session: &str, agent: &str, outcome: &str| {
            serde_json::from_value(json!({
                "role": "tool", "name": "task", "content": "private-marker",
                "call_id": "private-marker", "is_error": outcome == "failed",
                "details": {"session": session, "agent": agent, "outcome": outcome,
                    "description": "private-marker", "turns": 2, "calls": 3}
            }))
            .unwrap()
        };
        let id = "20260930T120000_1234567890abcdef";
        let path = format!("private-marker/{id}.jsonl");
        t.push(task(&path, "explore", "failed")).unwrap();
        t.push(task(
            "private-marker.jsonl",
            "private-marker",
            "private-marker",
        ))
        .unwrap();
        let text = AGENTS.run(&cx, &[]).await.unwrap().text;
        assert!(text.contains("total: 2 · errors: 1"));
        assert!(text.contains(&format!("`{id}` · explore · failed · turns: 2, calls: 3")));
        assert!(!text.contains("private-marker") && !text.contains(".jsonl"));
        t.rewind(1).unwrap();
        let text = AGENTS.run(&cx, &[]).await.unwrap().text;
        assert!(text.contains("total: 0") && !text.contains(id));
        t.push(task(&path, "explore", "done")).unwrap();
        let limit = limits::get().session.resume_list.value;
        for i in 0..limit {
            let session = format!(r"private-marker\20260930T120001_{i:016x}.jsonl");
            t.push(task(&session, "general", "done")).unwrap();
        }
        let text = AGENTS.run(&cx, &[]).await.unwrap().text;
        assert_eq!(text.matches(" · general · done").count(), limit);
        assert!(!text.contains(id) && !text.contains("private-marker"));
    }

    #[tokio::test]
    async fn cache_requires_explicit_operations_and_allowed_search() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::for_tests(dir.path());
        let model = app.paths.models_cache();
        fs::write_atomic(&model, b"catalog", fs::Access::Private).unwrap();
        fs::write_atomic(
            &dir.path().join("test.rs"),
            b"fn test() {}",
            fs::Access::Private,
        )
        .unwrap();
        let cx = Ctx {
            app: &app,
            scope: Scope::Cli,
            session: None,
        };
        let status = CACHE.run(&cx, &[]).await.unwrap();
        assert_eq!(
            status.text,
            CACHE.run(&cx, &["status".into()]).await.unwrap().text
        );
        assert!(
            CACHE
                .run(&cx, &["clear".into(), "all".into()])
                .await
                .is_err()
        );
        let out = CACHE.run(&cx, &["rebuild".into()]).await.unwrap();
        assert!(out.text.contains("1 declarations"));
        assert!(fs::exists(&model));
        app.settings.permission.push(rule::Rule {
            permission: catalog::SEARCH.name.into(),
            pattern: ".".into(),
            action: Action::Deny,
        });
        let cx = Ctx {
            app: &app,
            scope: Scope::Cli,
            session: None,
        };
        assert!(CACHE.run(&cx, &["rebuild".into()]).await.is_err());
        app.settings.cache.enabled = false;
        let cx = Ctx {
            app: &app,
            scope: Scope::Cli,
            session: None,
        };
        assert!(CACHE.run(&cx, &["clear".into()]).await.is_err());
        assert!(fs::exists(&model));
        app.settings.cache.enabled = true;
        let cx = Ctx {
            app: &app,
            scope: Scope::Cli,
            session: None,
        };
        CACHE.run(&cx, &["clear".into()]).await.unwrap();
        assert!(!fs::exists(&model));
    }

    #[tokio::test]
    async fn local_reports_keep_private_values_out_of_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::for_tests(dir.path());
        let secret = "private-marker";
        app.settings.model = secret.into();
        app.settings.verify = Some(secret.into());
        app.settings.permission[0].pattern = secret.into();
        let mut transcript = Transcript::create(&app.paths);
        transcript.push(Message::user_text(secret)).unwrap();
        let cx = Ctx {
            app: &app,
            scope: Scope::Cli,
            session: None,
        };
        for report in [
            &DASHBOARD,
            &CONTEXT,
            &CACHE,
            &DIFF,
            &REVIEW,
            &AGENTS,
            &MCP,
            &PERMISSIONS,
            &SETTINGS,
        ] {
            let out = report.run(&cx, &[]).await.unwrap();
            assert!(!out.text.is_empty() && !out.text.contains(secret));
            assert!(out.effects.is_empty());
        }
        let out = EXPORT.run(&cx, &[]).await.unwrap();
        let meta: serde_json::Value = serde_json::from_str(&out.text).unwrap();
        assert_eq!(meta["messages"], 1);
        assert!(!out.text.contains(secret));
        assert!(history(&cx, "marker").contains(secret));
        assert!(!history(&cx, "other").contains(secret));
    }
}
