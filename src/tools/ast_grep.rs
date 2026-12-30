//! Structural code search through ast-grep when it is on PATH: syntax-aware patterns instead of
//! regular expressions. The patterns and languages are ast-grep's own; this tool validates the
//! path, runs it read-only and renders its JSON matches compactly.

use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Check, Output, Refusal, Spec, Tool, ToolCx, target};
use crate::config::limits;
use crate::data;
use crate::io;
use crate::io::proc::{self, Program};
use crate::permission::catalog;
use crate::text::shorten;
use crate::text::template::fill;

static SPEC: LazyLock<Spec> = super::spec!("ast_grep");
static TEXT: LazyLock<Text> = data::load!("tools/ast_grep.toml");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    no_ast_grep: String,
    empty_pattern: String,
    failed: String,
    bad_output: String,
    none: String,
    stopped: String,
    partial: String,
    item: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Args {
    pattern: String,
    #[serde(default)]
    language: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    glob: Option<String>,
}

pub struct AstGrep;

impl AstGrep {
    fn pattern(&self, args: &Args) -> Result<String, String> {
        let pattern = args.pattern.trim();
        if pattern.is_empty() {
            Err(TEXT.empty_pattern.clone())
        } else {
            Ok(pattern.to_owned())
        }
    }
}

impl Tool for AstGrep {
    type Args = Args;

    fn spec(&self) -> &Spec {
        &SPEC
    }

    fn check(&self, args: &Self::Args, cx: &ToolCx<'_>) -> Result<Check, Refusal> {
        self.pattern(args).map_err(Refusal::InvalidArgs)?;
        let root = target::resolve(&cx.app.paths, args.path.as_deref().unwrap_or("."))?;
        Ok(Check::new(target::asks(catalog::SEARCH.name, &root)))
    }

    fn run<'a>(
        &'a self,
        args: Self::Args,
        cx: &'a ToolCx<'a>,
    ) -> BoxFuture<'a, Result<Output, String>> {
        Box::pin(async move {
            let pattern = self.pattern(&args)?;
            let root = target::search_root(&cx.app.paths, args.path.as_deref())?;
            let base = io::fs::canonical(&cx.app.paths.project);
            let Some(program) = find_program().await else {
                return Err(TEXT.no_ast_grep.clone());
            };
            let mut argv = vec![
                "run".to_owned(),
                "--pattern".to_owned(),
                pattern,
                "--json=stream".to_owned(),
            ];
            if let Some(language) = args
                .language
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                argv.push("--lang".to_owned());
                argv.push(language.to_owned());
            }
            if let Some(glob) = args
                .glob
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                argv.push("--globs".to_owned());
                argv.push(glob.to_owned());
            }
            argv.push(root.path.to_string_lossy().into_owned());
            let captured = proc::capture(
                &Program {
                    program: &program,
                    args: &argv,
                    cwd: &cx.app.paths.project,
                    env: &[],
                    unset: &[],
                    timeout: limits::get().tools.ast_grep_timeout_secs.secs(),
                },
                limits::get().tools.capture_bytes.value,
            )
            .await
            .map_err(|e| fill(&TEXT.failed, &[("error", &e.to_string())]))?;
            answer(&base, &captured)
        })
    }
}

/// ast-grep, or `sg` only when it answers as ast-grep (Unix has an unrelated `sg`).
async fn find_program() -> Option<std::path::PathBuf> {
    if let Some(program) = proc::which("ast-grep") {
        return Some(program);
    }
    let program = proc::which("sg")?;
    let captured = proc::exec(&Program {
        program: &program,
        args: &["--version".to_owned()],
        cwd: Path::new("."),
        env: &[],
        unset: &[],
        timeout: Duration::from_secs(5),
    })
    .await
    .ok()?;
    let out = String::from_utf8_lossy(&captured.stdout);
    out.to_ascii_lowercase()
        .starts_with("ast-grep")
        .then_some(program)
}

fn answer(base: &Path, captured: &proc::Captured) -> Result<Output, String> {
    let stdout = String::from_utf8_lossy(&captured.stdout);
    if !captured.ok() && stdout.trim().is_empty() {
        let stderr = captured.diagnostic();
        let why = if stderr.trim().is_empty() {
            format!("it exited with {}", captured.code.unwrap_or(-1))
        } else {
            stderr.trim().to_owned()
        };
        return Err(fill(&TEXT.failed, &[("error", &why)]));
    }
    // Only newline-delimited records have a trustworthy boundary after a short capture.
    let partial = captured.stdout_cut();
    let note = || {
        fill(
            &TEXT.partial,
            &[
                ("kept", &captured.stdout.len().to_string()),
                ("total", &captured.stdout_bytes.to_string()),
            ],
        )
    };
    let complete = if partial {
        if stdout.trim_start().starts_with('[') {
            return Err(note());
        }
        stdout.rsplit_once('\n').map_or("", |(lines, _)| lines)
    } else {
        &stdout
    };
    let (matches, count) = parse_output(complete)?;
    if count == 0 {
        if partial {
            return Err(note());
        }
        return Ok(Output::ok(TEXT.none.clone()).with_details(json!({"matches": 0})));
    }
    let cut = limits::get().tools.max_line_chars.value;
    let lines: Vec<_> = matches.iter().map(|m| render_match(base, m, cut)).collect();
    let mut out = Output::head(&lines.join("\n"));
    let mut details = json!({"matches": count});
    if count > matches.len() {
        out.content.push('\n');
        out.content
            .push_str(&fill(&TEXT.stopped, &[("max", &matches.len().to_string())]));
    }
    if partial {
        out.content.push('\n');
        out.content.push_str(&note());
        details["truncated"] = true.into();
    }
    Ok(out.with_details(details))
}

fn parse_output(stdout: &str) -> Result<(Vec<Value>, usize), String> {
    let trimmed = stdout.trim();
    let max = limits::get().tools.max_results.value;
    if trimmed.starts_with('[') {
        let mut matches = serde_json::from_str::<Vec<Value>>(trimmed)
            .map_err(|e| fill(&TEXT.bad_output, &[("error", &e.to_string())]))?;
        let count = matches.len();
        matches.truncate(max);
        return Ok((matches, count));
    }
    let mut matches = Vec::new();
    let mut count = 0;
    for line in trimmed.lines().filter(|line| !line.trim().is_empty()) {
        let value: Value = serde_json::from_str(line)
            .map_err(|e| fill(&TEXT.bad_output, &[("error", &e.to_string())]))?;
        if value.is_object() {
            count += 1;
            if count <= max {
                matches.push(value);
            }
        }
    }
    Ok((matches, count))
}

fn render_match(base: &Path, value: &Value, max_chars: usize) -> String {
    let file = value["file"].as_str().unwrap_or_default();
    let shown = target::show(base, Path::new(file)).0;
    let line = value["range"]["start"]["line"]
        .as_u64()
        .map_or(0, |n| n + 1);
    let column = value["range"]["start"]["column"]
        .as_u64()
        .map_or(0, |n| n + 1);
    let text = value["text"]
        .as_str()
        .or_else(|| value["lines"].as_str())
        .unwrap_or_default()
        .replace('\n', "\\n")
        .replace('\r', "");
    let text = shorten::line(&text, max_chars);
    fill(
        &TEXT.item,
        &[
            ("file", &shown),
            ("line", &line.to_string()),
            ("column", &column.to_string()),
            ("text", &text),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::testing::Project;

    #[test]
    fn matches_read_from_stream_or_array_and_render_compactly() {
        let base = Path::new("/work/app");
        let match_json = json!({
            "file": "/work/app/src/a.rs",
            "range": {"start": {"line": 4, "column": 8}},
            "text": "foo(\n  x\n)"
        });
        let rendered = render_match(base, &match_json, 200);
        assert_eq!(rendered, "src/a.rs:5:9: foo(\\n  x\\n)");
        let stream = format!("{}\n", serde_json::to_string(&match_json).unwrap());
        assert_eq!(parse_output(&stream).unwrap().1, 1);
        let array = serde_json::to_string(&vec![match_json]).unwrap();
        assert_eq!(parse_output(&array).unwrap().1, 1);
        assert!(parse_output("{not json}").is_err());
    }

    #[test]
    fn a_short_capture_never_parses_a_split_match_or_claims_no_matches() {
        let base = Path::new(".");
        let partial = |prefix: &str| proc::Captured {
            code: Some(0),
            stdout: prefix.as_bytes().to_vec(),
            stdout_bytes: 500,
            stderr: Vec::new(),
            stderr_bytes: 0,
        };
        let prefix = "{\"file\":\"f\",\"text\":\"hit\"}\n{\"file\":\"cut";
        let out = answer(base, &partial(prefix)).unwrap();
        assert!(out.content.contains("hit") && !out.content.contains("cut"));
        assert!(
            out.content
                .contains(&format!("{} of 500 bytes", prefix.len()))
        );
        assert_eq!(out.details, Some(json!({"matches": 1, "truncated": true})));
        for prefix in ["{\"file\":", "[{}\n,"] {
            assert!(matches!(answer(base, &partial(prefix)), Err(why) if why.contains("Partial")));
        }
    }

    #[test]
    fn pattern_must_not_be_empty_and_path_is_checked() {
        let project = Project::new();
        project.write("src/a.rs", "fn main() {}\n");
        let check = project
            .check(&AstGrep, &json!({"pattern": "foo($A)", "path": "src"}))
            .unwrap();
        assert_eq!(check.asks.len(), 1);
        assert_eq!(check.asks[0].permission, catalog::SEARCH.name);
        assert!(project.check(&AstGrep, &json!({"pattern": "  "})).is_err());
    }

    #[tokio::test]
    async fn without_ast_grep_it_says_how_to_get_it() {
        if proc::which("ast-grep").is_some() || proc::which("sg").is_some() {
            return;
        }
        let project = Project::new();
        let out = project
            .run(&AstGrep, json!({"pattern": "fn $A()", "language": "rust"}))
            .await;
        assert!(out.is_error, "{}", out.content);
        assert!(out.content.contains("ast-grep"), "{}", out.content);
    }
}
