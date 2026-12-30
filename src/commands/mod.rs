//! Commands: `crowbot <name>` on the command line, `/name` inside a session. One spec per
//! command, one line in `COMMANDS`; where each works is data (`scope` in its spec).

pub mod account;
mod archive;
mod battery;
mod benchmark;
mod budget;
mod checkpoint;
mod compact;
mod doctor;
mod effort;
mod fixed;
pub mod forums;
mod help;
mod insights;
mod install;
mod jobs;
mod keytest;
pub mod login;
mod logout;
pub(crate) mod memory;
mod mode;
pub mod models;
mod presets;
pub mod signup;
mod spec;
mod stats;
mod status;
pub(crate) mod tasks;
mod trust;
mod uninstall;
mod update;
mod verify;

use futures_util::future::BoxFuture;

pub use checkpoint::CheckpointAction;
pub(crate) use spec::spec;
pub use spec::{Scope, Spec, elsewhere};

use crate::app::App;

pub struct Ctx<'a> {
    pub app: &'a App,
    pub scope: Scope,
    /// What a running session reports about itself; `None` on the command line.
    pub session: Option<Session>,
}

pub struct Session {
    pub budget: crate::live::budget::Counts,
    pub jobs: std::sync::Arc<crate::live::jobs::Jobs>,
    pub agents: std::sync::Arc<crate::live::agents::Agents>,
    pub model: String,
    /// The preset's file, when the session runs on one.
    pub preset: Option<std::path::PathBuf>,
    /// The effort each request carries: none for a model that does not reason.
    pub effort: Option<String>,
    pub mode: String,
    /// Share of the context window the last request used.
    pub context_pct: Option<u64>,
    pub cost_micros: u64,
    /// Where the conversation is saved, from its first message on.
    pub file: String,
    /// Why /undo cannot put files back; `None` when it can.
    pub snapshots_off: Option<String>,
    /// Each MCP server config.toml names, and how it stands.
    pub mcp: Vec<crate::mcp::Standing>,
}

impl Ctx<'_> {
    /// A fresh TUI conversation must not fall back to another session's history.
    fn saved_session(&self) -> anyhow::Result<Option<crate::session::transcript::Transcript>> {
        let file = match &self.session {
            Some(session) => Some(std::path::PathBuf::from(&session.file)),
            None => crate::session::list::latest(&self.app.paths),
        };
        file.filter(|p| crate::io::fs::exists(p))
            .map(|file| crate::session::transcript::Transcript::open(&file).map(|(t, _)| t))
            .transpose()
    }

    /// The error for arguments `spec` does not take, with its usage as it is typed here.
    pub fn usage(&self, spec: &Spec) -> anyhow::Error {
        anyhow::anyhow!("usage: {}", self.scope.invoke(&spec.usage))
    }

    /// For a command that takes no arguments: stray words are an error, never dropped.
    pub fn no_args(&self, spec: &Spec, args: &[String]) -> anyhow::Result<()> {
        if args.is_empty() {
            Ok(())
        } else {
            Err(self.usage(spec))
        }
    }
}

/// What a command asks the session to do beyond showing its text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    Quit,
    /// Switch to the next mode, as Shift+Tab does.
    CycleMode,
    SetMode(String),
    /// Open the session's login card, at its check step when a number was given.
    Login {
        number: Option<String>,
    },
    /// Start a fresh conversation with a new session file.
    NewConversation,
    ReloadPrompt,
    Checkpoint(CheckpointAction),
    ContinueTasks,
    /// Open the session's picker of this project's earlier sessions.
    Resume,
    /// Take back the last prompt and what followed it.
    Undo,
    /// `Undo`, then send the prompt again.
    Retry,
    /// Summarise earlier turns, keeping `focus` in mind.
    Compact {
        focus: Option<String>,
    },
    /// Ask for this reasoning effort from the next turn on.
    SetEffort(String),
    /// Put the model's last reply on the clipboard.
    CopyLastReply,
    /// Send this to the model as the user's next message (the transcript shows the command).
    Send(String),
    /// Open the session's model picker, after fetching a fresh list when asked.
    PickModel {
        refresh: bool,
    },
    /// Open the session's picker of presets alone, with their rules.
    PickPreset,
    /// Write a new preset to edit, named this or the first free `new`.
    NewPreset {
        name: Option<String>,
    },
    /// Open the session's account card.
    Account,
    /// Open the session's signup card; `force` skips asking about a stored key.
    Signup {
        force: bool,
    },
    /// Open the forums card; at the login of the forum with this base URL, if given.
    Forums {
        login: Option<String>,
    },
}

/// Markdown to show, and effects for the session to apply.
#[derive(Debug, Default)]
pub struct Outcome {
    pub text: String,
    pub effects: Vec<Effect>,
}

impl From<String> for Outcome {
    fn from(text: String) -> Self {
        Self {
            text,
            effects: Vec::new(),
        }
    }
}

impl From<&str> for Outcome {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}

impl From<Effect> for Outcome {
    fn from(effect: Effect) -> Self {
        Self {
            text: String::new(),
            effects: vec![effect],
        }
    }
}

pub trait Command: Sync {
    fn spec(&self) -> &Spec;
    fn run<'a>(
        &'a self,
        cx: &'a Ctx<'a>,
        args: &'a [String],
    ) -> BoxFuture<'a, anyhow::Result<Outcome>>;
}

pub static COMMANDS: &[&dyn Command] = &[
    &help::Help,
    &login::Login,
    &logout::Logout,
    &signup::Signup,
    &status::Status,
    &stats::Stats,
    &benchmark::Benchmark,
    &budget::Budget,
    &memory::Memory,
    &jobs::Jobs,
    &archive::Archive,
    &verify::Verify,
    &insights::DASHBOARD,
    &insights::CONTEXT,
    &insights::CACHE,
    &insights::REVIEW,
    &insights::DIFF,
    &insights::HISTORY,
    &insights::EXPORT,
    &insights::AGENTS,
    &insights::MCP,
    &insights::PERMISSIONS,
    &insights::SETTINGS,
    &tasks::Tasks,
    &trust::Trust,
    &checkpoint::Checkpoint,
    &doctor::Doctor,
    &account::Account,
    &update::Update,
    &install::Install,
    &uninstall::Uninstall,
    &models::Models,
    &presets::Presets,
    &forums::Forums,
    &mode::Mode,
    &effort::Effort,
    &fixed::COPY,
    &fixed::INIT,
    &fixed::NEW,
    &fixed::RESUME,
    &fixed::UNDO,
    &fixed::RETRY,
    &compact::Compact,
    &fixed::QUIT,
    &keytest::KeyTest,
    &battery::Battery,
];

/// A command by name or alias, if it exists at all (whatever its scope).
pub fn find(name: &str) -> Option<&'static dyn Command> {
    COMMANDS
        .iter()
        .copied()
        .find(|c| c.spec().names().any(|n| n == name))
}

pub enum Missing {
    Unknown,
    /// It exists, but not in the scope asked about.
    Elsewhere(&'static Spec),
}

/// The command `name` names in `scope`; one that only works elsewhere says so.
pub fn lookup(name: &str, scope: Scope) -> Result<&'static dyn Command, Missing> {
    let command = find(name).ok_or(Missing::Unknown)?;
    if command.spec().scope.contains(&scope) {
        Ok(command)
    } else {
        Err(Missing::Elsewhere(command.spec()))
    }
}

/// A typed command line, `name args…`, as its name and arguments; `None` when it is blank.
pub fn split(line: &str) -> Option<(String, Vec<String>)> {
    let mut words = line.split_whitespace().map(str::to_owned);
    let name = words.next()?;
    Some((name, words.collect()))
}

/// A typed command line, `name args…`, with its secret values replaced by hints.
pub fn redact_line(line: &str) -> String {
    match split(line) {
        Some((name, args)) if name == "permissions" && !args.is_empty() => {
            format!("{name} {}", crate::config::trust::mask())
        }
        Some((name, args)) if name == "memory" && args.first().is_some_and(|a| a == "add") => {
            format!("{name} add {}", crate::config::trust::mask())
        }
        Some((name, args)) if !args.is_empty() => match find(&name) {
            Some(command) => format!("{name} {}", command.spec().redact(&args)),
            None => line.trim().to_owned(),
        },
        _ => line.trim().to_owned(),
    }
}

/// The specs of the commands `scope` offers and lists (hidden ones still run when typed).
pub fn listed(scope: Scope) -> impl Iterator<Item = &'static Spec> {
    COMMANDS
        .iter()
        .map(|c| c.spec())
        .filter(move |s| s.scope.contains(&scope) && !s.hidden)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_from_another_scope_says_where_it_works() {
        assert!(lookup("help", Scope::Session).is_ok());
        assert!(matches!(
            lookup("nope", Scope::Session),
            Err(Missing::Unknown)
        ));
        let Err(Missing::Elsewhere(spec)) = lookup("update", Scope::Session) else {
            panic!("update works in the session");
        };
        assert_eq!(
            elsewhere(spec, Scope::Session),
            "`/update` only works as `crowbot update`."
        );
    }

    #[tokio::test]
    async fn stray_arguments_are_refused_with_the_usage_typed_for_the_scope() {
        let dir = tempfile::tempdir().unwrap();
        let app = App::for_tests(dir.path());
        let words = |s: &str| s.split(' ').map(str::to_owned).collect::<Vec<_>>();
        for (scope, name, args, usage) in [
            (
                Scope::Cli,
                "help",
                "me fix the build",
                "usage: crowbot help",
            ),
            (Scope::Session, "quit", "now", "usage: /quit"),
            (
                Scope::Session,
                "mode",
                "plan auto",
                "usage: /mode [manual|plan|auto]",
            ),
            (Scope::Cli, "logout", "please", "usage: crowbot logout"),
        ] {
            let cx = Ctx {
                app: &app,
                scope,
                session: None,
            };
            let command = lookup(name, scope).ok().unwrap();
            let err = command.run(&cx, &words(args)).await.expect_err(name);
            assert_eq!(err.to_string(), usage);
        }
    }

    #[test]
    fn secret_values_are_shown_only_as_a_hint() {
        let words = |s: &str| s.split(' ').map(str::to_owned).collect::<Vec<_>>();
        let login = find("login").unwrap().spec();
        assert_eq!(login.redact(&words("--key 1234 5678")), "--key …5678");
        assert_eq!(login.redact(&words("--key=12345678")), "--key=…5678");
        assert_eq!(login.redact(&words("--status")), "--status");
        assert_eq!(
            redact_line("login --key 1234 5678 9012 3456"),
            "login --key …3456"
        );
        assert_eq!(redact_line("models --refresh"), "models --refresh");
        assert!(!redact_line("permissions bash echo private-marker").contains("private-marker"));
    }

    #[test]
    fn an_alias_finds_its_command() {
        assert_eq!(find("clear").unwrap().spec().name, "new");
        assert_eq!(find("exit").unwrap().spec().name, "quit");
        assert!(lookup("clear", Scope::Session).is_ok());
    }

    #[test]
    fn specs_parse_with_unique_names_and_a_scope() {
        let mut names: Vec<&str> = COMMANDS.iter().flat_map(|c| c.spec().names()).collect();
        let count = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), count, "duplicate command names");
        for command in COMMANDS {
            let spec = command.spec();
            assert!(!spec.summary.is_empty(), "{} has no summary", spec.name);
            assert!(!spec.scope.is_empty(), "{} works nowhere", spec.name);
            assert!(
                spec.usage.starts_with(&spec.name),
                "{} usage must start with its name",
                spec.name
            );
        }
    }
}
