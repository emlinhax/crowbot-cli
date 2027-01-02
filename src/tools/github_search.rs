//! The `github_search` tool: GitHub's search API. What can be found, and what of a hit is shown,
//! is data/tools/github_search.toml.

use std::collections::BTreeMap;
use std::sync::LazyLock;
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Check, Output, Refusal, Spec, Tool, ToolCx};
use crate::api::endpoints;
use crate::config::limits;
use crate::data;
use crate::io;
use crate::io::http::{Http, Request};
use crate::permission::catalog;
use crate::permission::gate::Ask;
use crate::text::shorten;
use crate::text::template::fill;

static DATA: LazyLock<Data> = data::load!("tools/github_search.toml");

static SPEC: LazyLock<Spec> = LazyLock::new(|| {
    // What a search would be refused for want of a token is not offered.
    spec_for(token().is_some())
});

fn spec_for(token: bool) -> Spec {
    let offered = || DATA.kinds.iter().filter(|(_, k)| token || !k.needs_token);
    let kinds: Vec<&str> = offered().map(|(name, _)| name.as_str()).collect();
    let mut description = fill(
        data::raw!("tools/github_search.md").trim_end(),
        &[("kinds", &kinds.join(", "))],
    );
    for note in offered().filter_map(|(_, k)| k.note.as_ref()) {
        description.push_str(&format!(" {note}"));
    }
    let schema = data::raw!("tools/github_search.schema.json");
    let mut spec = Spec::load("github_search", &description, schema);
    spec.parameters["properties"]["kind"]["enum"] = json!(kinds);
    spec
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Data {
    tokens: Vec<String>,
    accept: String,
    text: Text,
    kinds: BTreeMap<String, Kind>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    with_token: String,
    empty: String,
    unknown_kind: String,
    failed: String,
    status: String,
    needs_token: String,
    none: String,
    more: String,
    incomplete: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Kind {
    /// GitHub answers it only with a token.
    #[serde(default)]
    needs_token: bool,
    /// What the model is told of it.
    #[serde(default)]
    note: Option<String>,
    line: Vec<String>,
    /// Where in a hit each field is, as a JSON pointer.
    fields: BTreeMap<String, String>,
}

#[derive(Deserialize)]
pub struct Args {
    kind: String,
    query: String,
    #[serde(default)]
    page: Option<u32>,
}

/// GitHub's answer to a search.
#[derive(Deserialize)]
struct Found {
    total_count: u64,
    #[serde(default)]
    incomplete_results: bool,
    items: Vec<Value>,
}

pub struct GithubSearch;

fn kinds() -> Vec<&'static str> {
    DATA.kinds.keys().map(String::as_str).collect()
}

/// The first of the token variables that is set: its name and the token.
fn token() -> Option<(&'static str, String)> {
    first_token(io::env::var)
}

/// One kept in a file or a CI secret can bring its line end, which no header may hold.
fn first_token(var: impl Fn(&str) -> Option<String>) -> Option<(&'static str, String)> {
    let set = |name: &'static String| {
        let token = var(name)?.trim().to_owned();
        (!token.is_empty()).then_some((name.as_str(), token))
    };
    DATA.tokens.iter().find_map(set)
}

impl Tool for GithubSearch {
    type Args = Args;

    fn spec(&self) -> &Spec {
        &SPEC
    }

    fn check(&self, args: &Args, _cx: &ToolCx<'_>) -> Result<Check, Refusal> {
        if !DATA.kinds.contains_key(&args.kind) {
            let vars = [("kind", args.kind.as_str()), ("kinds", &kinds().join(", "))];
            return Err(Refusal::InvalidArgs(fill(&DATA.text.unknown_kind, &vars)));
        }
        if args.query.trim().is_empty() {
            return Err(Refusal::InvalidArgs(DATA.text.empty.clone()));
        }
        let mut preview = format!("{}: {}", args.kind, args.query.trim());
        if let Some((name, _)) = token() {
            let with = fill(&DATA.text.with_token, &[("token", name)]);
            preview.push_str(&format!("\n{with}"));
        }
        let asks = vec![Ask::new(catalog::GITHUB.name, args.kind.clone())];
        Ok(Check::new(asks).with_preview(preview))
    }

    fn run<'a>(&'a self, args: Args, cx: &'a ToolCx<'a>) -> BoxFuture<'a, Result<Output, String>> {
        Box::pin(async move {
            let token = token().map(|(_, token)| token);
            let page = args.page.unwrap_or(1).max(1);
            let found = search(&cx.app.http, &url(&args, page), token).await?;
            let kind = &DATA.kinds[&args.kind];
            let lines: Vec<String> = found.items.iter().map(|hit| line(kind, hit)).collect();
            let mut said = match lines.is_empty() {
                true => fill(
                    &DATA.text.none,
                    &[("kind", &args.kind), ("query", args.query.trim())],
                ),
                false => lines.join("\n"),
            };
            if found.total_count > lines.len() as u64 {
                let more = fill(
                    &DATA.text.more,
                    &[
                        ("shown", &lines.len().to_string()),
                        ("total", &found.total_count.to_string()),
                        ("page", &page.to_string()),
                    ],
                );
                said.push_str(&format!("\n{more}"));
            }
            if found.incomplete_results {
                said.push_str(&format!("\n{}", DATA.text.incomplete));
            }
            Ok(Output::ok(said).with_details(json!({"hits": found.total_count})))
        })
    }
}

fn url(args: &Args, page: u32) -> String {
    let query: String =
        url::form_urlencoded::byte_serialize(args.query.trim().as_bytes()).collect();
    let hits = limits::get().github.hits.value;
    endpoints::url(
        endpoints::get("github_search"),
        &[
            ("kind", &args.kind),
            ("query", &query),
            ("hits", &hits.to_string()),
            ("page", &page.to_string()),
        ],
    )
}

async fn search(http: &Http, url: &str, token: Option<String>) -> Result<Found, String> {
    let failed = |error: &str| fill(&DATA.text.failed, &[("error", error)]);
    let keyless = token.is_none();
    let answer = http
        .send(Request {
            method: endpoints::get("github_search").method,
            url: url.to_owned(),
            bearer: token,
            headers: &[("accept", &DATA.accept)],
            json: None,
            timeout: Duration::from_secs(limits::get().http.fetch_timeout_secs.value),
        })
        .await
        .map_err(|e| failed(&e.to_string()))?;
    let status = answer.head.status;
    if status == 200 {
        return serde_json::from_slice(&answer.body).map_err(|e| failed(&e.to_string()));
    }
    if keyless && matches!(status, 401 | 403 | 429) {
        let tokens = DATA.tokens.join(" or ");
        let vars = [("status", status.to_string()), ("tokens", tokens)];
        return Err(fill(
            &DATA.text.needs_token,
            &vars.each_ref().map(|(k, v)| (*k, v.as_str())),
        ));
    }
    let body: Value = serde_json::from_slice(&answer.body).unwrap_or_default();
    let message = body["message"].as_str().unwrap_or_default();
    let vars = [
        ("status", status.to_string()),
        ("message", one_line(message)),
    ];
    Err(fill(
        &DATA.text.status,
        &vars.each_ref().map(|(k, v)| (*k, v.as_str())),
    ))
}

/// A hit as its kind words it, leaving out the parts it has no field for.
fn line(kind: &Kind, hit: &Value) -> String {
    let fields: Vec<(&str, String)> = kind
        .fields
        .iter()
        .filter_map(|(name, at)| Some((name.as_str(), text(hit.pointer(at)?)?)))
        .collect();
    let has = |name: &String| fields.iter().any(|(n, _)| n == name);
    let missing: Vec<String> = (kind.fields.keys().filter(|name| !has(name)))
        .map(|name| format!("{{{name}}}"))
        .collect();
    let vars: Vec<(&str, &str)> = fields.iter().map(|(n, v)| (*n, v.as_str())).collect();
    kind.line
        .iter()
        .filter(|part| !missing.iter().any(|m| part.contains(m)))
        .map(|part| fill(part, &vars))
        .collect::<Vec<_>>()
        .join(" · ")
}

fn text(value: &Value) -> Option<String> {
    let text = match value {
        Value::String(s) => one_line(s),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    };
    (!text.is_empty()).then_some(text)
}

fn one_line(text: &str) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    shorten::line(&words.join(" "), limits::get().github.field_chars.value)
}

#[cfg(test)]
mod tests {
    use axum::Router;
    use axum::http::{HeaderMap, StatusCode, Uri};
    use axum::routing::get;

    use super::*;
    use crate::tools::testing::Project;

    #[test]
    fn code_is_offered_only_with_a_token() {
        for token in [true, false] {
            let spec = spec_for(token);
            let kinds = spec.parameters["properties"]["kind"]["enum"].as_array();
            assert_eq!(kinds.unwrap().contains(&json!("code")), token);
            assert_eq!(spec.description.contains("Code is searched"), token);
        }
    }

    #[test]
    fn a_tokens_line_end_is_left_out_and_a_blank_one_is_none() {
        let set = |github: &'static str| {
            first_token(move |name| {
                let value = if name == "GITHUB_TOKEN" {
                    github
                } else {
                    "two"
                };
                Some(value.to_owned())
            })
        };
        assert_eq!(set("one\n"), Some(("GITHUB_TOKEN", "one".to_owned())));
        assert_eq!(set(" \n"), Some(("GH_TOKEN", "two".to_owned())));
    }

    #[test]
    fn every_part_of_a_line_names_fields_its_kind_has() {
        for (name, kind) in &DATA.kinds {
            let hit = kind.fields.values().fold(json!({}), |mut hit, at| {
                let mut value = json!("here");
                for key in at.split('/').skip(1).collect::<Vec<_>>().into_iter().rev() {
                    value = match key.parse::<usize>() {
                        Ok(_) => json!([value]),
                        Err(_) => json!({ key: value }),
                    };
                }
                merge(&mut hit, value);
                hit
            });
            let line = line(kind, &hit);
            assert!(!line.contains('{'), "{name}: {line}");
            assert_eq!(line.split(" · ").count(), kind.line.len(), "{name}: {line}");
        }
    }

    fn merge(into: &mut Value, from: Value) {
        match (into, from) {
            (Value::Object(into), Value::Object(from)) => {
                for (key, value) in from {
                    merge(into.entry(key).or_insert(Value::Null), value);
                }
            }
            (into, from) => *into = from,
        }
    }

    #[test]
    fn a_hit_is_one_line_without_what_it_does_not_have() {
        let hit = json!({"full_name": "a/b", "stargazers_count": 7, "language": null,
            "description": "Two\n lines", "html_url": "https://github.com/a/b"});
        let said = line(&DATA.kinds["repositories"], &hit);
        assert_eq!(said, "a/b · 7 stars · Two lines · https://github.com/a/b");
    }

    #[tokio::test]
    async fn a_refusal_without_a_token_says_how_to_have_one() {
        let base = crate::testing::serve(|_| {
            Router::new().route(
                "/search/code",
                get(|headers: HeaderMap, uri: Uri| async move {
                    match headers.get("authorization").map(|v| v.to_str().unwrap()) {
                        None => (StatusCode::UNAUTHORIZED, "{}".to_owned()),
                        Some("Bearer good") => {
                            let hit = json!({"path": uri.query().unwrap()});
                            let found = json!({"total_count": 1, "items": [hit]});
                            (StatusCode::OK, found.to_string())
                        }
                        Some(_) => (
                            StatusCode::UNAUTHORIZED,
                            json!({"message": "Bad credentials"}).to_string(),
                        ),
                    }
                }),
            )
        })
        .await;
        let project = Project::new();
        let args = Args {
            kind: "code".into(),
            query: "a b&c repo:x/y".into(),
            page: None,
        };
        let path = url(&args, 1).split_once("/search/").unwrap().1.to_owned();
        let url = format!("{base}/search/{path}");
        let search = |token: Option<&str>| {
            let token = token.map(str::to_owned);
            let (http, url) = (&project.app.http, &url);
            async move { search(http, url, token).await }
        };
        let found = search(Some("good")).await.ok().unwrap();
        let asked = found.items[0]["path"].as_str().unwrap();
        assert!(
            asked.starts_with("q=a+b%26c+repo%3Ax%2Fy&per_page="),
            "{asked}"
        );
        let keyless = search(None).await.err().unwrap();
        assert!(keyless.contains("GITHUB_TOKEN or GH_TOKEN"), "{keyless}");
        let refused = search(Some("stale")).await.err().unwrap();
        assert_eq!(refused, "GitHub answered HTTP 401: Bad credentials");
    }
}
