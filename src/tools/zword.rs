//! The zword tool: runs one zword analysis (decompile, find, xrefs, search, emulate...) on a binary
//! through the zword CLI. zword is a separate program; when it is not installed the model is told
//! how to get it. The commands and their options are data (`data/tools/zword.toml`).

use std::collections::BTreeMap;
use std::sync::LazyLock;

use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Check, Output, Refusal, Spec, Tool, ToolCx, target};
use crate::config::limits;
use crate::data;
use crate::io::fs;
use crate::io::proc::{self, Program};
use crate::permission::catalog;
use crate::permission::gate::Ask;
use crate::text::template::fill;

static CATALOG: LazyLock<Catalog> = data::load!("tools/zword.toml");

static SPEC: LazyLock<Spec> = LazyLock::new(|| {
    let commands = command_lines();
    let description = fill(data::raw!("tools/zword.md"), &[("commands", &commands)]);
    Spec::load("zword", &description, &schema().to_string())
});

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    text: Text,
    flag: BTreeMap<String, Flag>,
    command: Vec<Command>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    no_zword: String,
    failed: String,
    no_output: String,
    too_large: String,
    partial: String,
    unknown_command: String,
    needs_value: String,
    takes_no_value: String,
    unknown_flag: String,
    bad_flag: String,
    bad_choice: String,
    needs_flag: String,
    expected_bool: String,
    expected_text: String,
    expected_number: String,
    expected_choice: String,
    expected_repeat: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Flag {
    cli: String,
    kind: Kind,
    #[serde(default)]
    choices: Vec<String>,
    description: String,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Bool,
    Text,
    Uint,
    Choice,
    Repeat,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Command {
    id: String,
    cli: String,
    description: String,
    #[serde(default)]
    value: Option<ValueSpec>,
    #[serde(default)]
    flags: Vec<String>,
    #[serde(default)]
    required_flags: Vec<String>,
    #[serde(default = "on")]
    store: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ValueSpec {
    name: String,
    description: String,
    #[serde(default)]
    required: bool,
}

fn on() -> bool {
    true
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

pub struct Zword;

impl Tool for Zword {
    type Args = Args;

    fn spec(&self) -> &Spec {
        &SPEC
    }

    fn check(&self, args: &Args, cx: &ToolCx<'_>) -> Result<Check, Refusal> {
        let command = find_command(&args.command)?;
        check_value(command, args)?;
        check_options(command, args)?;
        let (asks, shown) = if is_binary_id(&args.target) {
            (
                vec![Ask::new(catalog::READ.name, args.target.clone())],
                args.target.clone(),
            )
        } else {
            let target = target::resolve(&cx.app.paths, &args.target)?;
            let shown = target.shown.clone();
            (target::asks(catalog::READ.name, &target), shown)
        };
        Ok(Check::new(asks).with_preview(format!("zword {} · {shown}", command.cli)))
    }

    fn run<'a>(
        &'a self,
        args: Self::Args,
        cx: &'a ToolCx<'a>,
    ) -> BoxFuture<'a, Result<Output, String>> {
        Box::pin(async move {
            let command = find_command(&args.command).map_err(|r| r.to_string())?;
            let Some(zword) = proc::which("zword") else {
                return Ok(Output::error(CATALOG.text.no_zword.clone()));
            };
            let (target_arg, shown) = if is_binary_id(&args.target) {
                (args.target.clone(), args.target.clone())
            } else {
                let target = target::resolve(&cx.app.paths, &args.target)?;
                (
                    target.path.to_string_lossy().into_owned(),
                    target.shown.clone(),
                )
            };
            let mut argv = vec![command.cli.clone()];
            for (name, value) in &args.options {
                if let Some(flag) = CATALOG.flag.get(name) {
                    push_flag(&mut argv, flag, value);
                }
            }
            if command.store {
                let store = cx.app.paths.zword_store();
                if let Some(parent) = store.parent() {
                    let _ = fs::make_dir(parent);
                }
                argv.push("--store".to_owned());
                argv.push(store.to_string_lossy().into_owned());
            }
            argv.push(target_arg);
            if let Some(value) = args.value.as_deref().filter(|v| !v.trim().is_empty()) {
                argv.push(value.to_owned());
            }
            let fail = |error: &str| {
                fill(
                    &CATALOG.text.failed,
                    &[
                        ("command", &args.command),
                        ("target", &shown),
                        ("error", error),
                    ],
                )
            };
            let captured = proc::capture(
                &Program {
                    program: &zword,
                    args: &argv,
                    cwd: &cx.app.paths.project,
                    env: &[],
                    unset: &[],
                    timeout: limits::get().tools.zword_timeout_secs.secs(),
                },
                limits::get().tools.capture_bytes.value,
            )
            .await
            .map_err(|e| fail(&e.to_string()))?;
            if !captured.ok() {
                let stderr = captured.diagnostic();
                let why = stderr.split("\nUsage:").next().unwrap_or(&stderr).trim();
                return Ok(Output::error(fail(if why.is_empty() {
                    "it exited with an error"
                } else {
                    why
                })));
            }
            let out = String::from_utf8_lossy(&captured.stdout);
            if !captured.stdout_cut() && out.trim().is_empty() {
                return Ok(Output::error(fill(
                    &CATALOG.text.no_output,
                    &[("target", &shown)],
                )));
            }
            let json = !args
                .options
                .get("text")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(
                analysis_output(&out, captured.stdout_cut(), captured.stdout_bytes, json)
                    .with_details(json!({"command": command.id})),
            )
        })
    }
}

/// Decompile uses the same two formats. Unlike source text, a JSON document cannot be
/// shortened with a line cut, even when the capture itself was complete.
pub(super) fn analysis_output(text: &str, partial: bool, total: usize, json: bool) -> Output {
    let limits = &limits::get().tools;
    if json {
        let text = text.trim_end();
        if partial
            || text.len() > limits.max_bytes.value
            || text.lines().count() > limits.max_lines.value
        {
            return Output::error(fill(
                &CATALOG.text.too_large,
                &[("total", &total.to_string())],
            ));
        }
        return Output::ok(text);
    }
    if !partial {
        return Output::head(text);
    }
    // A count of lines in the captured prefix is not the size of the full answer.
    let cut = crate::text::truncate::cut(
        text,
        crate::text::truncate::Keep::Head,
        limits.max_lines.value,
        limits.max_bytes.value,
    );
    let note = fill(&CATALOG.text.partial, &[("total", &total.to_string())]);
    Output::ok(format!("{}\n\n{note}", cut.text))
}

/// A 64-digit hexadecimal binary id, which names an imported input in zword's store.
fn is_binary_id(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

fn find_command(id: &str) -> Result<&'static Command, Refusal> {
    CATALOG.command.iter().find(|c| c.id == id).ok_or_else(|| {
        let names: Vec<&str> = CATALOG.command.iter().map(|c| c.id.as_str()).collect();
        Refusal::InvalidArgs(fill(
            &CATALOG.text.unknown_command,
            &[("command", id), ("commands", &names.join(", "))],
        ))
    })
}

fn check_value(command: &Command, args: &Args) -> Result<(), Refusal> {
    let value = args.value.as_deref().filter(|v| !v.trim().is_empty());
    match (&command.value, value) {
        (None, Some(_)) => Err(Refusal::InvalidArgs(fill(
            &CATALOG.text.takes_no_value,
            &[("command", &command.id)],
        ))),
        (Some(spec), None) if spec.required => Err(Refusal::InvalidArgs(fill(
            &CATALOG.text.needs_value,
            &[("command", &command.id), ("value", &spec.name)],
        ))),
        _ => Ok(()),
    }
}

fn check_options(command: &Command, args: &Args) -> Result<(), Refusal> {
    for (name, value) in &args.options {
        let Some(flag) = CATALOG.flag.get(name) else {
            return Err(Refusal::InvalidArgs(fill(
                &CATALOG.text.unknown_flag,
                &[("command", &command.id), ("flag", name)],
            )));
        };
        check_flag(name, flag, value)?;
    }
    for required in &command.required_flags {
        if !args.options.contains_key(required) {
            return Err(Refusal::InvalidArgs(fill(
                &CATALOG.text.needs_flag,
                &[("command", &command.id), ("flag", required)],
            )));
        }
    }
    Ok(())
}

fn check_flag(name: &str, flag: &Flag, value: &Value) -> Result<(), Refusal> {
    let ok = match flag.kind {
        Kind::Bool => value.is_boolean(),
        Kind::Text => value.is_string(),
        Kind::Uint => value.as_u64().is_some(),
        Kind::Choice => match value.as_str() {
            Some(text) if flag.choices.iter().any(|c| c == text) => return Ok(()),
            Some(_) => {
                return Err(Refusal::InvalidArgs(fill(
                    &CATALOG.text.bad_choice,
                    &[("flag", name), ("choices", &flag.choices.join(", "))],
                )));
            }
            None => false,
        },
        Kind::Repeat => value
            .as_array()
            .is_some_and(|items| items.iter().all(Value::is_string)),
    };
    if ok {
        Ok(())
    } else {
        Err(Refusal::InvalidArgs(fill(
            &CATALOG.text.bad_flag,
            &[("flag", name), ("expected", expected(flag.kind))],
        )))
    }
}

fn expected(kind: Kind) -> &'static str {
    match kind {
        Kind::Bool => &CATALOG.text.expected_bool,
        Kind::Text => &CATALOG.text.expected_text,
        Kind::Uint => &CATALOG.text.expected_number,
        Kind::Choice => &CATALOG.text.expected_choice,
        Kind::Repeat => &CATALOG.text.expected_repeat,
    }
}

fn push_flag(argv: &mut Vec<String>, flag: &Flag, value: &Value) {
    match flag.kind {
        Kind::Bool => {
            if value.as_bool() == Some(true) {
                argv.push(flag.cli.clone());
            }
        }
        Kind::Text | Kind::Choice => {
            if let Some(text) = value.as_str() {
                argv.push(flag.cli.clone());
                argv.push(text.to_owned());
            }
        }
        Kind::Uint => {
            if let Some(number) = value.as_u64() {
                argv.push(flag.cli.clone());
                argv.push(number.to_string());
            }
        }
        Kind::Repeat => {
            if let Some(items) = value.as_array() {
                for item in items {
                    if let Some(text) = item.as_str() {
                        argv.push(flag.cli.clone());
                        argv.push(text.to_owned());
                    }
                }
            }
        }
    }
}

fn command_lines() -> String {
    CATALOG
        .command
        .iter()
        .map(|command| {
            let mut line = format!("- `{}`", command.id);
            if let Some(value) = &command.value {
                if value.required {
                    line.push_str(&format!(" <{}>", value.name));
                } else {
                    line.push_str(&format!(" [{}]", value.name));
                }
            }
            line.push_str(": ");
            line.push_str(&command.description);
            if let Some(value) = &command.value {
                line.push_str(&format!(
                    " {} `{}`: {}",
                    if value.required {
                        "Required value"
                    } else {
                        "Optional value"
                    },
                    value.name,
                    value.description
                ));
            }
            if !command.flags.is_empty() {
                line.push_str(&format!(" Options: {}.", command.flags.join(", ")));
            }
            if !command.required_flags.is_empty() {
                line.push_str(&format!(" Needs: {}.", command.required_flags.join(", ")));
            }
            line
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn schema() -> Value {
    let mut properties = serde_json::Map::new();
    let ids: Vec<&str> = CATALOG.command.iter().map(|c| c.id.as_str()).collect();
    properties.insert(
        "command".into(),
        json!({"type": "string", "enum": ids, "description": "The zword operation to run"}),
    );
    properties.insert(
        "target".into(),
        json!({"type": "string", "description": "Path to a binary, or the 64-hex binary_id a previous zword call returned"}),
    );
    properties.insert(
        "value".into(),
        json!({"type": "string", "description": "The name, 0x address, text, pattern or number the command takes, when it takes one"}),
    );
    for (name, flag) in &CATALOG.flag {
        let mut property = serde_json::Map::new();
        let kind = match flag.kind {
            Kind::Bool => "boolean",
            Kind::Text => "string",
            Kind::Uint => "integer",
            Kind::Choice => "string",
            Kind::Repeat => "array",
        };
        property.insert("type".into(), json!(kind));
        if flag.kind == Kind::Repeat {
            property.insert("items".into(), json!({"type": "string"}));
        }
        if flag.kind == Kind::Choice {
            property.insert("enum".into(), json!(flag.choices));
        }
        property.insert("description".into(), json!(flag.description));
        properties.insert(name.clone(), Value::Object(property));
    }
    json!({
        "type": "object",
        "properties": properties,
        "required": ["command", "target"],
        "additionalProperties": false
    })
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use super::*;
    use crate::tools::testing::Project;

    /// True only for a real zword: `zword --version` starts with its name.
    async fn real_zword() -> bool {
        let Some(zword) = proc::which("zword") else {
            return false;
        };
        let out = proc::exec(&Program {
            program: &zword,
            args: &["--version".to_owned()],
            cwd: Path::new("."),
            env: &[],
            unset: &[],
            timeout: Duration::from_secs(10),
        })
        .await;
        matches!(out, Ok(c) if c.ok() && String::from_utf8_lossy(&c.stdout).starts_with("zword "))
    }

    #[test]
    fn truncated_json_is_an_actionable_error_but_text_keeps_its_prefix() {
        let long = json!({"answer": "x".repeat(limits::get().tools.max_bytes.value)}).to_string();
        for (text, partial) in [(&long[..], false), (&long[..12], true)] {
            let out = analysis_output(text, partial, long.len(), true);
            assert!(out.is_error && out.content.contains("limit"));
            assert!(!out.content.contains("answer"));
        }
        let text = analysis_output("void main", true, 1234, false);
        assert!(!text.is_error && text.content.starts_with("void main"));
        assert!(text.content.contains("1234"));
        assert_eq!(analysis_output("{}\n", false, 3, true).content, "{}");
    }

    #[test]
    fn catalog_description_and_schema_list_every_command_and_option() {
        let spec = Zword.spec();
        let ids: Vec<&str> = CATALOG.command.iter().map(|c| c.id.as_str()).collect();
        let schema_ids: Vec<&str> = spec.parameters["properties"]["command"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(ids, schema_ids);
        for id in &ids {
            assert!(spec.description.contains(id), "description misses {id}");
        }
        for (name, flag) in &CATALOG.flag {
            assert!(
                spec.parameters["properties"].get(name).is_some(),
                "schema misses {name}"
            );
            assert!(
                !spec.description.contains(&flag.description),
                "flag prose is duplicated in the description: {name}"
            );
        }
        for command in &CATALOG.command {
            for flag in command.flags.iter().chain(&command.required_flags) {
                assert!(CATALOG.flag.contains_key(flag), "{}: {flag}", command.id);
            }
            for flag in &command.required_flags {
                assert!(command.flags.contains(flag), "{}: {flag}", command.id);
            }
        }
        assert!(!spec.description.contains('{'), "unfilled placeholder");
    }

    #[test]
    fn check_validates_command_value_and_flags() {
        let project = Project::new();
        project.write("prog", "not a binary");
        let check = |args: Value| project.check(&Zword, &args);
        assert!(check(json!({"command": "nope", "target": "prog"})).is_err());
        assert!(check(json!({"command": "find-function", "target": "prog"})).is_err());
        assert!(check(json!({"command": "inspect", "target": "prog", "value": "x"})).is_err());
        assert!(check(json!({"command": "decompile", "target": "prog", "bogus": 1})).is_err());
        assert!(check(json!({"command": "decompile", "target": "prog", "offset": "x"})).is_err());
        assert!(check(json!({"command": "decompile", "target": "prog", "detail": "all"})).is_err());
        assert!(check(json!({"command": "caller-args", "target": "prog", "value": "f"})).is_err());
        let ok = check(json!({
            "command": "caller-args", "target": "prog", "value": "f", "arg": 1,
            "detail": "full"
        }))
        .unwrap();
        assert_eq!(ok.asks[0].permission, "read");
        assert_eq!(ok.asks[0].patterns, ["prog"]);
    }

    #[tokio::test]
    async fn without_zword_it_says_how_to_get_it() {
        let project = Project::new();
        project.write("prog", "not really a binary");
        if proc::which("zword").is_some() {
            return;
        }
        let out = project
            .run(&Zword, json!({"command": "inspect", "target": "prog"}))
            .await;
        assert!(out.is_error);
        assert!(out.content.contains("zword"), "{}", out.content);
        assert!(out.content.contains("PATH"), "{}", out.content);
    }

    #[tokio::test]
    async fn with_zword_it_inspects_and_decompiles_the_vault_crackme() {
        if !real_zword().await {
            return;
        }
        let project = Project::new();
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/projects/crackme/vault");
        let bytes = crate::io::fs::read_bytes(&fixture).unwrap();
        crate::io::fs::write_atomic(
            &project.app.paths.project.join("vault"),
            &bytes,
            crate::io::fs::Access::Shared,
        )
        .unwrap();
        let inspected = project
            .run(&Zword, json!({"command": "inspect", "target": "vault"}))
            .await;
        assert!(!inspected.is_error, "{}", inspected.content);
        assert!(
            inspected.content.contains("\"format\""),
            "{}",
            inspected.content
        );
        let out = project
            .run(
                &Zword,
                json!({"command": "decompile", "target": "vault", "value": "main"}),
            )
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("pseudocode"), "{}", out.content);
        assert!(out.content.contains("main"), "{}", out.content);
    }
}
