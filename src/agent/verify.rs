//! Auto-verify grounding: when a top-level run that changed files would end, run the project's
//! configured check (the `verify` setting; unset = off) and, on a clean failure, hand the output
//! back so the model fixes it instead of ending broken. `verify` is not an untrusted-settable key
//! (trust.toml), so only the user's own or a trusted folder's config sets the command crowbot runs.

use std::collections::VecDeque;
use std::sync::LazyLock;
use std::time::Duration;

use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use crate::agent::model_text;
use crate::config::limits;
use crate::config::paths::Paths;
use crate::config::settings::Settings;
use crate::config::trust;
use crate::conversation::message::Part;
use crate::data;
use crate::io::fs;
use crate::io::proc::{self, Ended, ShellCommand};
use crate::text::template::fill;
use crate::text::truncate::{self, Keep};
use crate::text::wildcard::wildcard;
use crate::tools::shell;

static PROFILES: LazyLock<Vec<Profile>> = data::load!("verify.toml", "profile");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    name: String,
    markers: Vec<String>,
    command: String,
    #[serde(default)]
    overrides: Vec<Override>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Override {
    markers: Vec<String>,
    command: String,
}

pub(crate) struct Suggestion {
    pub name: &'static str,
    pub command: &'static str,
}

/// Project files select from embedded commands; neither names nor contents become shell input.
pub(crate) fn suggestions(paths: &Paths) -> std::io::Result<Vec<Suggestion>> {
    let entries = fs::list_dir(&paths.project)?;
    let matches = |markers: &[String]| {
        markers.iter().any(|marker| {
            entries
                .iter()
                .any(|e| !e.is_dir && wildcard(marker, &e.name))
        })
    };
    Ok(PROFILES
        .iter()
        .filter(|p| matches(&p.markers))
        .map(|p| {
            let command = p
                .overrides
                .iter()
                .find(|o| matches(&o.markers))
                .map_or(&p.command, |o| &o.command);
            Suggestion {
                name: &p.name,
                command,
            }
        })
        .collect())
}

pub(crate) enum Mode<'a> {
    Off,
    Explicit(&'a str),
    Blocked,
    Auto,
}

pub(crate) fn mode<'a>(settings: &'a Settings, paths: &Paths) -> Mode<'a> {
    match settings.verify.as_deref().map(str::trim) {
        None | Some("") => Mode::Off,
        Some("auto") if trust::is_trusted(paths).unwrap_or(false) => Mode::Auto,
        Some("auto") => Mode::Blocked,
        Some(command) => Mode::Explicit(command),
    }
}

fn resolve<'a>(settings: &'a Settings, paths: &Paths) -> Option<&'a str> {
    match mode(settings, paths) {
        Mode::Off | Mode::Blocked => None,
        Mode::Explicit(command) => Some(command),
        Mode::Auto => Some(suggestions(paths).ok()?.first()?.command),
    }
}

fn keep_tail(out: &mut VecDeque<u8>, chunk: &[u8], max: usize) {
    let chunk = &chunk[chunk.len().saturating_sub(max)..];
    out.drain(..(out.len() + chunk.len()).saturating_sub(max));
    out.extend(chunk);
}

/// The follow-up to hand back when the configured check fails, or `None` to let the run end: no
/// command set, nothing changed, out of attempts, not a top-level run, no shell, or the check
/// passed. A timeout, signal or cancel is inconclusive, not a failure, so it never loops the run.
pub async fn failure(
    settings: &Settings,
    paths: &Paths,
    cancel: &CancellationToken,
    changed: bool,
    top_level: bool,
    attempts: u32,
) -> Option<Vec<Part>> {
    let agent = &limits::get().agent;
    if !top_level || !changed || attempts >= agent.verify_attempts.value {
        return None;
    }
    let command = resolve(settings, paths)?;
    let tools = &limits::get().tools;
    let mut out = VecDeque::with_capacity(tools.max_bytes.value);
    let timeout = Duration::from_secs(agent.verify_timeout_secs.value);
    let mut collect = |chunk: &[u8]| keep_tail(&mut out, chunk, tools.max_bytes.value);
    let ended = if settings.isolation.is_some() {
        proc::isolation::run(settings, paths, command, timeout, cancel, &mut collect).await
    } else {
        let shell = shell::resolve(settings.shell.as_deref());
        proc::run(
            &ShellCommand {
                program: shell.program.as_deref()?,
                args: &shell.args,
                command,
                cwd: &paths.project,
                env: &shell.env,
                unset: &shell.unset,
                timeout,
                drain: tools.bash_drain_ms.ms(),
            },
            cancel,
            &mut collect,
        )
        .await
    };
    match ended {
        Ok(Ended::Exited(Some(0)) | Ended::Cancelled) => return None,
        Ok(Ended::Exited(Some(_))) => (),
        _ if settings.isolation.is_some() && !cancel.is_cancelled() => {
            keep_tail(
                &mut out,
                proc::isolation::DATA.failed.as_bytes(),
                tools.max_bytes.value,
            );
        }
        _ => return None,
    }
    let text = String::from_utf8_lossy(out.make_contiguous());
    // Lossy decoding can expand a partial code point at the start of the retained tail.
    let text = &text[text.ceil_char_boundary(text.len().saturating_sub(tools.max_bytes.value))..];
    let cut = truncate::cut(
        text,
        Keep::Tail,
        tools.max_lines.value,
        tools.max_bytes.value,
    );
    let message = fill(
        &model_text::get().verify_failed,
        &[("command", command), ("output", cut.text.trim())],
    );
    Some(vec![Part::Reminder { text: message }])
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::agent::testing::{Harness, reply, shared, text};
    use crate::config::paths::Paths;
    use crate::config::settings::{self, Overrides};
    use crate::conversation::message::Message;
    use crate::live::event::{AgentEvent, Outcome};
    use crate::live::prompt::{Prompt, Reply};

    fn setup() -> (tempfile::TempDir, Paths, Settings) {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().join("home"), dir.path().join("proj"));
        crate::io::fs::make_dir(&paths.home).unwrap();
        crate::io::fs::make_dir(&paths.project).unwrap();
        let settings = settings::load(&paths, &Overrides::default()).unwrap();
        (dir, paths, settings)
    }

    #[test]
    fn auto_needs_both_project_trust_and_an_explicit_opt_in() {
        let (_dir, paths, mut settings) = setup();
        settings.verify = Some(" auto ".into());
        fs::write_atomic(&paths.project.join("go.mod"), b"", fs::Access::Shared).unwrap();
        assert_eq!(resolve(&settings, &paths), None);
        trust::trust(&paths).unwrap();
        assert_eq!(resolve(&settings, &paths), Some("go test ./..."));
        settings.verify = None;
        assert_eq!(resolve(&settings, &paths), None);
        fs::write_atomic(&paths.trusted(), b"{", fs::Access::Private).unwrap();
        settings.verify = Some("auto".into());
        assert_eq!(resolve(&settings, &paths), None);
        settings.verify = Some(" my check ".into());
        assert_eq!(resolve(&settings, &paths), Some("my check"));
    }

    #[test]
    fn profiles_match_only_root_files_in_catalog_order() {
        let (_dir, paths, mut settings) = setup();
        settings.verify = Some("auto".into());
        trust::trust(&paths).unwrap();
        fs::make_dir(&paths.project.join("go.mod")).unwrap();
        let write =
            |name| fs::write_atomic(&paths.project.join(name), b"", fs::Access::Shared).unwrap();
        write("nested/package.json");
        write("pnpm-lock.yaml");
        assert_eq!(resolve(&settings, &paths), None);
        for name in [
            "Foo; echo text.csproj",
            "CMakeLists.txt",
            "pyproject.toml",
            "package.json",
            "Cargo.toml",
            "Cargo.lock",
        ] {
            write(name);
        }
        let checks: Vec<_> = suggestions(&paths)
            .unwrap()
            .into_iter()
            .map(|check| check.command)
            .collect();
        assert_eq!(
            checks,
            [
                "cargo check --locked --all-targets",
                "pnpm test",
                "python -m pytest",
                "cmake --build build",
                "dotnet test"
            ]
        );
        assert_eq!(resolve(&settings, &paths), Some(checks[0]));
    }

    #[test]
    fn streaming_retains_only_the_tail_even_for_oversize_chunks() {
        let mut out = VecDeque::with_capacity(5);
        for chunk in [b"123".as_slice(), b"45", b"67", b"890123456", b"7"] {
            keep_tail(&mut out, chunk, 5);
            assert!(out.len() <= 5);
        }
        assert_eq!(out.make_contiguous(), b"34567");
        keep_tail(&mut out, b"more", 0);
        assert!(out.is_empty());
    }

    #[tokio::test]
    async fn a_child_write_triggers_parent_verification_without_git() {
        let task = json!({"description": "write", "prompt": "write", "subagent_type": "general"});
        let mut h = Harness::new(vec![
            reply("", &[("t", "task", task)], "tool_calls"),
            reply(
                "",
                &[("w", "write", json!({"path": "work", "content": "x"}))],
                "tool_calls",
            ),
            text("wrote it"),
            text("done"),
        ])
        .await;
        h.app.settings.verify = Some("echo checked > verified".into());
        let (ended, _, _) = h.run(&shared("auto"), |_, _| {}).await;
        assert_eq!(ended.outcome, Outcome::Done);
        assert!(fs::exists(&h.app.paths.project.join("work")));
        assert!(fs::exists(&h.app.paths.project.join("verified")));
    }

    #[tokio::test]
    async fn reads_refusals_and_failed_commands_do_not_trigger_verification() {
        let calls = [
            ("r", "read", json!({"path": "work"})),
            ("w", "write", json!({"path": "new", "content": "x"})),
            ("b", "bash", json!({"command": "exit 1"})),
        ];
        let mut h = Harness::new(vec![reply("", &calls, "tool_calls"), text("done")]).await;
        h.write("work", "x");
        h.app.settings.verify = Some("echo checked > verified".into());
        let (ended, transcript, _) = h
            .run(&shared("manual"), |event, shared| {
                if let AgentEvent::Prompt {
                    id,
                    prompt: Prompt::Permission { tool, .. },
                    ..
                } = event
                {
                    let answer = if tool == "bash" {
                        Reply::Yes
                    } else {
                        Reply::Unavailable
                    };
                    shared.prompts.answer(*id, answer);
                }
            })
            .await;
        assert_eq!(ended.outcome, Outcome::Done);
        let results: Vec<_> = transcript
            .messages
            .iter()
            .filter_map(|m| match m {
                Message::Tool(r) => Some((r.is_error, r.refused.is_some())),
                _ => None,
            })
            .collect();
        assert_eq!(results, [(false, false), (true, true), (true, false)]);
        assert!(!fs::exists(&h.app.paths.project.join("verified")));
    }

    #[tokio::test]
    async fn isolation_failure_is_not_a_pass_or_a_host_check() {
        let (_dir, paths, mut settings) = setup();
        settings.verify = Some("echo wrong > host-check".into());
        settings.isolation = Some(crate::config::settings::Isolation {
            docker: paths.home.join(if cfg!(windows) {
                "docker.exe"
            } else {
                "docker"
            }),
            image: "local".into(),
        });
        let result = failure(&settings, &paths, &CancellationToken::new(), true, true, 0)
            .await
            .unwrap();
        assert!(
            matches!(result.as_slice(), [Part::Reminder { text }] if text.contains(&proc::isolation::DATA.failed))
        );
        assert!(!fs::exists(&paths.project.join("host-check")));
    }

    #[tokio::test]
    async fn the_gate_skips_before_the_check_would_run() {
        let (_dir, paths, mut settings) = setup();
        let cancel = CancellationToken::new();
        // No command: nothing to run.
        assert!(
            failure(&settings, &paths, &cancel, true, true, 0)
                .await
                .is_none()
        );
        // With one set, the gate still skips a subagent, an unchanged run, and the attempt cap —
        // each returns before the check would run, so this holds on every platform.
        settings.verify = Some("exit 1".into());
        let cap = limits::get().agent.verify_attempts.value;
        assert!(
            failure(&settings, &paths, &cancel, true, false, 0)
                .await
                .is_none(),
            "subagent"
        );
        assert!(
            failure(&settings, &paths, &cancel, false, true, 0)
                .await
                .is_none(),
            "unchanged"
        );
        assert!(
            failure(&settings, &paths, &cancel, true, true, cap)
                .await
                .is_none(),
            "out of attempts"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failing_check_is_handed_back_a_passing_one_lets_it_end() {
        let (_dir, paths, mut settings) = setup();
        let cancel = CancellationToken::new();
        settings.verify = Some("true".into());
        assert!(
            failure(&settings, &paths, &cancel, true, true, 0)
                .await
                .is_none(),
            "a passing check lets the run end"
        );
        settings.verify = Some("echo boom-from-check; exit 1".into());
        let parts = failure(&settings, &paths, &cancel, true, true, 0)
            .await
            .expect("a failing check is handed back");
        let Part::Reminder { text } = &parts[0] else {
            panic!("a reminder");
        };
        assert!(text.contains("boom-from-check"), "{text}");
        assert!(text.contains("echo boom-from-check"), "{text}");
    }
}
