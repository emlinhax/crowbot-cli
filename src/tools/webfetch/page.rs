//! A page over the browser transport: one request, no scripts run. A redirect is reported instead
//! of followed, and a status that is an error is one.

use htmd::HtmlToMarkdown;
use serde_json::json;
use url::Url;

use super::{Page, TEXT, Unread};
use crate::app::App;
use crate::io::fetch::FetchError;
use crate::text::template::fill;

pub async fn read(app: &App, url: &Url) -> Result<Page, Unread> {
    let page = app.fetch.get(url.as_str()).await.map_err(|e| Unread {
        why: failure(url.as_str(), &e),
        needs_browser: matches!(
            e,
            FetchError::Challenge { .. } | FetchError::NeedsBrowser { .. }
        ),
    })?;
    if let Some(moved) = redirect(url, page.status, page.location.as_deref()) {
        return Ok(Page {
            text: moved,
            ..Page::default()
        });
    }
    if let Some(why) = refusal(url.as_str(), page.status, page.firewall) {
        return Err(Unread {
            why,
            needs_browser: false,
        });
    }
    let body = String::from_utf8_lossy(&page.body);
    let html = body.trim_start().starts_with('<');
    Ok(Page {
        scripted: html && body.to_ascii_lowercase().contains("<script"),
        text: match html {
            true => markdown(&body).unwrap_or_else(|| body.into_owned()),
            false => body.into_owned(),
        },
        partial: page.partial,
        details: Some(json!({
            "url": url.as_str(),
            "final_url": page.url,
            "status": page.status,
            "fingerprint": page.fingerprint,
        })),
    })
}

/// What `html` says, without its scripts and styles: on some sites they are most of it, and a page
/// too long loses its end for them. One with nothing else keeps them, as its words may be in there.
fn markdown(html: &str) -> Option<String> {
    let said = HtmlToMarkdown::builder()
        .skip_tags(vec!["script", "style"])
        .build()
        .convert(html)
        .ok()?;
    match said.trim().is_empty() {
        true => htmd::convert(html).ok(),
        false => Some(said),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pages_scripts_are_left_out_unless_they_are_all_there_is() {
        let script = "<script>var menu = 1;</script><style>p { color: red }</style>";
        let page = format!("<html><head>{script}</head><body><p>Spins at 3 rpm.</p></body></html>");
        assert_eq!(markdown(&page).unwrap().trim(), "Spins at 3 rpm.");
        let drawn = "<html><body><script>{\"speed\": \"3 rpm\"}</script></body></html>";
        assert!(markdown(drawn).unwrap().contains("3 rpm"));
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
}
