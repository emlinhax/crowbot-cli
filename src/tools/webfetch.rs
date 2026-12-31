use std::sync::LazyLock;

use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde_json::json;
use url::Url;

use super::{Check, Output, Refusal, Spec, Tool, ToolCx};
use crate::config::limits;
use crate::data;
use crate::io::fetch::FetchError;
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
}

#[derive(Deserialize)]
pub struct Args {
    url: String,
}

pub struct WebFetch;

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

/// A redirect is reported, not followed, so its target is asked for under its own host.
fn redirect(url: &Url, status: u16, location: Option<&str>) -> Option<String> {
    if !(300..400).contains(&status) {
        return None;
    }
    let target = url.join(location?).ok()?;
    Some(fill(
        &TEXT.redirect,
        &[("url", url.as_str()), ("location", target.as_str())],
    ))
}

/// Why a fetch brought back no page.
fn failure(url: &str, error: &FetchError) -> String {
    match error {
        FetchError::Challenge { .. } => fill(
            &TEXT.challenge,
            &[("url", url), ("error", &error.to_string())],
        ),
        FetchError::NeedsBrowser { .. } => fill(&TEXT.browser, &[("url", url)]),
        FetchError::Timeout => fill(&TEXT.slow, &[("url", url)]),
        FetchError::TooLong(_) | FetchError::Transport(_) => {
            fill(&TEXT.failed, &[("url", url), ("error", &error.to_string())])
        }
    }
}

/// Why a page that did arrive is not worth reading; `None` when it is.
fn refusal(url: &str, status: u16, firewall: bool) -> Option<String> {
    if status < 400 {
        return None;
    }
    let text = if firewall {
        &TEXT.firewall
    } else {
        &TEXT.status
    };
    Some(fill(text, &[("url", url), ("status", &status.to_string())]))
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
            let parsed = parse_url(&args.url)?;
            let url = parsed.as_str().to_owned();
            let page = cx
                .app
                .fetch
                .get(&url)
                .await
                .map_err(|e| failure(&url, &e))?;
            if let Some(moved) = redirect(&parsed, page.status, page.location.as_deref()) {
                return Ok(Output::ok(moved));
            }
            if let Some(why) = refusal(&url, page.status, page.firewall) {
                return Err(why);
            }
            let text = String::from_utf8_lossy(&page.body);
            let looks_html = text.trim_start().starts_with('<');
            let text = if looks_html {
                htmd::convert(&text).unwrap_or_else(|_| text.into_owned())
            } else {
                text.into_owned()
            };
            let mut read = Output::head(&text);
            if page.partial {
                let bytes = limits::get().http.fetch_max_bytes.value.to_string();
                read.content
                    .push_str(&fill(&TEXT.partial, &[("bytes", &bytes)]));
            }
            Ok(read.with_details(json!({
                "url": url,
                "final_url": page.url,
                "status": page.status,
                "fingerprint": page.fingerprint,
            })))
        })
    }
}

#[cfg(test)]
mod tests {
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

    #[test]
    fn a_redirect_names_its_target_instead_of_being_followed() {
        let url = Url::parse("https://docs.rs/x").unwrap();
        let text = redirect(&url, 301, Some("/y")).unwrap();
        assert!(text.contains("https://docs.rs/y"), "{text}");
        assert_eq!(redirect(&url, 200, Some("/y")), None);
        assert_eq!(redirect(&url, 302, None), None);
    }

    #[test]
    fn every_failure_says_what_happened_and_whether_to_retry() {
        let url = "https://example.com/doc";
        let challenge = FetchError::Challenge {
            tried: vec!["Chrome131".into(), "Chrome124".into()],
            last_status: 403,
        };
        let cases = [
            (challenge, "Cloudflare challenge"),
            (FetchError::NeedsBrowser { url: url.into() }, "real browser"),
            (FetchError::Timeout, "too long"),
            (
                FetchError::Transport("connection refused".into()),
                "connection refused",
            ),
        ];
        for (error, says) in cases {
            let text = failure(url, &error);
            assert!(text.contains(url), "{text}");
            assert!(text.contains(says), "{text}");
            assert!(!text.contains('{'), "unfilled placeholder: {text}");
        }
        assert!(
            failure(url, &FetchError::NeedsBrowser { url: url.into() }).contains("do not retry")
        );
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
    fn a_page_that_arrived_is_read_unless_its_status_says_otherwise() {
        let url = "https://example.com";
        assert_eq!(refusal(url, 200, false), None);
        assert_eq!(
            refusal(url, 404, false).as_deref(),
            Some("https://example.com answered HTTP 404.")
        );
        assert!(refusal(url, 403, true).unwrap().contains("firewall"));
    }
}
