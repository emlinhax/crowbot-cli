//! zword on the crackmes, whose source is in bench/benchmarks/.

use serde_json::{Value, json};

use super::answers;
use crate::Sandbox;

/// One call and a piece of its true answer. `main` is at 0x1297; its three checks are the length
/// (0x1189), the transform (0x11b1) and the sum (0x1243).
fn known() -> Vec<(Value, &'static str)> {
    let id = "ec42dd3730048efd9f80985c7fd62dce3301f4cd1b4e61f2fda3aa24ea0ba949";
    let ask =
        |command: &str, value: &str| json!({"command": command, "target": "vault", "value": value});
    let passes = |check: &str, code: &str| json!({"command": "emulate", "target": "vault", "value": check, "arg": [format!("str:{code}")]});
    let (yes, no) = (r#""low32":"0x1""#, r#""low32":"0x0""#);
    vec![
        (
            json!({"command": "inspect", "target": "vault"}),
            r#""format":"elf""#,
        ),
        (
            json!({"command": "preview-function-inventory", "target": "vault"}),
            r#""0x1297""#,
        ),
        (
            json!({"command": "decompile", "target": "vault", "entry": true}),
            "__libc_start_main",
        ),
        (
            json!({"command": "decompile", "target": "vault", "value": "main", "text": true}),
            "Access granted",
        ),
        (ask("find-function", "main"), r#""0x1297""#),
        (ask("function-at", "0x1300"), r#""0x1297""#),
        (ask("xrefs", "0x1189"), r#""0x1297""#),
        (ask("callers", "0x1189"), r#""0x1297""#),
        (ask("callees", "0x1297"), r#""0x11b1""#),
        (ask("find-string", "Access granted"), r#""0x2038""#),
        (ask("search-bytes", "f3 0f 1e fa 55"), r#""0x1189""#),
        (ask("search-const", "5332"), r#""0x1243""#),
        (ask("search-insns", "call ->puts"), r#""0x1297""#),
        (
            json!({"command": "caller-args", "target": "vault", "value": "0x1189", "arg": ["1"]}),
            r#""0x1297""#,
        ),
        (
            json!({"command": "instructions-at", "target": id, "value": "0x1189", "count": 1}),
            "endbr64",
        ),
        (passes("0x11b1", "7Qx!9pL2#aK4"), yes),
        (passes("0x11b1", "AAAAAAAAAAAA"), no),
        (passes("0x1243", "7Qx!9pL2#aK4"), yes),
        (passes("0x1243", "AAAAAAAAAAAA"), no),
        (
            json!({"command": "metadata", "target": "vault"}),
            "Mach-O images only",
        ),
        (ask("decompile", "nosuch"), "not_found"),
        (
            json!({"command": "decompile", "target": "README.md", "entry": true}),
            "unrecognized input format",
        ),
    ]
}

#[tokio::test]
#[ignore = "needs zword; run with `make live`"]
async fn its_answers_are_what_the_source_says() {
    let sandbox = Sandbox::default();
    sandbox.copy_project("crackme");
    let known = known();
    let calls = known.iter().map(|(args, _)| ("zword", args.clone()));
    let said = answers(&sandbox, calls).await;
    assert_eq!(said.len(), known.len());
    let wrong: Vec<String> = (known.iter().zip(&said))
        .filter(|((_, want), said)| !said.contains(want))
        .map(|((args, want), said)| format!("{args}\nlacks {want}: {said}"))
        .collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
}

/// zword is young and its command line moves: whatever our data offers has to be one it knows.
#[tokio::test]
#[ignore = "needs zword; run with `make live`"]
async fn it_knows_every_option_offered_with_a_command() {
    let data: toml::Table = toml::from_str(include_str!("../../../data/tools/zword.toml")).unwrap();
    let sample = |option: &str| match option {
        "detail" => json!("brief"),
        "export" | "name" | "filter" | "image" | "kext" => json!("x"),
        "cursor" => json!("c1"),
        "kind" => json!("summary"),
        "arg" => json!(["1"]),
        "offset" => json!(0),
        "limit" | "count" | "max_depth" => json!(2),
        "max_bytes" | "max_instructions" => json!(1000),
        _ => json!(true),
    };
    let mut calls = Vec::new();
    for (name, command) in data["commands"].as_table().unwrap() {
        for option in command["options"].as_array().unwrap() {
            let option = option.as_str().unwrap();
            let mut args = json!({"command": name, "target": "vault"});
            if command.get("value").is_some() && !["entry", "export"].contains(&option) {
                args["value"] = json!("0x1189");
            }
            if name == "caller-args" {
                args["arg"] = sample("arg");
            }
            args[option] = sample(option);
            calls.push(("zword", args));
        }
    }
    let sandbox = Sandbox::default();
    sandbox.copy_project("crackme");
    let said = answers(&sandbox, calls.clone()).await;
    assert_eq!(said.len(), calls.len());
    // Its refusal of a command line, as against one of what was asked.
    let refused: Vec<String> = (calls.iter().zip(&said))
        .filter(|(_, said)| said.contains("--help"))
        .map(|((_, args), said)| format!("{args}: {said}"))
        .collect();
    assert!(refused.is_empty(), "{}", refused.join("\n\n"));
}
