use std::sync::LazyLock;

use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde_json::json;
use url::Url;

use super::{Check, Output, Refusal, Spec, Tool, ToolCx};
use crate::config::limits;
use crate::data;
use crate::io::fetch::FetchError;
use crate::io::http::host;
use crate::io::proc::{self, Program};
use crate::permission::catalog;
use crate::permission::gate::Ask;
use crate::text::template::fill;

static SPEC: LazyLock<Spec> = super::spec!("obscura");

static TEXT: LazyLock<Text> = data::load!("tools/obscura.toml");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    failed: String,
    status: String,
    firewall: String,
    challenge: String,
    browser: String,
    slow: String,
    redirect: String,
    invalid: String,
    partial: String,
    partial_unknown: String,
}

#[derive(Deserialize)]
pub struct Args {
    url: String,
}

pub struct Obscura;

/// Parsed as the client will parse it, so the host that is asked for is the host fetched.
fn parse_url(raw: &str) -> Result<Url, String> {
    let invalid = || fill(&TEXT.invalid, &[("url", raw.trim())]);
    let url = Url::parse(raw.trim()).map_err(|_| invalid())?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(invalid());
    }
    Ok(url)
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
        FetchError::Transport(why) => fill(&TEXT.failed, &[("url", url), ("error", why)]),
        FetchError::TooLarge { .. } => {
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

impl Tool for Obscura {
    type Args = Args;

    fn spec(&self) -> &Spec {
        &SPEC
    }

    fn check(&self, args: &Self::Args, _cx: &ToolCx<'_>) -> Result<Check, Refusal> {
        let url = parse_url(&args.url)?;
        Ok(
            Check::new(vec![Ask::new(catalog::OBSCURA.name, host(&url))])
                .with_preview(url.as_str()),
        )
    }

    fn run<'a>(
        &'a self,
        args: Self::Args,
        cx: &'a ToolCx<'a>,
    ) -> BoxFuture<'a, Result<Output, String>> {
        Box::pin(async move {
            let limits = &limits::get().tools;
            let parsed = parse_url(&args.url)?;
            let url = parsed.as_str().to_owned();
            if let Some(obscura) = proc::which("obscura") {
                return obscura_fetch(&obscura, &url, cx).await;
            }
            let fetch = cx
                .app
                .fetch()
                .map_err(|e| failure(&url, &FetchError::Transport(e)))?;
            let page = fetch
                .get(&url, limits.obscura_max_bytes.value)
                .await
                .map_err(|e| failure(&url, &e))?;
            if let Some(moved) = redirect(&parsed, page.status, page.location.as_deref()) {
                return Ok(Output::ok(moved));
            }
            if let Some(why) = refusal(&url, page.status, page.firewall) {
                return Err(why);
            }
            Ok(
                page_output(&page.body, page.total_bytes, true).with_details(json!({
                    "url": url,
                    "final_url": page.url,
                    "status": page.status,
                    "fingerprint": page.fingerprint,
                })),
            )
        })
    }
}

/// Fetches with obscura's headless browser when it is installed: JavaScript runs and the page is
/// printed as Markdown. crowbot's per-host permission gate is the boundary; local dev servers
/// were fetchable through cffetch before, so obscura's own private-network block is lifted.
async fn obscura_fetch(
    program: &std::path::Path,
    url: &str,
    cx: &ToolCx<'_>,
) -> Result<Output, String> {
    let limits = &limits::get();
    let argv = obscura_args(url, limits.http.fetch_timeout_secs.value);
    let fail = |error: &str| fill(&TEXT.failed, &[("url", url), ("error", error)]);
    let cap = limits
        .tools
        .obscura_max_bytes
        .value
        .min(limits.tools.capture_bytes.value);
    let captured = proc::capture(
        &Program {
            program,
            args: &argv,
            cwd: &cx.app.paths.project,
            env: &[],
            unset: &[],
            timeout: limits.tools.obscura_timeout_secs.secs(),
        },
        cap,
    )
    .await
    .map_err(|e| fail(&e.to_string()))?;
    if !captured.ok() {
        let stderr = captured.diagnostic();
        let why = stderr
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("obscura exited with an error")
            .trim();
        return Err(fail(why));
    }
    Ok(
        page_output(&captured.stdout, Some(captured.stdout_bytes), false).with_details(json!({
            "url": url,
            "browser": "obscura",
        })),
    )
}

fn page_output(bytes: &[u8], total: Option<usize>, convert_html: bool) -> Output {
    let partial = total != Some(bytes.len());
    let bytes = if partial
        && let Err(e) = str::from_utf8(bytes)
        && e.error_len().is_none()
    {
        &bytes[..e.valid_up_to()]
    } else {
        bytes
    };
    let text = String::from_utf8_lossy(bytes);
    let text = if convert_html && text.trim_start().starts_with('<') {
        htmd::convert(&text).unwrap_or_else(|_| text.into_owned())
    } else {
        text.into_owned()
    };
    if !partial {
        return Output::head(&text);
    }
    let limits = &limits::get().tools;
    let cut = crate::text::truncate::cut(
        &text,
        crate::text::truncate::Keep::Head,
        limits.max_lines.value,
        limits.max_bytes.value,
    );
    let kept = bytes.len().to_string();
    let note = match total {
        Some(total) => fill(
            &TEXT.partial,
            &[("kept", &kept), ("total", &total.to_string())],
        ),
        None => fill(&TEXT.partial_unknown, &[("kept", &kept)]),
    };
    Output::ok(format!("{}\n\n{note}", cut.text))
}

fn obscura_args(url: &str, timeout_secs: u64) -> Vec<String> {
    vec![
        "fetch".to_owned(),
        url.to_owned(),
        "--dump".to_owned(),
        "markdown".to_owned(),
        "--quiet".to_owned(),
        "--timeout".to_owned(),
        timeout_secs.to_string(),
        "--allow-private-network".to_owned(),
    ]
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

    #[test]
    fn a_partial_page_ends_on_a_character_boundary_and_keeps_the_note_after_display_cuts() {
        let page = "hié";
        let out = page_output(&page.as_bytes()[..3], Some(page.len()), false);
        assert!(out.content.starts_with("hi\n"));
        assert!(out.content.contains("first 2 of 4 bytes"));
        let unknown = page_output(&page.as_bytes()[..3], None, true);
        assert!(unknown.content.starts_with("hi\n"));
        assert!(unknown.content.contains("first 2 bytes"));
        assert!(unknown.content.contains("total size unknown"));
        assert_eq!(
            page_output(page.as_bytes(), Some(page.len()), false).content,
            page
        );
        let many = "x\n".repeat(limits::get().tools.max_lines.value + 1);
        let out = page_output(many.as_bytes(), Some(many.len() + 1), false);
        assert!(out.content.contains("Partial page"));
    }

    #[test]
    fn obscura_fetches_markdown_quietly_with_the_navigation_timeout() {
        let args = obscura_args("https://example.com/a", 30);
        assert_eq!(
            args,
            [
                "fetch",
                "https://example.com/a",
                "--dump",
                "markdown",
                "--quiet",
                "--timeout",
                "30",
                "--allow-private-network"
            ]
        );
    }

    #[tokio::test]
    async fn with_obscura_it_renders_a_local_page_as_markdown() {
        if proc::which("obscura").is_none() {
            return;
        }
        let base = crate::testing::serve(|_| {
            axum::Router::new().route(
                "/page",
                axum::routing::get(|| async {
                    "<html><body><h1>Obscura page</h1><p>Rendered body.</p></body></html>"
                }),
            )
        })
        .await;
        let project = crate::tools::testing::Project::new();
        let out = project
            .run(&Obscura, json!({"url": format!("{base}/page")}))
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("Obscura page"), "{}", out.content);
    }
}
