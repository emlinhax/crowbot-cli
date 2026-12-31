//! Repository overview and declaration lookup using the shared ignore-aware file walk.

use std::sync::LazyLock;

use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde_json::json;

use super::{Check, Output, Refusal, Spec, Tool, ToolCx, target};
use crate::data;
use crate::io::{self, search::symbols};
use crate::permission::catalog;
use crate::text::template::fill;

static SPEC: LazyLock<Spec> = super::spec!("symbols");
static TEXT: LazyLock<Text> = data::load!("tools/symbols.toml", "text");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    overview: String,
    none: String,
    more: String,
    partial: String,
    skipped: String,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Args {
    query: String,
    path: Option<String>,
}

pub struct Symbols;

impl Tool for Symbols {
    type Args = Args;

    fn spec(&self) -> &Spec {
        &SPEC
    }

    fn check(&self, args: &Args, cx: &ToolCx<'_>) -> Result<Check, Refusal> {
        let root = target::resolve(&cx.app.paths, args.path.as_deref().unwrap_or("."))?;
        Ok(Check::new(target::asks(catalog::SEARCH.name, &root)))
    }

    fn run<'a>(&'a self, args: Args, cx: &'a ToolCx<'a>) -> BoxFuture<'a, Result<Output, String>> {
        Box::pin(async move {
            let root = target::search_root(&cx.app.paths, args.path.as_deref())?;
            let overview = args.query.trim().is_empty();
            let Some(found) = symbols::search(root.path, args.query, cx.cancel.clone())
                .await
                .map_err(|e| e.to_string())?
            else {
                return Ok(Output::cancelled());
            };
            let base = io::fs::canonical(&cx.app.paths.project);
            let mut lines = Vec::new();
            if overview {
                lines.push(fill(
                    &TEXT.overview,
                    &[
                        ("symbols", &found.matches.to_string()),
                        ("files", &found.files.to_string()),
                    ],
                ));
            }
            for (path, decl) in &found.hits {
                let shown = target::show(&base, path).0;
                lines.push(format!(
                    "{shown}:{}: {} {}",
                    decl.line, decl.kind, decl.name
                ));
            }
            if found.hits.is_empty() {
                lines.push(TEXT.none.clone());
            } else if found.matches > found.hits.len() {
                lines.push(fill(
                    &TEXT.more,
                    &[
                        ("max", &found.hits.len().to_string()),
                        ("count", &found.matches.to_string()),
                    ],
                ));
            }
            if found.skipped != 0 {
                lines.push(fill(
                    &TEXT.skipped,
                    &[("count", &found.skipped.to_string())],
                ));
            }
            if found.partial {
                lines.push(TEXT.partial.clone());
            }
            Ok(Output::head(&lines.join("\n")).with_details(json!({
                "matches": found.matches, "files": found.files, "partial": found.partial, "skipped": found.skipped
            })))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::testing::Project;

    #[tokio::test]
    async fn maps_declarations_and_ranks_exact_names_first() {
        let p = Project::new();
        p.write(
            "src/a.rs",
            "pub struct Parser;\npub async fn parse_more() {}\n",
        );
        p.write("src/b.py", "# note\nasync def parse(): pass\n");
        p.write("c.ts", "export interface Result {}\n");
        p.write("d.js", "export const start = () => 1;\n");
        let out = p.run(&Symbols, json!({})).await;
        for expected in [
            "src/a.rs:1: struct Parser",
            "src/b.py:2: def parse",
            "c.ts:1: interface Result",
            "d.js:1: const start",
        ] {
            assert!(out.content.contains(expected), "{}", out.content);
        }
        let out = p
            .run(&Symbols, json!({"path":"src", "query":"PARSE"}))
            .await;
        assert!(
            out.content.starts_with("src/b.py:2: def parse"),
            "{}",
            out.content
        );
        assert_eq!(out.details.unwrap()["matches"], 3);
    }

    #[tokio::test]
    async fn refreshes_edits_deletes_and_ignore_rules() {
        let p = Project::new();
        p.write("a.rs", "fn first() {}");
        p.write("b.rs", "fn second() {}");
        p.write("c.rs", "fn third() {}");
        assert_eq!(
            p.run(&Symbols, json!({})).await.details.unwrap()["matches"],
            3
        );
        p.write("a.rs", "fn renamed() {}");
        p.write(".ignore", "b.rs\n");
        io::fs::remove(&p.app.paths.project.join("c.rs")).unwrap();
        let out = p.run(&Symbols, json!({})).await;
        assert_eq!(out.details.unwrap()["matches"], 1, "{}", out.content);
        assert!(out.content.contains("renamed"));
        let check = p.check(&Symbols, &json!({"path":".."})).unwrap();
        assert_eq!(check.asks[0].permission, catalog::SEARCH.name);
        assert_eq!(check.asks[1].permission, catalog::EXTERNAL_DIRECTORY.name);
    }
}
