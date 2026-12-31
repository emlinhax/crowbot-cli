use std::cell::Cell;

use super::*;
use crate::app::App;
use crate::commands::lookup;
use crate::io::{fs, search::symbols as index};

#[tokio::test]
async fn cli_defaults_to_all_workloads_and_leaves_unrelated_files_alone() {
    let dir = tempfile::tempdir().unwrap();
    let app = App::for_tests(dir.path());
    let tmp = app.paths.tmp_dir();
    let mut unrelated = Scratch::new(&tmp);
    let other = unrelated.write("rs", b"pub fn parse() {}\n").unwrap();
    let cx = Ctx {
        app: &app,
        scope: Scope::Cli,
        session: None,
    };
    let command = lookup("benchmark", cx.scope).ok().unwrap();
    let out = command.run(&cx, &[]).await.unwrap();
    assert!(out.effects.is_empty());
    let rows: Vec<Value> = out
        .text
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    let names: Vec<_> = rows
        .iter()
        .map(|r| r["benchmark"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "context",
            "search",
            "startup",
            "mcp",
            "symbols_cold",
            "symbols_warm",
            "session",
            "render",
            "serialize",
            "output"
        ]
    );
    for row in &rows {
        assert_eq!(row["iterations"], WORK.iterations);
        assert!(row["median_ns"].is_u64());
        assert!(
            row["counts"]
                .as_object()
                .unwrap()
                .values()
                .all(|v| v.as_u64().unwrap() > 0)
        );
    }
    let counts = |name: &str| &rows[names.iter().position(|&n| n == name).unwrap()]["counts"];
    assert_eq!(counts("search")["matches"], WORK.files * WORK.blocks);
    assert_eq!(counts("mcp")["schemas"], WORK.schemas);
    assert_eq!(counts("symbols_cold"), counts("symbols_warm"));
    assert_eq!(counts("symbols_warm")["matches"], 2);
    assert_eq!(counts("session")["messages"], 1 + 2 * WORK.turns);
    assert_eq!(counts("context")["messages"], counts("session")["messages"]);
    assert_eq!(counts("serialize")["messages"], 2 + 2 * WORK.turns);
    assert_eq!(counts("serialize")["tools"], counts("startup")["tools"]);
    assert_eq!(counts("render")["width"], WORK.render_width);
    assert_eq!(counts("output")["input_lines"], WORK.output_lines + 1);
    assert_eq!(index::counts(&tmp), (0, 0));
    assert_eq!(fs::list_dir(&tmp).unwrap().len(), 1);
    assert_eq!(fs::read_bytes(&other).unwrap(), b"pub fn parse() {}\n");
    assert!(!fs::exists(&app.paths.sessions_dir()));
}

#[tokio::test]
async fn session_selects_one_suite_and_rejects_paths_or_extra_arguments() {
    let dir = tempfile::tempdir().unwrap();
    let app = App::for_tests(dir.path());
    let cx = Ctx {
        app: &app,
        scope: Scope::Session,
        session: None,
    };
    let command = lookup("benchmark", cx.scope).ok().unwrap();
    let out = command.run(&cx, &["startup".into()]).await.unwrap();
    let mut lines = out.text.lines();
    assert_eq!(lines.next(), Some("```jsonl"));
    let row: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
    assert_eq!(row["benchmark"], "startup");
    assert_eq!(lines.next(), Some("```"));
    assert_eq!(lines.next(), None);
    assert!(out.effects.is_empty());
    for args in [vec!["..".into()], vec!["search".into(), ".".into()]] {
        let err = command.run(&cx, &args).await.unwrap_err();
        assert!(err.to_string().starts_with("usage: /benchmark [context|"));
    }
    assert!(!fs::exists(&app.paths.tmp_dir()));
}

#[test]
fn dropping_unfinished_work_removes_only_its_own_files() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = Scratch::new(dir.path());
    let mut b = Scratch::new(dir.path());
    let left = a.write("jsonl", b"a").unwrap();
    let right = b.write("jsonl", b"b").unwrap();
    drop(a);
    assert!(!fs::exists(&left));
    assert_eq!(fs::read_bytes(&right).unwrap(), b"b");
    b.clean().unwrap();
    assert!(!fs::exists(&right));
}

#[tokio::test]
async fn measurements_check_the_warmup_and_every_sample() {
    assert!(WORK.iterations > 0 && WORK.iterations % 2 == 1);
    let calls = Cell::new(0);
    let result = measure(
        "probe",
        || async {
            calls.set(calls.get() + 1);
            Ok(calls.get())
        },
        |n| Ok(json!({"changed": *n > WORK.iterations})),
    )
    .await;
    assert_eq!(calls.get(), WORK.iterations + 1);
    assert!(result.unwrap_err().to_string().contains("probe"));
}
