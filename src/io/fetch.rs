//! The web beyond crowbot's API, fetched as a browser would (cffetch TLS, another profile when
//! challenged); Cloudflare challenges are told apart from pages. crowbot's API stays on `io::http`.

use std::time::Duration;

use cffetch::{CfClient, CfError};

/// The session's two clients: pages keep cookies between fetches, as a browser does; an API's
/// caller holds its own session, so a login it has dropped must not live on in a jar.
#[derive(Clone)]
pub struct Fetch {
    pages: CfClient,
    apis: CfClient,
    timeout: Duration,
    max_bytes: usize,
}

pub struct Fetched {
    pub status: u16,
    /// Where redirects ended.
    pub url: String,
    /// A redirect's target as sent, possibly relative; the client does not follow it.
    pub location: Option<String>,
    pub body: Vec<u8>,
    /// The page was longer than the client reads; `body` is its start.
    pub partial: bool,
    /// The browser profile that got the page.
    pub fingerprint: String,
    /// Cloudflare's firewall refused the request outright, which no retry changes.
    pub firewall: bool,
    /// Each `Set-Cookie` header, verbatim, so a caller that keeps a session can replay them.
    pub set_cookies: Vec<String>,
}

/// A POST over the browser transport, for an API behind the same checks as pages.
pub struct Post<'a> {
    pub url: &'a str,
    pub body: Vec<u8>,
    pub content_type: &'a str,
    /// The `Cookie` header, sent as it is; `None` sends no cookie at all.
    pub cookie: Option<&'a str>,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum FetchError {
    #[error("every browser profile was challenged ({}), last with HTTP {last_status}", tried.join(", "))]
    Challenge {
        tried: Vec<String>,
        last_status: u16,
    },
    #[error("{url} asks for an interactive check that needs a real browser")]
    NeedsBrowser { url: String },
    #[error("timed out")]
    Timeout,
    #[error("the answer is longer than {0} bytes")]
    TooLong(usize),
    #[error("{0}")]
    Transport(String),
}

impl From<CfError> for FetchError {
    fn from(e: CfError) -> Self {
        match e {
            CfError::ChallengeFailed { tried, last_status } => {
                Self::Challenge { tried, last_status }
            }
            CfError::InteractiveChallenge { url, .. } => Self::NeedsBrowser { url },
            CfError::Http(e) if e.is_timeout() => Self::Timeout,
            other => Self::Transport(other.to_string()),
        }
    }
}

impl Fetch {
    /// `timeout` bounds a whole fetch, every browser profile it tries included; no body is read
    /// past `max_bytes`.
    pub fn new(timeout: Duration, max_bytes: usize) -> Result<Self, FetchError> {
        let client = |jar| {
            CfClient::builder()
                .timeout(timeout)
                .max_body(max_bytes)
                .cookie_store(jar)
        };
        Ok(Self {
            pages: client(true).build()?,
            apis: client(false).build()?,
            timeout,
            max_bytes,
        })
    }

    /// A page, or its start when it is longer than the client reads.
    pub async fn get(&self, url: &str) -> Result<Fetched, FetchError> {
        self.run(self.pages.get(url)).await
    }

    /// An API's whole answer: one cut short would not parse, or worse, would.
    pub async fn post(&self, req: Post<'_>) -> Result<Fetched, FetchError> {
        let mut build = self
            .apis
            .post(req.url)
            .header("content-type", req.content_type)
            .body(req.body);
        if let Some(cookie) = req.cookie {
            build = build.header("cookie", cookie);
        }
        let answer = self.run(build).await?;
        match answer.partial {
            true => Err(FetchError::TooLong(self.max_bytes)),
            false => Ok(answer),
        }
    }

    async fn run(&self, build: cffetch::CfRequestBuilder) -> Result<Fetched, FetchError> {
        let resp = tokio::time::timeout(self.timeout, build.send())
            .await
            .map_err(|_| FetchError::Timeout)??;
        let status = resp.status().as_u16();
        Ok(Fetched {
            status,
            url: resp.uri().to_string(),
            location: resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned),
            firewall: status >= 400 && resp.is_waf_block(),
            fingerprint: resp.fingerprint_used().to_owned(),
            set_cookies: resp.set_cookies().to_vec(),
            partial: resp.truncated(),
            body: resp.bytes().to_vec(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cffetch_errors_map_onto_what_webfetch_tells_the_model() {
        let challenged = CfError::ChallengeFailed {
            tried: vec!["Chrome131".into(), "Chrome124".into()],
            last_status: 403,
        };
        assert_eq!(
            FetchError::from(challenged),
            FetchError::Challenge {
                tried: vec!["Chrome131".into(), "Chrome124".into()],
                last_status: 403
            }
        );
        let interactive = CfError::InteractiveChallenge {
            url: "https://example.com/".into(),
            site_key: Some("0x4AAAAAAADnPIDROrmt1Wj0".into()),
            cookies: vec!["__cf_bm=x".into()],
        };
        assert_eq!(
            FetchError::from(interactive),
            FetchError::NeedsBrowser {
                url: "https://example.com/".into()
            }
        );
        assert!(matches!(
            FetchError::from(CfError::Build("no pool".into())),
            FetchError::Transport(m) if m.contains("no pool")
        ));
    }

    #[test]
    fn the_client_builds_without_the_network() {
        assert!(Fetch::new(Duration::from_secs(1), 1).is_ok());
    }

    #[tokio::test]
    async fn a_post_sends_body_type_and_cookie_and_reads_set_cookie() {
        use axum::body::{Body, Bytes};
        use axum::http::HeaderMap;
        use axum::response::Response;
        use axum::routing::post;

        async fn echo(headers: HeaderMap, body: Bytes) -> Response {
            let header = |name| {
                headers
                    .get(name)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
            };
            let seen = format!(
                "ct={} cookie={} body={}",
                header("content-type"),
                header("cookie"),
                String::from_utf8_lossy(&body),
            );
            Response::builder()
                .header("set-cookie", "sess=abc; Path=/")
                .header("set-cookie", "extra=1")
                .body(Body::from(seen))
                .unwrap()
        }

        let base = crate::testing::serve(|_| axum::Router::new().route("/echo", post(echo))).await;
        let url = format!("{base}/echo");

        let fetch = Fetch::new(Duration::from_secs(5), 5000).unwrap();
        let got = fetch
            .post(Post {
                url: &url,
                body: b"<methodCall/>".to_vec(),
                content_type: "text/xml",
                cookie: Some("bbsessionhash=prev"),
            })
            .await
            .unwrap();

        assert_eq!(got.status, 200);
        let body = String::from_utf8_lossy(&got.body);
        assert!(body.contains("ct=text/xml"), "{body}");
        assert!(body.contains("cookie=bbsessionhash=prev"), "{body}");
        assert!(body.contains("body=<methodCall/>"), "{body}");
        assert_eq!(got.set_cookies, ["sess=abc; Path=/", "extra=1"]);
    }

    /// Answers with the cookies it was sent, and sets one of its own.
    async fn cookies(headers: axum::http::HeaderMap) -> impl axum::response::IntoResponse {
        let sent = headers.get("cookie").and_then(|v| v.to_str().ok());
        (
            [("set-cookie", "sess=abc; Path=/")],
            sent.unwrap_or("none").to_owned(),
        )
    }

    #[tokio::test]
    async fn a_page_past_the_limit_is_cut_and_an_answer_past_it_is_refused() {
        use axum::routing::{get, post};

        let base = crate::testing::serve(|_| {
            axum::Router::new()
                .route("/fits", get(|| async { "x".repeat(5000) }))
                .route("/long", get(|| async { "x".repeat(5001) }))
                .route("/api", post(|| async { "x".repeat(5001) }))
        })
        .await;
        let fetch = Fetch::new(Duration::from_secs(5), 5000).unwrap();
        for (path, partial) in [("fits", false), ("long", true)] {
            let page = fetch.get(&format!("{base}/{path}")).await.unwrap();
            assert_eq!((page.body.len(), page.partial), (5000, partial), "{path}");
        }
        let request = Post {
            url: &format!("{base}/api"),
            body: Vec::new(),
            content_type: "text/xml",
            cookie: None,
        };
        let refused = fetch.post(request).await.err();
        assert_eq!(refused, Some(FetchError::TooLong(5000)));
    }

    #[tokio::test]
    async fn a_page_gets_its_cookies_back_and_an_api_only_the_one_it_is_given() {
        use axum::routing::{get, post};

        let base = crate::testing::serve(|_| {
            axum::Router::new()
                .route("/api", post(cookies))
                .route("/page", get(cookies))
        })
        .await;
        let fetch = Fetch::new(Duration::from_secs(5), 5000).unwrap();
        let api = || async {
            let request = Post {
                url: &format!("{base}/api"),
                body: Vec::new(),
                content_type: "text/xml",
                cookie: None,
            };
            String::from_utf8(fetch.post(request).await.unwrap().body).unwrap()
        };
        let page = || async {
            let got = fetch.get(&format!("{base}/page")).await.unwrap();
            String::from_utf8(got.body).unwrap()
        };
        assert_eq!([api().await, api().await], ["none", "none"]);
        assert_eq!([page().await, page().await], ["none", "sess=abc"]);
        assert_eq!(api().await, "none");
    }
}
