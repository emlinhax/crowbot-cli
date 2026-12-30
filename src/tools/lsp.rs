//! LSP queries and locally applied, confirmed rename previews. Servers can run project code.

mod rename;

use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

use super::{Check, Output, Refusal, Spec, Tool, ToolCx, target};
use crate::config::{limits, paths::Paths, trust};
use crate::data;
use crate::io::{self, lsp};
use crate::permission::catalog;
use crate::permission::gate::Ask;
use crate::text::{shorten, template::fill};

static SPEC: LazyLock<Spec> = super::spec!("lsp");
static SERVERS: LazyLock<Vec<lsp::Server>> = data::load!("tools/lsp.toml", "servers");
static TEXT: LazyLock<Text> = data::load!("tools/lsp.toml", "text");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    untrusted: String,
    outside: String,
    unsupported: String,
    missing: String,
    preview: String,
    position: String,
    query: String,
    new_name: String,
    replacement: String,
    ready: String,
    apply_args: String,
    stale: String,
    applied: String,
    source: String,
    failed: String,
    timeout: String,
    no_results: String,
    no_diagnostics: String,
    more: String,
    location: String,
    entry: String,
    diagnostic: String,
    severities: Vec<String>,
    unknown_severity: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Args {
    operation: Operation,
    path: String,
    line: Option<NonZeroU32>,
    column: Option<NonZeroU32>,
    query: Option<String>,
    new_name: Option<String>,
    preview_id: Option<String>,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Operation {
    Definition,
    References,
    Hover,
    Signature,
    Implementation,
    TypeDefinition,
    DocumentSymbols,
    WorkspaceSymbols,
    Diagnostics,
    IncomingCalls,
    OutgoingCalls,
    CodeActions,
    RenamePreview,
    RenameApply,
}

impl Operation {
    fn method(self) -> &'static str {
        match self {
            Self::Definition => "textDocument/definition",
            Self::References => "textDocument/references",
            Self::Hover => "textDocument/hover",
            Self::Signature => "textDocument/signatureHelp",
            Self::Implementation => "textDocument/implementation",
            Self::TypeDefinition => "textDocument/typeDefinition",
            Self::DocumentSymbols => "textDocument/documentSymbol",
            Self::WorkspaceSymbols => "workspace/symbol",
            Self::Diagnostics => "textDocument/diagnostic",
            Self::IncomingCalls => "callHierarchy/incomingCalls",
            Self::OutgoingCalls => "callHierarchy/outgoingCalls",
            Self::CodeActions => "textDocument/codeAction",
            Self::RenamePreview => "textDocument/rename",
            Self::RenameApply => unreachable!("apply never contacts a language server"),
        }
    }
}

struct Input {
    root: PathBuf,
    file: target::Target,
    server: &'static lsp::Server,
    language: &'static str,
}

impl Args {
    fn input(&self, paths: &Paths) -> Result<Input, String> {
        if !trust::is_trusted(paths).map_err(|e| e.to_string())? {
            return Err(TEXT.untrusted.clone());
        }
        let root = io::fs::canonical(&paths.project);
        let file = target::resolve(paths, &self.path)?;
        // Unlike read, not even a spill file in crowbot's tmp directory is a project source.
        if !file.path.starts_with(&root) {
            return Err(TEXT.outside.clone());
        }
        match file.kind()? {
            io::fs::Kind::Missing => {
                return Err(fill(&target::TEXT.missing, &[("path", &file.shown)]));
            }
            io::fs::Kind::Dir => return Err(fill(&target::TEXT.is_dir, &[("path", &file.shown)])),
            io::fs::Kind::File => {}
        }
        let ext = file
            .path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        let (server, language) = SERVERS
            .iter()
            .find_map(|server| {
                server
                    .languages
                    .get(ext)
                    .map(|language| (server, language.as_str()))
            })
            .ok_or_else(|| fill(&TEXT.unsupported, &[("path", &file.shown)]))?;
        Ok(Input {
            root,
            file,
            server,
            language,
        })
    }

    fn params(&self, uri: &str, source: Option<&str>) -> Result<Value, String> {
        let mut params = json!({"textDocument":{"uri":uri}});
        if self.operation == Operation::RenamePreview {
            let name = self.new_name.as_deref().unwrap_or_default();
            if name.is_empty()
                || name.len() > limits::get().tools.max_line_chars.value
                || name.as_bytes()[0].is_ascii_digit()
                || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                return Err(TEXT.new_name.clone());
            }
            params["newName"] = json!(name);
        } else if self.new_name.is_some() {
            return Err(TEXT.new_name.clone());
        }
        match self.operation {
            Operation::WorkspaceSymbols => {
                let query = self.query.as_deref().unwrap_or_default().trim();
                if query.is_empty() || query.len() > limits::get().tools.max_bytes.value {
                    return Err(TEXT.query.clone());
                }
                return Ok(json!({"query":query}));
            }
            Operation::DocumentSymbols | Operation::Diagnostics => return Ok(params),
            Operation::References => params["context"] = json!({"includeDeclaration":true}),
            _ => {}
        }
        let (Some(line), Some(column)) = (self.line, self.column) else {
            return Err(TEXT.position.clone());
        };
        let (line, character) = (line.get() - 1, column.get() - 1);
        if let Some(text) = source {
            let row = text
                .split('\n')
                .nth(line as usize)
                .ok_or_else(|| TEXT.position.clone())?;
            if byte_column(row.trim_end_matches('\r'), character).is_none() {
                return Err(TEXT.position.clone());
            }
        }
        let position = json!({"line":line, "character":character});
        if self.operation == Operation::CodeActions {
            params["range"] = json!({"start":position,"end":position});
            params["context"] = json!({"diagnostics":[]});
        } else {
            params["position"] = position;
        }
        Ok(params)
    }
}

fn byte_column(row: &str, mut units: u32) -> Option<usize> {
    for (index, ch) in row.char_indices() {
        if units == 0 {
            return Some(index);
        }
        units = units.checked_sub(ch.len_utf16() as u32)?;
    }
    (units == 0).then_some(row.len())
}

#[derive(Default)]
pub struct Lsp {
    rename: rename::Cache,
    // Only previews share a single-use cache. The process pool serializes other queries per server.
    previews: tokio::sync::Mutex<()>,
}

impl Tool for Lsp {
    type Args = Args;

    fn spec(&self) -> &Spec {
        &SPEC
    }

    fn check(&self, args: &Args, cx: &ToolCx<'_>) -> Result<Check, Refusal> {
        if args.operation == Operation::RenameApply {
            return self.rename.check(args, cx);
        }
        args.params("", None).map_err(Refusal::InvalidArgs)?;
        if args.preview_id.is_some() {
            return Err(TEXT.apply_args.clone().into());
        }
        let Input { file, server, .. } = args.input(&cx.app.paths)?;
        let command = std::iter::once(&server.program)
            .chain(&server.args)
            .cloned()
            .collect::<Vec<_>>()
            .join(" ");
        let mut asks = target::asks(catalog::READ.name, &file);
        asks.push(Ask::new(catalog::BASH.name, &command));
        Ok(Check::new(asks).with_preview(fill(
            &TEXT.preview,
            &[("command", &command), ("path", &file.shown)],
        )))
    }

    fn run<'a>(&'a self, args: Args, cx: &'a ToolCx<'a>) -> BoxFuture<'a, Result<Output, String>> {
        Box::pin(async move {
            if args.operation == Operation::RenameApply {
                return self.rename.apply(&args, cx).await;
            }
            if args.preview_id.is_some() {
                return Err(TEXT.apply_args.clone());
            }
            let timeout = &limits::get().tools.lsp_timeout_secs;
            let task = async {
                let _preview = if args.operation == Operation::RenamePreview {
                    Some(self.previews.lock().await)
                } else {
                    None
                };
                let Input {
                    root,
                    file,
                    server,
                    language,
                } = args.input(&cx.app.paths)?;
                let modified = if args.operation == Operation::RenamePreview {
                    self.rename.clear(cx);
                    io::fs::modified(&file.path)
                } else {
                    None
                };
                let program = io::proc::which(&server.program)
                    .ok_or_else(|| fill(&TEXT.missing, &[("program", &server.program)]))?;
                let max = limits::get().tools.symbol_file_bytes.value;
                let text = lsp::source(&file.path, max)
                    .map_err(|e| {
                        fill(
                            &target::TEXT.read_failed,
                            &[("path", &file.shown), ("error", &e.to_string())],
                        )
                    })?
                    .ok_or_else(|| fill(&TEXT.source, &[("bytes", &max.to_string())]))?;
                let uri = Url::from_file_path(&file.path).map_err(|_| TEXT.outside.clone())?;
                let params = args.params(uri.as_str(), Some(&text))?;
                let original = modified.map(|time| (time, text.clone()));
                let request = lsp::Query {
                    server,
                    language,
                    root: &root,
                    uri,
                    text,
                    method: args.operation.method(),
                    params,
                };
                let result = cx.app.lsp.run(&program, request).await.map_err(|e| {
                    fill(
                        &TEXT.failed,
                        &[("program", &server.program), ("error", &e.to_string())],
                    )
                })?;
                let mut out = render(args.operation, &root, &file.shown, &result);
                if let Some(original) = original {
                    self.rename
                        .offer(cx, &args, file, original, &result, &mut out);
                }
                Ok(out)
            };
            tokio::select! {
                biased;
                () = cx.cancel.cancelled() => Ok(Output::cancelled()),
                result = io::clock::timeout(timeout.secs(), task) => result.map_err(|_| fill(&TEXT.timeout, &[("secs", &timeout.value.to_string())]))?,
            }
        })
    }
}

fn render(op: Operation, root: &Path, file: &str, result: &Value) -> Output {
    let entries = match op {
        Operation::Hover => &result["contents"],
        Operation::Signature => &result["signatures"],
        _ => result,
    };
    let rows = entries
        .as_array()
        .map_or_else(|| std::slice::from_ref(entries), Vec::as_slice);
    let max = limits::get().tools.max_results.value;
    if op == Operation::RenamePreview {
        return rename_preview(root, result, max);
    }
    let mut lines = Vec::new();
    for row in rows.iter().take(max).filter(|row| !row.is_null()) {
        if op == Operation::CodeActions {
            if let Some(title) = row["title"].as_str().filter(|s| !s.is_empty()) {
                lines.push(shorten::line(
                    title,
                    limits::get().tools.max_line_chars.value,
                ));
            }
            continue;
        }
        if matches!(op, Operation::IncomingCalls | Operation::OutgoingCalls) {
            let item = if op == Operation::IncomingCalls {
                &row["from"]
            } else {
                &row["to"]
            };
            if let Some(line) = call_symbol(root, item) {
                lines.push(line);
            }
            continue;
        }
        let text = match op {
            Operation::Hover => row
                .as_str()
                .or_else(|| row["value"].as_str())
                .unwrap_or_default()
                .to_owned(),
            Operation::Signature => row["label"].as_str().unwrap_or_default().to_owned(),
            Operation::Diagnostics => {
                let severity = row["severity"]
                    .as_u64()
                    .and_then(|n| n.checked_sub(1))
                    .and_then(|n| TEXT.severities.get(n as usize))
                    .unwrap_or(&TEXT.unknown_severity);
                let message = row["message"].as_str().unwrap_or_default();
                fill(
                    &TEXT.diagnostic,
                    &[("severity", severity), ("message", message)],
                )
            }
            _ => row["name"].as_str().unwrap_or_default().to_owned(),
        };
        let location = location(root, file, row);
        let line = match (location.is_empty(), text.is_empty()) {
            (true, true) => continue,
            (true, false) => text,
            (false, true) => location,
            (false, false) => fill(&TEXT.entry, &[("location", &location), ("text", &text)]),
        };
        lines.push(shorten::bytes(&line, limits::get().tools.max_bytes.value));
    }
    output(op, lines, rows.len() > max)
}

fn output(op: Operation, mut lines: Vec<String>, truncated: bool) -> Output {
    if truncated {
        let max = limits::get().tools.max_results.value;
        lines.push(fill(&TEXT.more, &[("max", &max.to_string())]));
    }
    if lines.is_empty() {
        return Output::ok(if op == Operation::Diagnostics {
            &TEXT.no_diagnostics
        } else {
            &TEXT.no_results
        });
    }
    Output::head(&lines.join("\n"))
}

fn call_symbol(root: &Path, item: &Value) -> Option<String> {
    let path = lsp::project_path(root, item["uri"].as_str()?)?;
    let name = item["name"].as_str()?;
    let ((line, column), _) = lsp::range(&item["selectionRange"])?;
    let location = fill(
        &TEXT.location,
        &[
            ("path", &target::show(root, &path).0),
            ("line", &(line + 1).to_string()),
            ("column", &(column + 1).to_string()),
        ],
    );
    Some(shorten::line(
        &fill(&TEXT.entry, &[("location", &location), ("text", name)]),
        limits::get().tools.max_line_chars.value,
    ))
}

fn rename_preview(root: &Path, result: &Value, max: usize) -> Output {
    let changes = result["changes"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(uri, edits)| (uri.as_str(), edits));
    let documents = result["documentChanges"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|change| {
            if change.get("kind").is_some() {
                return None;
            }
            Some((change["textDocument"]["uri"].as_str()?, &change["edits"]))
        });
    let mut lines = Vec::new();
    let max_chars = limits::get().tools.max_line_chars.value;
    for (index, (uri, edits)) in changes.chain(documents).enumerate() {
        let Some(edits) = edits.as_array().filter(|edits| !edits.is_empty()) else {
            continue;
        };
        if index >= max || lines.len() == max {
            return output(Operation::RenamePreview, lines, true);
        }
        let Some(path) = lsp::project_path(root, uri) else {
            continue;
        };
        let (path, _) = target::show(root, &path);
        for edit in edits {
            let (Some(((line, column), (end_line, end_column))), Some(text)) =
                (lsp::range(&edit["range"]), edit["newText"].as_str())
            else {
                continue;
            };
            if lines.len() == max {
                return output(Operation::RenamePreview, lines, true);
            }
            let replacement = fill(
                &TEXT.replacement,
                &[
                    ("path", &path),
                    ("line", &(line + 1).to_string()),
                    ("column", &(column + 1).to_string()),
                    ("end_line", &(end_line + 1).to_string()),
                    ("end_column", &(end_column + 1).to_string()),
                    ("text", &json!(shorten::line(text, max_chars)).to_string()),
                ],
            );
            lines.push(shorten::line(&replacement, max_chars));
        }
    }
    output(Operation::RenamePreview, lines, false)
}

/// Location, LocationLink, SymbolInformation and ranges local to the open document.
fn location(root: &Path, file: &str, row: &Value) -> String {
    let loc = row.get("location").unwrap_or(row);
    let path = loc
        .get("uri")
        .or_else(|| loc.get("targetUri"))
        .and_then(Value::as_str)
        .map(|uri| {
            Url::parse(uri)
                .ok()
                .and_then(|url| url.to_file_path().ok())
                .map_or_else(|| uri.to_owned(), |path| target::show(root, &path).0)
        });
    let Some(range) = [
        "selectionRange",
        "targetSelectionRange",
        "targetRange",
        "range",
    ]
    .into_iter()
    .find_map(|key| loc.get(key)) else {
        return path.unwrap_or_default();
    };
    let start = &range["start"];
    let (Some(line), Some(column)) = (start["line"].as_u64(), start["character"].as_u64()) else {
        return path.unwrap_or_default();
    };
    fill(
        &TEXT.location,
        &[
            ("path", path.as_deref().unwrap_or(file)),
            ("line", &line.saturating_add(1).to_string()),
            ("column", &column.saturating_add(1).to_string()),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::testing::Project;

    #[tokio::test]
    async fn trust_and_project_boundary_apply_even_to_direct_calls() {
        let project = Project::new();
        project.write("src/main.rs", "fn main() {}\n");
        let lsp = Lsp::default();
        let args = json!({"operation":"diagnostics", "path":"src/main.rs"});
        assert!(project.check(&lsp, &args).is_err());
        assert_eq!(
            project.run(&lsp, args.clone()).await.content,
            TEXT.untrusted
        );
        trust::trust(&project.app.paths).unwrap();
        let check = project.check(&lsp, &args).unwrap();
        assert!(
            check
                .asks
                .contains(&Ask::new(catalog::READ.name, "src/main.rs"))
        );
        assert!(
            check
                .asks
                .contains(&Ask::new(catalog::BASH.name, "rust-analyzer"))
        );
        let outside = json!({"operation":"diagnostics", "path":"../outside.rs"});
        assert!(project.check(&lsp, &outside).is_err());
        assert_eq!(project.run(&lsp, outside).await.content, TEXT.outside);
        for invalid in [
            json!({"operation":"hover", "path":"src/main.rs"}),
            json!({"operation":"diagnostics", "program":"evil", "path":"src/main.rs"}),
            json!({"operation":"workspace_symbols", "query":" ", "path":"src/main.rs"}),
            json!({"operation":"workspace/executeCommand", "path":"src/main.rs"}),
        ] {
            assert!(matches!(
                project.check(&lsp, &invalid),
                Err(Refusal::InvalidArgs(_))
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_an_external_source_is_not_a_project_file() {
        let project = Project::new();
        let other = Project::new();
        other.write("away.py", "x = 1");
        std::os::unix::fs::symlink(
            other.app.paths.project.join("away.py"),
            project.app.paths.project.join("link.py"),
        )
        .unwrap();
        trust::trust(&project.app.paths).unwrap();
        let uri = Url::from_file_path(project.app.paths.project.join("link.py")).unwrap();
        assert!(lsp::project_path(&project.app.paths.project, uri.as_str()).is_none());
        let args = json!({"operation":"document_symbols","path":"link.py"});
        assert!(
            matches!(project.check(&Lsp::default(), &args), Err(Refusal::Refused(e)) if e == TEXT.outside)
        );
    }

    #[test]
    fn position_checks_utf16_boundaries_and_uses_zero_based_offsets_on_wire() {
        let mut args: Args = serde_json::from_value(
            json!({"path":"x.ts", "operation":"references", "line":2, "column":3}),
        )
        .unwrap();
        let text = Some("one\r\n😀x\r\n");
        let params = args.params("file:///x.ts", text).unwrap();
        assert_eq!(params["position"], json!({"line":1,"character":2}));
        assert_eq!(params["context"]["includeDeclaration"], true);
        for column in [2, 5] {
            args.column = NonZeroU32::new(column);
            assert!(args.params("", text).is_err());
        }
    }

    #[test]
    fn new_operations_validate_the_cursor_and_rename_identifier() {
        let mut args: Args = serde_json::from_value(
            json!({"path":"x.ts", "operation":"code_actions", "line":1, "column":3}),
        )
        .unwrap();
        let pos = json!({"line":0,"character":2});
        let params = args.params("file:///x.ts", Some("😀x")).unwrap();
        assert_eq!(params["range"], json!({"start":pos,"end":pos}));
        assert_eq!(params["context"], json!({"diagnostics":[]}));
        assert!(params.get("position").is_none());
        args.operation = Operation::RenamePreview;
        assert!(args.params("", None).is_err());
        for name in ["", "a b", "1x", "x\n", "../a", "a\0"] {
            args.new_name = Some(name.to_owned());
            assert!(args.params("", None).is_err());
        }
        args.new_name = Some("x".repeat(limits::get().tools.max_line_chars.value + 1));
        assert!(args.params("", None).is_err());
        args.new_name = Some("_new2".to_owned());
        let params = args.params("", Some("😀x")).unwrap();
        assert_eq!(params["newName"], "_new2");
        assert_eq!(params["position"], pos);
        assert!(args.params("", Some("x")).is_err());
        args.operation = Operation::IncomingCalls;
        assert!(args.params("", None).is_err());
    }

    #[test]
    fn previews_only_titles_and_in_project_symbols_and_text_edits() {
        let project = Project::new();
        let other = Project::new();
        project.write("a.ts", "x");
        other.write("secret.ts", "x");
        let root = &project.app.paths.project;
        let uri = Url::from_file_path(root.join("a.ts")).unwrap();
        let outside = Url::from_file_path(other.app.paths.project.join("secret.ts")).unwrap();
        let out = |op, result| render(op, root, "a.ts", &result).content;
        let range = json!({"start":{"line":0,"character":0},"end":{"line":0,"character":1}});
        let edit = json!({"range":range, "newText":"newX"});
        let changes = json!({"changes":{(uri.as_str()):[edit],(outside.as_str()):[edit]}});
        let documents = json!({"documentChanges":[
            {"kind":"delete","uri":uri.as_str()},
            {"textDocument":{"uri":outside.as_str()},"edits":[edit]},
            {"textDocument":{"uri":uri.as_str()},"edits":[edit, {"newText":"malformed"}]}
        ]});
        for result in [changes, documents] {
            assert_eq!(
                out(Operation::RenamePreview, result),
                "a.ts:1:1-1:2 => \"newX\""
            );
        }
        let actions =
            json!([{"title":"Fix", "command":"run", "arguments":["secret"], "edit":edit}]);
        assert_eq!(out(Operation::CodeActions, actions), "Fix");
        let item = json!({"uri":uri.as_str(),"name":"x","selectionRange":range});
        let hidden = json!({"uri":outside.as_str(),"name":"hidden","selectionRange":range});
        for (op, key) in [
            (Operation::IncomingCalls, "from"),
            (Operation::OutgoingCalls, "to"),
        ] {
            assert_eq!(out(op, json!([{(key):item},{(key):hidden}])), "a.ts:1:1: x");
        }
        let max = limits::get().tools.max_results.value;
        let edits = json!({"changes":{(uri.as_str()):vec![edit; max+1]}});
        assert_eq!(
            out(Operation::RenamePreview, edits).lines().count(),
            max + 1
        );
        assert_eq!(
            io::fs::read_string(&root.join("a.ts")).unwrap().unwrap(),
            "x"
        );
    }

    #[test]
    fn displays_one_based_links_symbols_and_diagnostics_without_reading_destinations() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let uri = Url::from_file_path(root.join("a #b.ts")).unwrap();
        let range = json!({"start":{"line":2,"character":4}});
        let out = |op, result| render(op, root, "x.ts", &result).content;
        assert_eq!(
            out(
                Operation::Definition,
                json!([{"targetUri":uri.as_str(),"targetSelectionRange":range}])
            ),
            "a #b.ts:3:5"
        );
        assert_eq!(
            out(
                Operation::WorkspaceSymbols,
                json!([{"name":"Foo","location":{"uri":uri.as_str(),"range":range}}])
            ),
            "a #b.ts:3:5: Foo"
        );
        assert_eq!(
            out(
                Operation::Diagnostics,
                json!([{"range":range,"message":"bad","severity":1}])
            ),
            "x.ts:3:5: error: bad"
        );
        assert_eq!(
            out(Operation::Hover, json!({"contents":["a",{"value":"b"}]})),
            "a\nb"
        );
        assert_eq!(
            out(
                Operation::Signature,
                json!({"signatures":[{"label":"f(x)"}]})
            ),
            "f(x)"
        );
    }
}
