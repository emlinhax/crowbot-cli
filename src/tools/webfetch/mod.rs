//! The `webfetch` tool: a page as Markdown. It is fetched (page.rs), and drawn by a browser
//! (browser.rs) when it has scripts or lets nothing else in, where one is installed.

mod browser;
mod page;

use std::sync::LazyLock;

use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde_json::Value;
use url::Url;

use super::{Check, Output, Refusal, Spec, Tool, ToolCx};
use crate::config::limits;
use crate::data;
use crate::permission::catalog;
use crate::permission::gate::Ask;
use crate::text::template::fill;

static SPEC: LazyLock<Spec> = super::spec!("webfetch");

static TEXT: LazyLock<Text> = data::load!("tools/webfetch.toml");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    failed: String,
    status: String,
    firewall: String,
    challenge: String,
    browser: String,
    slow: String,
    partial: String,
    redirect: String,
    invalid: String,
    undrawn: String,
    silent: String,
}

#[derive(Deserialize)]
pub struct Args {
    url: String,
}

pub struct WebFetch;

/// A page as one way of reading it brought it back.
#[derive(Default)]
struct Page {
    /// Markdown, or the text as it is when it was no HTML.
    text: String,
    /// It has scripts that were not run, so there may be more to it.
    scripted: bool,
    /// Only its start was read.
    partial: bool,
    details: Option<Value>,
}

/// Why there is no page, and whether a browser could change that.
struct Unread {
    why: String,
    needs_browser: bool,
}

/// Parsed as the client will parse it, so the host that is asked for is the host fetched.
fn parse_url(raw: &str) -> Result<Url, String> {
    let invalid = || fill(&TEXT.invalid, &[("url", raw.trim())]);
    let url = Url::parse(raw.trim()).map_err(|_| invalid())?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(invalid());
    }
    Ok(url)
}

/// What permission rules match: the host, and the port when one is given.
fn host(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default().to_lowercase();
    match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    }
}

impl Tool for WebFetch {
    type Args = Args;

    fn spec(&self) -> &Spec {
        &SPEC
    }

    fn check(&self, args: &Self::Args, _cx: &ToolCx<'_>) -> Result<Check, Refusal> {
        let url = parse_url(&args.url)?;
        Ok(
            Check::new(vec![Ask::new(catalog::WEBFETCH.name, host(&url))])
                .with_preview(url.as_str()),
        )
    }

    fn run<'a>(
        &'a self,
        args: Self::Args,
        cx: &'a ToolCx<'a>,
    ) -> BoxFuture<'a, Result<Output, String>> {
        Box::pin(async move {
            let url = parse_url(&args.url)?;
            let fetched = page::read(cx.app, &url).await;
            let drawn = match browser::find().filter(|_| wants_browser(&fetched)) {
                Some(program) => Some(browser::read(&program, &cx.app.paths.project, &url).await),
                None => None,
            };
            let (page, note) = better(fetched, drawn)?;
            let mut read = Output::head(&page.text);
            if page.partial {
                let bytes = limits::get().http.fetch_max_bytes.value.to_string();
                read.content
                    .push_str(&fill(&TEXT.partial, &[("bytes", &bytes)]));
            }
            read.content.push_str(&note);
            read.details = page.details;
            Ok(read)
        })
    }
}

/// Whether a browser would show more than was fetched: scripts draw the page, or it was kept from
/// anything else.
fn wants_browser(fetched: &Result<Page, Unread>) -> bool {
    match fetched {
        Ok(page) => page.scripted,
        Err(unread) => unread.needs_browser,
    }
}

/// The page to go by and a note to end it with: what the browser drew, else what was fetched.
fn better(
    fetched: Result<Page, Unread>,
    drawn: Option<Result<Page, String>>,
) -> Result<(Page, String), String> {
    match (fetched, drawn) {
        (_, Some(Ok(page))) | (Ok(page), None) => Ok((page, String::new())),
        (Ok(page), Some(Err(error))) => Ok((page, fill(&TEXT.undrawn, &[("error", &error)]))),
        (Err(unread), None) => Err(unread.why),
        (Err(unread), Some(Err(error))) => {
            let note = fill(&TEXT.undrawn, &[("error", &error)]);
            Err(format!("{}{note}", unread.why))
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn permission_is_per_host_as_the_client_reads_it() {
        let asked = |raw: &str| parse_url(raw).map(|u| host(&u)).ok();
        assert_eq!(asked("https://docs.rs/x?y=1").as_deref(), Some("docs.rs"));
        assert_eq!(
            asked("http://user@example.com:8080/a").as_deref(),
            Some("example.com:8080")
        );
        assert_eq!(asked("https://Docs.RS:443/").as_deref(), Some("docs.rs"));
        // A backslash ends the host for the client, so `docs.rs` here is only a path.
        assert_eq!(asked("https://evil\\@docs.rs/").as_deref(), Some("evil"));
        assert_eq!(asked("ftp://x"), None);
        assert_eq!(asked("not a url"), None);
    }

    #[tokio::test]
    async fn a_page_cut_while_downloading_says_so() {
        use axum::routing::get;

        let most = limits::get().http.fetch_max_bytes.value;
        let page = move |size: usize| get(move || async move { "x\n".repeat(size / 2) });
        let base = crate::testing::serve(|_| {
            axum::Router::new()
                .route("/fits", page(most))
                .route("/long", page(most + 2))
        })
        .await;
        let project = crate::tools::testing::Project::new();
        for (path, says) in [("fits", false), ("long", true)] {
            let url = format!("{base}/{path}");
            let out = project.run(&WebFetch, json!({"url": url})).await;
            assert!(!out.is_error, "{}", out.content);
            let noted = out.content.contains(&most.to_string());
            assert_eq!(noted, says, "{path}");
        }
    }

    #[test]
    fn what_a_browser_drew_wins_and_its_failure_leaves_what_was_fetched() {
        let page = |text: &str| Page {
            text: text.into(),
            ..Page::default()
        };
        let unread = || Unread {
            why: "challenged".into(),
            needs_browser: true,
        };
        let text = |got: Result<(Page, String), String>| got.map(|(page, note)| page.text + &note);
        assert_eq!(text(better(Ok(page("shell")), None)).unwrap(), "shell");
        let drawn = || Some(Ok(page("drawn")));
        assert_eq!(text(better(Ok(page("shell")), drawn())).unwrap(), "drawn");
        assert_eq!(text(better(Err(unread()), drawn())).unwrap(), "drawn");
        let failed = || Some(Err("it crashed".to_owned()));
        let kept = text(better(Ok(page("shell")), failed())).unwrap();
        assert!(
            kept.starts_with("shell\n") && kept.contains("it crashed"),
            "{kept}"
        );
        let lost = text(better(Err(unread()), failed())).unwrap_err();
        assert!(
            lost.starts_with("challenged\n") && lost.contains("it crashed"),
            "{lost}"
        );
        assert_eq!(text(better(Err(unread()), None)).unwrap_err(), "challenged");
    }
}
