//! GitHub's search API: repositories, code, issues and pull requests, commits and users. The
//! endpoint paths live in `data/endpoints.toml`, and what is shown for each hit in
//! `data/tools/github_search.toml`.

use std::sync::LazyLock;

use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

use super::{Check, Output, Refusal, Spec, Tool, ToolCx};
use crate::api::endpoints;
use crate::config::limits;
use crate::data;
use crate::io::env;
use crate::io::http::{self, Http, Method, Request};
use crate::permission::catalog;
use crate::permission::gate::Ask;
use crate::text::shorten;
use crate::text::template::fill;

static SPEC: LazyLock<Spec> = super::spec!("github_search");

static TEXT: LazyLock<Text> = data::load!("tools/github_search.toml");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    failed: String,
    http: String,
    http_no_message: String,
    bad_response: String,
    too_large: String,
    empty_query: String,
    bad_limit: String,
    bad_page: String,
    no_token: String,
    no_results: String,
    more: String,
    incomplete: String,
    lines: Lines,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Lines {
    repository: String,
    code: String,
    issue: String,
    commit: String,
    user: String,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Repositories,
    Code,
    Issues,
    Commits,
    Users,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Repositories => "repositories",
            Self::Code => "code",
            Self::Issues => "issues",
            Self::Commits => "commits",
            Self::Users => "users",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Args {
    query: String,
    #[serde(default)]
    kind: Option<Kind>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    page: Option<usize>,
}

struct Query {
    text: String,
    kind: Kind,
    limit: usize,
    page: usize,
}

pub struct GithubSearch;

/// Validates and normalizes the arguments; the schema checks types, this checks what a type
/// cannot say (not empty, positive and capped).
fn query_of(args: &Args) -> Result<Query, String> {
    let text = args.query.trim().to_owned();
    if text.is_empty() {
        return Err(TEXT.empty_query.clone());
    }
    let max = limits::get().tools.max_results.value;
    let limit = args
        .limit
        .unwrap_or(limits::get().tools.github_search_results.value);
    if !(1..=max).contains(&limit) {
        return Err(fill(&TEXT.bad_limit, &[("max", &max.to_string())]));
    }
    let page = args.page.unwrap_or(1);
    if page == 0 {
        return Err(TEXT.bad_page.clone());
    }
    Ok(Query {
        text,
        kind: args.kind.unwrap_or(Kind::Repositories),
        limit,
        page,
    })
}

/// The host permission rules match for the configured GitHub API origin.
fn github_host() -> String {
    let base = endpoints::origin("github");
    Url::parse(&base)
        .map(|url| http::host(&url))
        .unwrap_or_else(|_| "*".to_owned())
}

impl Tool for GithubSearch {
    type Args = Args;

    fn spec(&self) -> &Spec {
        &SPEC
    }

    fn check(&self, args: &Self::Args, _cx: &ToolCx<'_>) -> Result<Check, Refusal> {
        query_of(args).map_err(Refusal::InvalidArgs)?;
        Ok(Check::new(vec![Ask::new(
            catalog::GITHUB.name,
            github_host(),
        )]))
    }

    fn run<'a>(
        &'a self,
        args: Self::Args,
        cx: &'a ToolCx<'a>,
    ) -> BoxFuture<'a, Result<Output, String>> {
        Box::pin(async move {
            let query = query_of(&args)?;
            let base = endpoints::origin("github");
            let token = env::var("GITHUB_TOKEN").or_else(|| env::var("GH_TOKEN"));
            search(&cx.app.http, &base, &query, token.as_deref()).await
        })
    }
}

async fn search(
    http: &Http,
    base: &str,
    query: &Query,
    token: Option<&str>,
) -> Result<Output, String> {
    let endpoint = endpoints::get("github_search");
    let path = endpoints::path(endpoint, &[("kind", query.kind.name())]);
    let mut url = Url::parse(&format!("{base}{path}"))
        .map_err(|e| fill(&TEXT.failed, &[("error", &e.to_string())]))?;
    url.query_pairs_mut()
        .append_pair("q", &query.text)
        .append_pair("per_page", &query.limit.to_string())
        .append_pair("page", &query.page.to_string());
    let accept = match query.kind {
        Kind::Code => "application/vnd.github.text-match+json",
        _ => "application/vnd.github+json",
    };
    let headers = [("Accept", accept), ("X-GitHub-Api-Version", "2022-11-28")];
    let timeout = limits::get().tools.github_search_timeout_secs.secs();
    let cap = limits::get().tools.capture_bytes.value;
    let (head, body) = http
        .send_limited(
            Request {
                method: Method::Get,
                url: url.to_string(),
                bearer: token.map(str::to_owned),
                headers: &headers,
                json: None,
                timeout,
            },
            cap,
        )
        .await
        .map_err(|e| fill(&TEXT.failed, &[("error", &e.to_string())]))?;
    let status = head.status;
    let too_large = || fill(&TEXT.too_large, &[("max", &cap.to_string())]);
    if !(200..300).contains(&status) {
        let payload = body
            .as_deref()
            .and_then(|bytes| serde_json::from_slice::<Value>(bytes).ok());
        let message = payload
            .as_ref()
            .and_then(|v| v.get("message"))
            .and_then(Value::as_str)
            .map(|message| shorten::bytes(message, limits::get().tools.max_bytes.value));
        let mut why = match message.as_deref() {
            Some(message) => fill(
                &TEXT.http,
                &[("status", &status.to_string()), ("message", message)],
            ),
            None => fill(&TEXT.http_no_message, &[("status", &status.to_string())]),
        };
        if body.is_none() {
            why.push('\n');
            why.push_str(&too_large());
        }
        if token.is_none() && matches!(status, 401 | 403) {
            why.push('\n');
            why.push_str(&TEXT.no_token);
        }
        return Err(why);
    }
    let body = body.ok_or_else(too_large)?;
    let payload: Value = serde_json::from_slice(&body)
        .map_err(|e| fill(&TEXT.bad_response, &[("error", &e.to_string())]))?;
    let items = payload["items"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let total = payload["total_count"]
        .as_u64()
        .unwrap_or(items.len() as u64);
    let items = &items[..items.len().min(query.limit)];
    let incomplete = payload["incomplete_results"].as_bool().unwrap_or(false);
    let details = json!({
        "kind": query.kind.name(),
        "total": total,
        "page": query.page,
        "results": items.len(),
    });
    let excerpt = limits::get().tools.github_search_excerpt_chars.value;
    let mut lines: Vec<String> = items
        .iter()
        .map(|item| line_for(query.kind, item, excerpt))
        .collect();
    if items.is_empty() {
        lines.push(fill(
            &TEXT.no_results,
            &[("kind", query.kind.name()), ("query", &query.text)],
        ));
    } else if total > items.len() as u64 {
        lines.push(fill(
            &TEXT.more,
            &[
                ("shown", &items.len().to_string()),
                ("total", &total.to_string()),
                ("kind", query.kind.name()),
                ("page", &query.page.to_string()),
            ],
        ));
    }
    let mut out = Output::head(&lines.join("\n"));
    if incomplete {
        out.content.push('\n');
        out.content.push_str(&TEXT.incomplete);
    }
    Ok(out.with_details(details))
}

fn line_for(kind: Kind, item: &Value, excerpt: usize) -> String {
    match kind {
        Kind::Repositories => {
            let description = one_line(field(item, "description"));
            let description = if description.is_empty() {
                "no description".to_owned()
            } else {
                shorten::line(&description, excerpt)
            };
            let stars = item["stargazers_count"].as_u64().unwrap_or(0).to_string();
            let language = field(item, "language");
            let language = if language.is_empty() {
                String::new()
            } else {
                format!(", {language}")
            };
            let updated = date_only(field(item, "pushed_at"));
            let updated = if updated.is_empty() {
                "unknown".to_owned()
            } else {
                updated
            };
            fill(
                &TEXT.lines.repository,
                &[
                    ("name", field(item, "full_name")),
                    ("description", &description),
                    ("stars", &stars),
                    ("language", &language),
                    ("updated", &updated),
                    ("url", field(item, "html_url")),
                ],
            )
        }
        Kind::Code => {
            let repo = item["repository"]["full_name"].as_str().unwrap_or_default();
            let fragment = item["text_matches"]
                .as_array()
                .and_then(|matches| matches.first())
                .and_then(|m| m.get("fragment"))
                .and_then(Value::as_str)
                .map(one_line)
                .unwrap_or_default();
            let fragment = if fragment.is_empty() {
                String::new()
            } else {
                format!("\n  {}", shorten::line(&fragment, excerpt))
            };
            fill(
                &TEXT.lines.code,
                &[
                    ("repo", repo),
                    ("path", field(item, "path")),
                    ("url", field(item, "html_url")),
                    ("fragment", &fragment),
                ],
            )
        }
        Kind::Issues => {
            let repo = repo_of(item);
            let number = item["number"]
                .as_u64()
                .map(|n| n.to_string())
                .unwrap_or_default();
            let pull = if item.get("pull_request").is_some() {
                ", PR"
            } else {
                ""
            };
            let title = one_line(field(item, "title"));
            fill(
                &TEXT.lines.issue,
                &[
                    ("repo", &repo),
                    ("number", &number),
                    ("state", field(item, "state")),
                    ("pull", pull),
                    ("title", &title),
                    ("url", field(item, "html_url")),
                ],
            )
        }
        Kind::Commits => {
            let full = field(item, "sha");
            let sha = full.get(..7).unwrap_or(full);
            let commit = &item["commit"];
            let message = commit["message"].as_str().unwrap_or_default();
            let title = one_line(message.lines().next().unwrap_or_default());
            let repo = item["repository"]["full_name"].as_str().unwrap_or_default();
            let author = commit["author"]["name"]
                .as_str()
                .or_else(|| item["author"]["login"].as_str())
                .unwrap_or_default();
            let date = date_only(commit["author"]["date"].as_str().unwrap_or_default());
            let meta: Vec<&str> = [author, &date]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect();
            let meta = if meta.is_empty() {
                String::new()
            } else {
                format!(" ({})", meta.join(", "))
            };
            fill(
                &TEXT.lines.commit,
                &[
                    ("repo", repo),
                    ("sha", sha),
                    ("title", &title),
                    ("meta", &meta),
                    ("url", field(item, "html_url")),
                ],
            )
        }
        Kind::Users => {
            let kind = field(item, "type");
            let kind = if kind.is_empty() { "User" } else { kind };
            fill(
                &TEXT.lines.user,
                &[
                    ("login", field(item, "login")),
                    ("kind", kind),
                    ("url", field(item, "html_url")),
                ],
            )
        }
    }
}

fn field<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn date_only(date: &str) -> String {
    date.get(..10).unwrap_or(date).to_owned()
}

/// `owner/name` from an issue's `repository_url`, or from its page URL.
fn repo_of(issue: &Value) -> String {
    if let Some(repo) = field(issue, "repository_url").split("/repos/").nth(1) {
        return repo.trim_matches('/').to_owned();
    }
    let Ok(url) = Url::parse(field(issue, "html_url")) else {
        return String::new();
    };
    let parts: Vec<&str> = url.path_segments().into_iter().flatten().collect();
    parts
        .get(..2)
        .map(|parts| parts.join("/"))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::extract::{Query as AxumQuery, State};
    use axum::response::IntoResponse;
    use axum::routing::get;
    use serde_json::json;

    use super::*;
    use crate::tools::testing::Project;

    type Seen = Arc<std::sync::Mutex<Vec<(String, String, String)>>>;

    fn args(value: Value) -> Result<Query, String> {
        let args: Args = serde_json::from_value(value).map_err(|e| e.to_string())?;
        query_of(&args)
    }

    #[test]
    fn arguments_are_validated_and_defaulted() {
        let q = args(json!({"query": "  rust async  "})).unwrap();
        assert_eq!(q.text, "rust async");
        assert_eq!(q.kind, Kind::Repositories);
        assert_eq!(q.limit, limits::get().tools.github_search_results.value);
        assert_eq!(q.page, 1);
        let q = args(json!({"query": "x", "kind": "code", "limit": 5, "page": 2})).unwrap();
        assert_eq!(q.kind, Kind::Code);
        assert_eq!((q.limit, q.page), (5, 2));
        assert!(args(json!({"query": "  "})).is_err());
        assert!(args(json!({"query": "x", "limit": 0})).is_err());
        let huge = limits::get().tools.max_results.value + 1;
        assert!(args(json!({"query": "x", "limit": huge})).is_err());
        assert!(args(json!({"query": "x", "page": 0})).is_err());
        assert!(args(json!({"query": "x", "kind": "topics"})).is_err());
    }

    #[test]
    fn check_asks_for_the_github_host_and_rejects_bad_arguments() {
        let project = Project::new();
        let tool = GithubSearch;
        let check = project.check(&tool, &json!({"query": "rust"})).unwrap();
        assert_eq!(check.asks.len(), 1);
        assert_eq!(check.asks[0].permission, catalog::GITHUB.name);
        assert_eq!(check.asks[0].patterns, [github_host()]);
        assert!(project.check(&tool, &json!({"query": ""})).is_err());
    }

    #[test]
    fn results_of_each_kind_render_with_their_key_fields() {
        let excerpt = limits::get().tools.github_search_excerpt_chars.value;
        let repo = line_for(
            Kind::Repositories,
            &json!({
                "full_name": "owner/repo",
                "description": "A useful\nproject",
                "stargazers_count": 42,
                "language": "Rust",
                "pushed_at": "2026-12-30T12:00:00Z",
                "html_url": "https://github.com/owner/repo"
            }),
            excerpt,
        );
        assert!(repo.contains("owner/repo"), "{repo}");
        assert!(repo.contains("A useful project"), "{repo}");
        assert!(repo.contains("42 stars, Rust"), "{repo}");
        assert!(repo.contains("2026-12-30"), "{repo}");
        let code = line_for(
            Kind::Code,
            &json!({
                "path": "src/lib.rs",
                "html_url": "https://github.com/owner/repo/blob/main/src/lib.rs",
                "repository": {"full_name": "owner/repo"},
                "text_matches": [{"fragment": "fn\nmain() {}"}]
            }),
            excerpt,
        );
        assert!(code.contains("owner/repo:src/lib.rs"), "{code}");
        assert!(code.contains("fn main() {}"), "{code}");
        let issue = line_for(
            Kind::Issues,
            &json!({
                "number": 7,
                "title": "Fix it",
                "state": "open",
                "repository_url": "https://api.github.com/repos/owner/repo",
                "html_url": "https://github.com/owner/repo/issues/7",
                "pull_request": {}
            }),
            excerpt,
        );
        assert!(issue.contains("owner/repo#7 [open, PR] Fix it"), "{issue}");
        let commit = line_for(
            Kind::Commits,
            &json!({
                "sha": "1234567890abcdef",
                "html_url": "https://github.com/owner/repo/commit/1234567890abcdef",
                "repository": {"full_name": "owner/repo"},
                "commit": {
                    "message": "Add it\n\nDetails",
                    "author": {"name": "Dev", "date": "2026-12-30T12:00:00Z"}
                }
            }),
            excerpt,
        );
        assert!(
            commit.contains("owner/repo@1234567 Add it (Dev, 2026-12-30)"),
            "{commit}"
        );
        let user = line_for(
            Kind::Users,
            &json!({"login": "octocat", "type": "User", "html_url": "https://github.com/octocat"}),
            excerpt,
        );
        assert!(user.contains("octocat (User)"), "{user}");
    }

    async fn fake(
        State(captured): State<Seen>,
        AxumQuery(query): AxumQuery<std::collections::HashMap<String, String>>,
        headers: axum::http::HeaderMap,
    ) -> impl IntoResponse {
        captured.lock().unwrap().push((
            headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_owned(),
            query.get("q").cloned().unwrap_or_default(),
            query.get("page").cloned().unwrap_or_default(),
        ));
        axum::Json(json!({
            "total_count": 2,
            "incomplete_results": false,
            "items": [{
                "full_name": "owner/repo",
                "description": "desc",
                "stargazers_count": 1,
                "language": "Rust",
                "pushed_at": "2026-12-30T00:00:00Z",
                "html_url": "https://github.com/owner/repo"
            }]
        }))
    }

    #[tokio::test]
    async fn search_queries_the_endpoint_with_the_token_and_renders_hits() {
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let state = captured.clone();
        let base = crate::testing::serve(move |_| {
            axum::Router::new()
                .route("/search/{kind}", get(fake))
                .with_state(state.clone())
        })
        .await;
        let q = Query {
            text: "rust async".into(),
            kind: Kind::Repositories,
            limit: 5,
            page: 2,
        };
        let http = Http::new(std::time::Duration::from_secs(2)).unwrap();
        let out = search(&http, &base, &q, Some("secret")).await.unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("owner/repo"), "{}", out.content);
        assert!(out.content.contains("Showing 1 of 2"), "{}", out.content);
        let seen = captured.lock().unwrap().clone();
        assert_eq!(seen[0].0, "Bearer secret");
        assert_eq!(seen[0].1, "rust async");
        assert_eq!(seen[0].2, "2");
    }

    #[tokio::test]
    async fn oversized_replies_are_not_parsed_as_json_and_keep_error_status_and_auth_hint() {
        let cap = limits::get().tools.capture_bytes.value;
        for status in [
            axum::http::StatusCode::OK,
            axum::http::StatusCode::FORBIDDEN,
        ] {
            let base = crate::testing::serve(|_| {
                axum::Router::new().route(
                    "/search/{kind}",
                    get(move || async move { (status, " ".repeat(cap + 1)) }),
                )
            })
            .await;
            let http = Http::new(std::time::Duration::from_secs(2)).unwrap();
            let query = args(json!({"query": "x"})).unwrap();
            let Err(why) = search(&http, &base, &query, None).await else {
                panic!("accepted an oversized response");
            };
            assert!(why.contains(&format!("exceeded {cap} bytes")), "{why}");
            assert!(!why.contains("not JSON"), "{why}");
            if status.is_client_error() {
                assert!(
                    why.contains("HTTP 403") && why.contains("GITHUB_TOKEN"),
                    "{why}"
                );
            }
        }
    }

    #[tokio::test]
    async fn an_error_keeps_githubs_message_and_hints_a_token_when_missing() {
        let base = crate::testing::serve(|_| {
            axum::Router::new().route(
                "/search/{kind}",
                get(|| async {
                    (
                        axum::http::StatusCode::FORBIDDEN,
                        axum::Json(json!({"message": "API rate limit exceeded"})),
                    )
                }),
            )
        })
        .await;
        let q = Query {
            text: "x".into(),
            kind: Kind::Code,
            limit: 10,
            page: 1,
        };
        let http = Http::new(std::time::Duration::from_secs(2)).unwrap();
        let err = match search(&http, &base, &q, None).await {
            Err(err) => err,
            Ok(out) => panic!("unexpected success: {}", out.content),
        };
        assert!(err.contains("HTTP 403: API rate limit exceeded"), "{err}");
        assert!(err.contains("GITHUB_TOKEN"), "{err}");
    }
}
