//! The `zword` tool: one question about a binary, put to zword. It is offered only where zword is
//! installed, since its schema is long. Its commands and their options are data/tools/zword.toml.

mod store;

use std::collections::BTreeMap;
use std::sync::LazyLock;
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Check, Output, Refusal, Spec, Tool, ToolCx, target};
use crate::config::limits;
use crate::data;
use crate::io::proc::{self, Captured, Program};
use crate::permission::catalog;
use crate::permission::gate::Ask;
use crate::text::template::fill;
use crate::text::truncate::{self, Keep};

const PROGRAM: &str = "zword";

static DATA: LazyLock<Data> = data::load!("tools/zword.toml");

static SPEC: LazyLock<Spec> = LazyLock::new(|| {
    let commands: Vec<String> = DATA.commands.iter().map(|(n, c)| c.line(n)).collect();
    let mut properties = json!({
        "command": {"type": "string", "enum": names(DATA.commands.keys())},
        "target": {"type": "string"},
        "value": {"type": "string"},
    });
    for (name, option) in &DATA.options {
        properties[name] = option.clone();
    }
    Spec {
        name: PROGRAM.to_owned(),
        description: fill(
            data::raw!("tools/zword.md"),
            &[("commands", &commands.join("\n"))],
        ),
        parameters: json!({
            "type": "object",
            "properties": properties,
            "required": ["command", "target"],
        }),
    }
});

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Data {
    text: Text,
    /// Each option's schema.
    options: BTreeMap<String, Value>,
    commands: BTreeMap<String, Command>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    unknown_command: String,
    unknown_option: String,
    failed: String,
    too_long: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Command {
    about: String,
    value: Option<String>,
    options: Vec<String>,
    /// Whether it works on zword's store of analysed files.
    #[serde(default = "yes")]
    store: bool,
}

fn yes() -> bool {
    true
}

impl Command {
    /// The command as the tool's description lists it.
    fn line(&self, name: &str) -> String {
        let value = self.value.as_ref().map(|v| format!(" `value`: {v}."));
        format!(
            "- `{name}`: {}.{} Options: {}.",
            self.about,
            value.unwrap_or_default(),
            self.options.join(", ")
        )
    }
}

#[derive(Deserialize)]
pub struct Args {
    command: String,
    target: String,
    #[serde(default)]
    value: Option<String>,
    #[serde(flatten)]
    options: BTreeMap<String, Value>,
}

impl Args {
    /// The options the model set; one passed as null, false or empty is one left out.
    fn set(&self) -> impl Iterator<Item = (&String, &Value)> {
        let unset = [json!(null), json!(false), json!(""), json!([])];
        self.options.iter().filter(move |(_, v)| !unset.contains(v))
    }
}

pub struct Zword;

fn names<'a>(names: impl Iterator<Item = &'a String>) -> Vec<&'a str> {
    names.map(String::as_str).collect()
}

/// The command, once each option set is one it takes: another could name a file the call never
/// asked for.
fn command(args: &Args) -> Result<&'static Command, Refusal> {
    let name = args.command.as_str();
    let Some(command) = DATA.commands.get(name) else {
        let commands = names(DATA.commands.keys()).join(", ");
        let vars = [("command", name), ("commands", &commands)];
        return Err(Refusal::InvalidArgs(fill(
            &DATA.text.unknown_command,
            &vars,
        )));
    };
    match args
        .set()
        .find(|(option, _)| !command.options.contains(option))
    {
        None => Ok(command),
        Some((option, _)) => {
            let options = command.options.join(", ");
            let vars = [("command", name), ("option", option), ("options", &options)];
            Err(Refusal::Refused(fill(&DATA.text.unknown_option, &vars)))
        }
    }
}

/// The id zword gives a file it holds: the file's SHA-256.
fn is_id(target: &str) -> bool {
    target.len() == 64 && target.bytes().all(|b| b.is_ascii_hexdigit())
}

/// zword's command line. Options are joined to their values and end at `--`, so nothing the model
/// wrote as a value is read as an option.
fn argv(args: &Args, target: &str, store: Option<&str>) -> Vec<String> {
    let mut argv = vec![args.command.clone()];
    argv.extend(store.map(|dir| format!("--store={dir}")));
    for (name, value) in args.set() {
        let flag = format!("--{}", name.replace('_', "-"));
        let with = |value: &Value| match value {
            Value::String(text) => format!("{flag}={text}"),
            other => format!("{flag}={other}"),
        };
        match value {
            Value::Bool(_) => argv.push(flag),
            Value::Array(items) => argv.extend(items.iter().map(with)),
            one => argv.push(with(one)),
        }
    }
    argv.extend(["--".to_owned(), target.to_owned()]);
    argv.extend(args.value.clone().filter(|v| !v.is_empty()));
    argv
}

/// What zword said, or why there is no answer. It explains itself on stdout, and on stderr when it
/// refuses its command line.
fn answer(ended: &Captured) -> Result<String, String> {
    let said = String::from_utf8_lossy(match ended.stdout.is_empty() {
        true => &ended.stderr,
        false => &ended.stdout,
    });
    if !ended.ok() {
        return Err(Output::head(said.trim()).content);
    }
    // Half a JSON document is worse than none, and zword pages its answers itself.
    let limits = &limits::get().tools;
    let (lines, bytes) = (limits.max_lines.value, limits.max_bytes.value);
    match truncate::cut(&said, Keep::Head, lines, bytes).truncated() {
        true => Err(fill(
            &DATA.text.too_long,
            &[("bytes", &said.len().to_string())],
        )),
        false => Ok(said.into_owned()),
    }
}

impl Tool for Zword {
    type Args = Args;

    fn spec(&self) -> &Spec {
        &SPEC
    }

    fn needs(&self) -> Option<&'static str> {
        Some(PROGRAM)
    }

    fn check(&self, args: &Args, cx: &ToolCx<'_>) -> Result<Check, Refusal> {
        command(args)?;
        if is_id(&args.target) {
            let asks = vec![Ask::new(catalog::READ.name, args.target.clone())];
            return Ok(Check::new(asks));
        }
        let target = target::resolve(&cx.app.paths, &args.target)?;
        Ok(Check::new(target::asks(catalog::READ.name, &target)))
    }

    fn run<'a>(&'a self, args: Args, cx: &'a ToolCx<'a>) -> BoxFuture<'a, Result<Output, String>> {
        Box::pin(async move {
            let command = command(&args).map_err(|e| e.to_string())?;
            let paths = &cx.app.paths;
            let target = match is_id(&args.target) {
                true => args.target.clone(),
                false => {
                    let target = target::resolve(paths, &args.target)?;
                    target.path.to_string_lossy().into_owned()
                }
            };
            let fail = |error: &str| {
                let vars = [("command", args.command.as_str()), ("target", &args.target)];
                fill(&DATA.text.failed, &[vars[0], vars[1], ("error", error)])
            };
            let kept = paths.zword_store();
            let store = command.store.then(|| kept.to_string_lossy());
            let limits = &limits::get().tools;
            let ended = proc::exec(&Program {
                program: &proc::which(PROGRAM).unwrap_or_else(|| PROGRAM.into()),
                args: &argv(&args, &target, store.as_deref()),
                cwd: &paths.project,
                env: &[],
                unset: &[],
                timeout: Duration::from_secs(limits.zword_timeout_secs.value),
            })
            .await;
            store::trim(&kept, limits.zword_store_bytes.value);
            let ended = ended.map_err(|e| fail(&e.to_string()))?;
            answer(&ended).map(Output::ok).map_err(|e| fail(&e))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::testing::Project;

    fn args(args: Value) -> Args {
        serde_json::from_value(args).unwrap()
    }

    #[test]
    fn every_option_is_one_a_command_takes_and_the_other_way_round() {
        let taken: Vec<&String> = (DATA.commands.values().flat_map(|c| &c.options)).collect();
        for option in DATA.options.keys() {
            assert!(taken.contains(&option), "no command takes {option}");
        }
        for option in taken {
            assert!(DATA.options.contains_key(option), "{option} has no schema");
        }
    }

    #[test]
    fn a_command_takes_only_its_own_options() {
        let project = Project::new();
        project.write("a.exe", "MZ");
        let said = |args: Value| match project.check(&Zword, &args) {
            Ok(_) => String::new(),
            Err(refusal) => refusal.to_string(),
        };
        let xrefs = |option: &str, value: Value| {
            said(json!({"command": "xrefs", "target": "a.exe", "value": "main", option: value}))
        };
        assert_eq!(xrefs("limit", json!(5)), "");
        assert_eq!(xrefs("entry", json!(false)), "");
        assert!(xrefs("entry", json!(true)).contains("does not take `entry`"));
        assert!(xrefs("store", json!("/etc")).contains("does not take `store`"));
        let write = said(json!({"command": "sweep-export", "target": "a.exe"}));
        assert!(write.contains("no command `sweep-export`"), "{write}");
    }

    #[test]
    fn a_value_is_never_read_as_an_option() {
        let decompile = args(json!({"command": "decompile", "target": "a.exe",
            "value": "--store=/etc", "max_bytes": 900, "text": true, "kext": null}));
        assert_eq!(
            argv(&decompile, "/p/a.exe", Some("/s")),
            [
                "decompile",
                "--store=/s",
                "--max-bytes=900",
                "--text",
                "--",
                "/p/a.exe",
                "--store=/etc"
            ]
        );
        let emulate = args(
            json!({"command": "emulate", "target": "a.exe", "value": "f",
            "arg": ["1", "--trace"]}),
        );
        assert_eq!(
            argv(&emulate, "/p/a.exe", None),
            ["emulate", "--arg=1", "--arg=--trace", "--", "/p/a.exe", "f"]
        );
    }

    #[test]
    fn an_answer_is_whole_and_a_failure_is_what_zword_said() {
        let ended = |code: i32, stdout: &str, stderr: &str| {
            answer(&Captured {
                code: Some(code),
                stdout: stdout.into(),
                stderr: stderr.into(),
            })
        };
        let not_found = r#"{"status":"not_found"}"#;
        assert_eq!(ended(0, not_found, "slow disk").unwrap(), not_found);
        let failed = r#"{"status":"failed","message":"not a binary"}"#;
        assert_eq!(ended(1, failed, "").unwrap_err(), failed);
        assert_eq!(
            ended(2, "", "error: no such\n").unwrap_err(),
            "error: no such"
        );
        let long = "x".repeat(limits::get().tools.max_bytes.value + 1);
        assert!(ended(0, &long, "").unwrap_err().contains("`limit`"));
    }
}
