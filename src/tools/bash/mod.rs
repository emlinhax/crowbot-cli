//! The bash tool: runs a command in the user's shell and tells the model what it printed.

pub mod shell;

use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde_json::json;

use shell::Shell;

use super::{Check, Output, Refusal, Spec, Tool, ToolCx, target};
use crate::config::limits;
use crate::config::paths::Paths;
use crate::data;
use crate::io;
use crate::io::proc::{self, Ended, ShellCommand};
use crate::live::jobs::NotStarted;
use crate::live::printed::{Printed, Tail};
use crate::permission;
use crate::permission::bash::split::split;
use crate::permission::bash::workdir;
use crate::permission::gate::Ask;
use crate::text::template::fill;

static SPEC: LazyLock<Spec> = crate::tools::spec!("bash");

static TEXT: LazyLock<Text> = data::load!("tools/bash.toml");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    empty: String,
    no_start: String,
    tail: String,
    full: String,
    stops: String,
    exit_code: String,
    signal: String,
    timed_out: String,
    cancelled: String,
    no_output: String,
    background: String,
    started: String,
    too_many: String,
}

#[derive(Deserialize)]
pub struct Args {
    command: String,
    #[serde(default)]
    timeout: Option<u64>,
    #[serde(default)]
    background: bool,
}

pub struct Bash {
    shell: Shell,
}

impl Bash {
    pub fn new(shell: Shell) -> Self {
        Self { shell }
    }
}

/// What `command`, run from `cwd`, asks for. A shell reader asks as the read tool does of each file
/// it names.
pub fn asks(paths: &Paths, cwd: &Path, command: &str) -> Vec<Ask> {
    let read = |file: &str| {
        let target = target::resolve_from(paths, cwd, file).ok()?;
        Some(target::asks(permission::catalog::READ.name, &target))
    };
    permission::bash::asks(command, cwd, &read)
}

impl Tool for Bash {
    type Args = Args;

    fn spec(&self) -> &Spec {
        &SPEC
    }

    fn check(&self, args: &Self::Args, cx: &ToolCx<'_>) -> Result<Check, Refusal> {
        if args.command.trim().is_empty() {
            return Err(Refusal::InvalidArgs(TEXT.empty.clone()));
        }
        let asks = asks(&cx.app.paths, &cx.cwd, &args.command);
        let mut preview = format!("$ {}", args.command.trim());
        if args.background {
            preview.push_str(&format!("\n{}", TEXT.background));
        }
        Ok(Check::new(asks).with_preview(preview))
    }

    fn run<'a>(
        &'a self,
        args: Self::Args,
        cx: &'a ToolCx<'a>,
    ) -> BoxFuture<'a, Result<Output, String>> {
        Box::pin(async move {
            let Some(program) = &self.shell.program else {
                return Err(self.shell.note.clone());
            };
            let limits = &limits::get().tools;
            let secs = args
                .timeout
                .unwrap_or(limits.bash_timeout_secs.value)
                .clamp(1, limits.bash_max_timeout_secs.value);
            let command = ShellCommand {
                program,
                args: &self.shell.args,
                command: &args.command,
                cwd: &cx.cwd,
                env: &self.shell.env,
                timeout: (!args.background).then(|| Duration::from_secs(secs)),
                drain: limits.bash_drain_ms.ms(),
            };
            if args.background {
                return self.background(&command, cx);
            }
            let mut printed = Printed::new(cx.app.paths.tmp_dir());
            let ended = proc::run(&command, &cx.cancel, &mut |chunk| printed.take(chunk))
                .await
                .map_err(|e| self.no_start(&e))?;
            // A `cd` carries to the next call, so the model need not repeat it.
            let ok = ended == Ended::Exited(Some(0));
            if let Some(next) = next_cwd(&args.command, &cx.cwd, &cx.app.paths.project, ok) {
                cx.shared.set_cwd(next);
            }
            Ok(self.report(&mut printed, ended, secs))
        })
    }
}

impl Bash {
    /// What the model reads: the tail of what was printed and how the command ended.
    fn report(&self, printed: &mut Printed, ended: Ended, secs: u64) -> Output {
        let tail = printed.read();
        let mut content = noted(&tail);
        let (status, failed, code) = match ended {
            Ended::Exited(Some(0)) => (String::new(), false, Some(0)),
            Ended::Exited(Some(code)) => (
                fill(&TEXT.exit_code, &[("code", &code.to_string())]),
                true,
                Some(code),
            ),
            Ended::Exited(None) => (TEXT.signal.clone(), true, None),
            Ended::TimedOut => (
                fill(&TEXT.timed_out, &[("secs", &secs.to_string())]),
                true,
                None,
            ),
            Ended::Cancelled => (TEXT.cancelled.clone(), true, None),
        };
        if !status.is_empty() {
            if !content.is_empty() {
                content.push('\n');
            }
            content.push_str(&status);
        }
        if content.is_empty() {
            content = TEXT.no_output.clone();
        }
        let out = if failed {
            Output::error(content)
        } else {
            Output::ok(content)
        };
        let file = tail.cut.and_then(|cut| cut.file);
        let file = file.map(|path| path.display().to_string());
        out.with_details(json!({"exit_code": code, "full_output": file, "shell": self.shell.name}))
    }

    /// Starts `command` beside the conversation, and says where to find it.
    fn background(&self, command: &ShellCommand<'_>, cx: &ToolCx<'_>) -> Result<Output, String> {
        let printed = Printed::filed(cx.app.paths.tmp_dir());
        let file = printed.file().map(|path| path.display().to_string());
        let started =
            (cx.shared.jobs).command(command.command.trim(), printed, || proc::start(command));
        let job = started.map_err(|why| match why {
            NotStarted::Full => {
                let max = limits::get().jobs.max.value.to_string();
                fill(&TEXT.too_many, &[("max", &max)])
            }
            NotStarted::Failed(e) => self.no_start(&e),
        })?;
        let full = file
            .as_ref()
            .map(|path| fill(&TEXT.full, &[("path", path)]))
            .unwrap_or_default();
        let vars = [("id", job.id.to_string()), ("full", full)];
        let content = fill(
            &TEXT.started,
            &vars.each_ref().map(|(k, v)| (*k, v.as_str())),
        );
        let details = json!({"job": job.id, "full_output": file, "shell": self.shell.name});
        Ok(Output::ok(content).with_details(details))
    }

    fn no_start(&self, error: &std::io::Error) -> String {
        fill(
            &TEXT.no_start,
            &[("shell", &self.shell.name), ("error", &error.to_string())],
        )
    }
}

/// `tail` with a note ahead of it when that is not all there was.
pub(super) fn noted(tail: &Tail) -> String {
    let Some(cut) = &tail.cut else {
        return tail.text.clone();
    };
    let full = cut
        .file
        .as_ref()
        .map(|path| fill(&TEXT.full, &[("path", &path.display().to_string())]))
        .unwrap_or_default();
    let stops = if cut.stopped {
        let bytes = limits::get().tools.bash_spill_max_bytes.value.to_string();
        fill(&TEXT.stops, &[("bytes", &bytes)])
    } else {
        String::new()
    };
    let note = fill(
        &TEXT.tail,
        &[
            ("kept", &cut.kept.to_string()),
            ("total", &cut.total.to_string()),
            ("full", &full),
            ("stops", &stops),
        ],
    );
    format!("{note}\n{}", tail.text)
}

/// Where the command's `cd`s leave the shell, so the next call starts there; `None` when that is
/// where it was. Past a failure, or in a line that may run in a subshell, only those that open it
/// surely ran here.
/// CEILING: read off the text, so a `cd` behind `||` or in a pipe is followed though the shell may
/// not have been. Upgrade: have the shell report where it ended.
fn next_cwd(command: &str, current: &Path, project: &Path, ok: bool) -> Option<PathBuf> {
    let line = split(command);
    let every = ok && !line.complex;
    let mut at = current.to_path_buf();
    for command in &line.commands {
        match workdir::enters(command) {
            // One that is no folder failed, or is not spelled out here; the shell stayed.
            Some(dir) => {
                let dir = io::fs::canonical(&at.join(dir));
                if io::fs::is_dir(&dir) {
                    at = dir;
                }
            }
            None if every => {}
            None => break,
        }
    }
    // Back in the project, it is the project as the model's environment spells it.
    if at == io::fs::canonical(project) {
        at = project.to_path_buf();
    }
    (at != current).then_some(at)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permission::gate::Ask;
    use crate::tools::testing::Project;

    fn asks(project: &Project, command: &str) -> Vec<Ask> {
        project
            .check(
                &Bash::new(shell::resolve(None)),
                &json!({ "command": command }),
            )
            .unwrap()
            .asks
    }

    #[test]
    fn a_cd_moves_the_working_directory_for_the_next_call() {
        let dir = tempfile::tempdir().unwrap();
        let root = io::fs::canonical(dir.path());
        for sub in ["a/b", "my dir"] {
            io::fs::make_dir(&root.join(sub)).unwrap();
        }
        let after = |command: &str, ok| next_cwd(command, &root, &root, ok);
        let to = |sub: &str| Some(root.join(sub));
        assert_eq!(
            after(&format!("cd {}/a && ls", root.display()), true),
            to("a")
        );
        assert_eq!(after("cd a && cd b && make", true), to("a/b"));
        assert_eq!(after("make; cd 'my dir'; ls", true), to("my dir"));
        for stays in ["ls a", "cd nope; ls", "cd -", "cd a; make; cd .."] {
            assert_eq!(after(stays, true), None, "{stays}");
        }
        // What failed may have been the command before the second `cd`.
        assert_eq!(after("cd a && make && cd b", false), to("a"));
        // A subshell's `cd` ends with it.
        assert_eq!(after("cd a && (cd b && make)", true), to("a"));
        assert_eq!(after("(cd a && make)", true), None);
    }

    #[test]
    fn naming_the_project_as_the_directory_asks_nothing_of_its_own() {
        let project = Project::new();
        let dir = project.app.paths.project.display().to_string();
        let found = asks(
            &project,
            &format!("cd '{dir}' && git -C '{dir}' log -3 && cargo test"),
        );
        assert_eq!(found[0].patterns, ["git log -3", "cargo test"]);
        assert!(asks(&project, &format!("cd '{dir}'")).is_empty());
    }

    #[test]
    fn a_shell_that_moved_is_read_from_where_it_is() {
        let project = Project::new();
        let root = project.app.paths.project.clone();
        project.write("sub/a.rs", "");
        project.shared.set_cwd(root.join("sub"));
        let one = |permission: &str, pattern: &str| [Ask::new(permission, pattern)];
        assert_eq!(asks(&project, "cat a.rs"), one("read", "sub/a.rs"));
        assert_eq!(asks(&project, "cat ../b.rs"), one("read", "b.rs"));
        let back = format!("cd {} && cat a.rs", root.display());
        assert_eq!(
            asks(&project, &back)[0].patterns.last().unwrap(),
            "cat a.rs",
            "the project is elsewhere from here, so a.rs is not sub/a.rs"
        );
        assert_eq!(next_cwd(&back, &root.join("sub"), &root, true), Some(root));
    }

    #[test]
    fn a_reader_asks_as_a_read_of_each_file_it_names() {
        let project = Project::new();
        assert_eq!(
            asks(&project, "grep -n exactly_n more.py | head -5"),
            [Ask::new("read", "more.py")]
        );
        assert_eq!(
            asks(&project, "cat .env && cargo test"),
            [Ask::new("read", ".env"), Ask::new("bash", "cargo test")]
        );
        let outside = asks(&project, "cat /etc/hosts");
        assert_eq!(outside[0].permission, "read");
        assert_eq!(outside[1].permission, "external_directory");
        assert_eq!(
            asks(&project, "cd src && cat a.rs")[0].patterns,
            ["cd src", "cat a.rs"],
            "past a cd, a.rs is not the project's"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_flood_of_output_is_held_in_bounds_and_spilled_whole() {
        let project = Project::new();
        let bash = Bash::new(shell::resolve(None));
        let out = project.run(&bash, json!({"command": "seq 1 200000"})).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("of 200000 lines"), "{}", out.content);
        assert!(out.content.ends_with("200000"), "{}", out.content);
        let spill = out.details.as_ref().unwrap()["full_output"]
            .as_str()
            .unwrap()
            .to_owned();
        let spilled = crate::io::fs::read_string(std::path::Path::new(&spill))
            .unwrap()
            .unwrap();
        assert_eq!(spilled.lines().count(), 200_000);
        assert!(out.content.len() <= limits::get().tools.max_bytes.value + 200);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_cut_that_stayed_in_memory_saves_the_raw_output_as_a_spill_does() {
        let project = Project::new();
        let bash = Bash::new(shell::resolve(None));
        let lines = limits::get().tools.max_lines.value + 10;
        let command = format!("printf '\\033[31mred\\033[0m\\n'; seq 1 {lines}");
        let out = project.run(&bash, json!({ "command": command })).await;
        assert!(!out.content.contains('\x1b'), "{}", out.content);
        let file = out.details.as_ref().unwrap()["full_output"]
            .as_str()
            .unwrap()
            .to_owned();
        let saved = crate::io::fs::read_string(Path::new(&file))
            .unwrap()
            .unwrap();
        assert!(saved.starts_with("\x1b[31mred\x1b[0m\n"), "{saved:?}");
    }

    #[tokio::test]
    async fn runs_in_the_project_and_reports_failures() {
        let project = Project::new();
        project.write("marker.txt", "here");
        let bash = Bash::new(shell::resolve(None));
        let ok = project.run(&bash, json!({"command": "ls"})).await;
        assert!(ok.content.contains("marker.txt"), "{}", ok.content);
        let bad = project.run(&bash, json!({"command": "exit 7"})).await;
        assert!(bad.is_error);
        assert!(bad.content.contains("exit code 7"), "{}", bad.content);
    }
}
