//! The web beyond crowbot's API, fetched as a browser would (cffetch TLS, another profile when
//! challenged); Cloudflare challenges are told apart from pages. crowbot's API stays on `io::http`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use cffetch::fingerprint::DEFAULT_POOL;
use cffetch::{CfError, detect};
use futures_util::StreamExt;
use tokio::sync::Mutex;
use wreq::{Client, Response, redirect};
use wreq_util::{Emulation, Profile};

/// Only page fetches keep cookies. Forum sessions belong to the caller, not the profile.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Browser {
    profile: Profile,
    cookie_store: bool,
}

#[derive(Clone)]
pub struct Fetch {
    clients: Arc<Mutex<HashMap<Browser, Client>>>,
    timeout: Duration,
}

pub struct Fetched {
    pub status: u16,
    /// The URI that answered.
    pub url: String,
    /// A redirect's target as sent, possibly relative; the client does not follow it.
    pub location: Option<String>,
    pub body: Vec<u8>,
    /// `None` only when a GET was cut short and the stream had no exact length.
    pub total_bytes: Option<usize>,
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
    /// A `Cookie` header to send as-is; `None` sends no cookies.
    pub cookie: Option<&'a str>,
}

enum Request<'a> {
    Get(&'a str),
    Post(Post<'a>),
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
    #[error("response exceeds the {limit} byte limit")]
    TooLarge { limit: usize },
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
    /// `timeout` bounds a whole fetch, every browser profile it tries included.
    pub fn new(timeout: Duration) -> Result<Self, FetchError> {
        let &first = DEFAULT_POOL
            .first()
            .ok_or_else(|| CfError::Build("empty browser profile pool".into()))?;
        let page = Browser {
            profile: first,
            cookie_store: true,
        };
        let clients = HashMap::from([(page, page.build(timeout)?)]);
        Ok(Self {
            clients: Arc::new(Mutex::new(clients)),
            timeout,
        })
    }

    pub async fn get(&self, url: &str, limit: usize) -> Result<Fetched, FetchError> {
        self.run(Request::Get(url), limit).await
    }

    pub async fn post(&self, req: Post<'_>, limit: usize) -> Result<Fetched, FetchError> {
        self.run(Request::Post(req), limit).await
    }

    async fn run(&self, req: Request<'_>, limit: usize) -> Result<Fetched, FetchError> {
        tokio::time::timeout(self.timeout, self.execute(req, limit))
            .await
            .map_err(|_| FetchError::Timeout)?
    }

    async fn client(&self, browser: Browser) -> Result<Client, FetchError> {
        let mut clients = self.clients.lock().await;
        if let Some(client) = clients.get(&browser) {
            return Ok(client.clone());
        }
        let client = browser.build(self.timeout)?;
        clients.insert(browser, client.clone());
        Ok(client)
    }

    async fn execute(&self, req: Request<'_>, limit: usize) -> Result<Fetched, FetchError> {
        let mut tried = Vec::new();
        let mut last_status = 0;
        let is_get = matches!(req, Request::Get(_));
        // CfClient buffers before returning. Keep its static pool order and two retries,
        // but read directly from wreq so the cap applies while the response is arriving.
        for &profile in DEFAULT_POOL
            .iter()
            .take(crate::config::limits::get().http.fetch_profiles.value)
        {
            let browser = Browser {
                profile,
                cookie_store: is_get,
            };
            let client = self.client(browser).await?;
            let build = match &req {
                Request::Get(url) => client.get(*url),
                Request::Post(post) => {
                    let mut build = client
                        .post(post.url)
                        .header("content-type", post.content_type)
                        .body(post.body.clone());
                    if let Some(cookie) = post.cookie {
                        build = build.header("cookie", cookie);
                    }
                    build
                }
            };
            let resp = build.send().await.map_err(CfError::from)?;
            let status = resp.status().as_u16();
            let url = resp.uri().to_string();
            let headers = resp.headers().clone();
            let (body, total_bytes) = read_body(resp, limit, is_get).await?;
            let fingerprint = format!("{profile:?}");
            if detect::is_managed_challenge(status, &headers, &body) {
                if detect::is_interactive_turnstile(&body) {
                    return Err(FetchError::NeedsBrowser { url });
                }
                self.clients.lock().await.remove(&browser);
                tried.push(fingerprint);
                last_status = status;
                continue;
            }
            return Ok(Fetched {
                status,
                url,
                location: headers
                    .get("location")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned),
                firewall: status >= 400 && detect::is_waf_block(&body),
                fingerprint,
                set_cookies: headers
                    .get_all("set-cookie")
                    .iter()
                    .filter_map(|v| v.to_str().ok().map(str::to_owned))
                    .collect(),
                body,
                total_bytes,
            });
        }
        Err(FetchError::Challenge { tried, last_status })
    }
}

impl Browser {
    fn build(self, timeout: Duration) -> Result<Client, FetchError> {
        Client::builder()
            .emulation(Emulation::builder().profile(self.profile).build())
            .cookie_store(self.cookie_store)
            .redirect(redirect::Policy::none())
            .timeout(timeout)
            .build()
            .map_err(|e| CfError::Build(e.to_string()).into())
    }
}

async fn read_body(
    resp: Response,
    limit: usize,
    allow_partial: bool,
) -> Result<(Vec<u8>, Option<usize>), FetchError> {
    let length = resp.content_length();
    let oversized = length.is_some_and(|n| n > limit as u64);
    if !allow_partial && oversized {
        return Err(FetchError::TooLarge { limit });
    }
    let mut chunks = resp.bytes_stream();
    let mut body = Vec::new();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(CfError::from)?;
        let remaining = limit - body.len();
        body.extend_from_slice(&chunk[..remaining.min(chunk.len())]);
        // At exactly the cap, an unknown-length stream needs one more chunk or EOF.
        if chunk.len() > remaining || (oversized && body.len() == limit) {
            if !allow_partial {
                return Err(FetchError::TooLarge { limit });
            }
            let total = length.filter(|_| oversized).and_then(|n| n.try_into().ok());
            return Ok((body, total));
        }
    }
    let total = body.len();
    Ok((body, Some(total)))
}

/// The browser client built only when something first needs the web: sessions that never fetch
/// and commands that never touch a page do not pay cffetch's setup cost.
pub struct Lazy {
    timeout: Duration,
    inner: std::sync::OnceLock<Result<Fetch, String>>,
}

impl Lazy {
    pub fn new(timeout: Duration) -> Self {
        Self {
            timeout,
            inner: std::sync::OnceLock::new(),
        }
    }

    pub fn get(&self) -> Result<&Fetch, String> {
        match self
            .inner
            .get_or_init(|| Fetch::new(self.timeout).map_err(|e| e.to_string()))
        {
            Ok(fetch) => Ok(fetch),
            Err(why) => Err(why.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lazy_fetch_is_built_once() {
        let lazy = Lazy::new(Duration::from_secs(5));
        let first = lazy.get().expect("the client builds");
        let second = lazy.get().expect("the client is cached");
        assert!(std::ptr::eq(first, second));
    }

    #[test]
    fn cffetch_errors_map_onto_what_obscura_tells_the_model() {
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
        assert!(Fetch::new(Duration::from_secs(1)).is_ok());
    }

    #[tokio::test]
    async fn chunked_replies_at_the_cap_are_complete_and_overflow_stops_before_eof() {
        use std::convert::Infallible;

        use axum::body::Body;
        use axum::routing::any;
        use futures_util::stream;

        fn chunks() -> impl futures_util::Stream<Item = Result<&'static str, Infallible>> {
            stream::iter([Ok("ab"), Ok("cd")])
        }

        fn post(url: &str) -> Post<'_> {
            Post {
                url,
                body: Vec::new(),
                content_type: "text/xml",
                cookie: None,
            }
        }

        let base = crate::testing::serve(|_| {
            axum::Router::new()
                .route("/exact", any(|| async { Body::from_stream(chunks()) }))
                .route(
                    "/overflow",
                    any(|| async { Body::from_stream(chunks().chain(stream::pending())) }),
                )
                .route("/fixed", any(|| async { "abcd" }))
        })
        .await;
        let fetch = Fetch::new(Duration::from_secs(5)).unwrap();
        let exact = format!("{base}/exact");
        let page = fetch.get(&exact, 4).await.unwrap();
        assert_eq!(page.body, b"abcd");
        assert_eq!(page.total_bytes, Some(4));
        assert_eq!(fetch.post(post(&exact), 4).await.unwrap().body, b"abcd");

        for (route, total) in [("overflow", None), ("fixed", Some(4))] {
            let url = format!("{base}/{route}");
            let page = fetch.get(&url, 3).await.unwrap();
            assert_eq!(page.body, b"abc");
            assert_eq!(page.total_bytes, total);
            assert!(matches!(
                fetch.post(post(&url), 3).await,
                Err(FetchError::TooLarge { limit: 3 })
            ));
        }
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed_but_its_cookie_stays_in_the_profile() {
        use axum::http::{HeaderMap, StatusCode};
        use axum::routing::{any, get};

        let base = crate::testing::serve(|_| {
            axum::Router::new()
                .route(
                    "/start",
                    get(|| async {
                        (
                            StatusCode::FOUND,
                            [("location", "/next"), ("set-cookie", "sid=jar; Path=/")],
                        )
                    }),
                )
                .route(
                    "/next",
                    any(|headers: HeaderMap| async move {
                        headers
                            .get_all("cookie")
                            .iter()
                            .map(|v| v.to_str().unwrap())
                            .collect::<Vec<_>>()
                            .join(";")
                    }),
                )
        })
        .await;
        let fetch = Fetch::new(Duration::from_secs(5)).unwrap();
        let first = fetch.get(&format!("{base}/start"), 64).await.unwrap();
        assert_eq!(first.status, 302);
        assert_eq!(first.location.as_deref(), Some("/next"));
        let url = format!("{base}/next");
        assert_eq!(fetch.get(&url, 64).await.unwrap().body, b"sid=jar");
        let request = Post {
            url: &url,
            body: Vec::new(),
            content_type: "text/xml",
            cookie: Some("sid=explicit"),
        };
        assert_eq!(fetch.post(request, 64).await.unwrap().body, b"sid=explicit");
    }

    #[tokio::test]
    async fn a_guest_post_after_login_sends_neither_forum_nor_browser_cookies() {
        use axum::http::HeaderMap;
        use axum::routing::get;

        fn seen(headers: HeaderMap) -> String {
            headers
                .get("cookie")
                .map_or("guest", |v| v.to_str().unwrap())
                .to_owned()
        }

        let base = crate::testing::serve(|_| {
            axum::Router::new().route(
                "/forum",
                get(|headers| async { ([("set-cookie", "page=1; Path=/")], seen(headers)) }).post(
                    |headers| async { ([("set-cookie", "sid=login; Path=/")], seen(headers)) },
                ),
            )
        })
        .await;
        let url = format!("{base}/forum");
        let fetch = Fetch::new(Duration::from_secs(5)).unwrap();
        let request = |cookie| Post {
            url: &url,
            body: Vec::new(),
            content_type: "text/xml",
            cookie,
        };
        assert_eq!(fetch.get(&url, 64).await.unwrap().body, b"guest");
        let login = fetch.post(request(None), 64).await.unwrap();
        assert_eq!(login.body, b"guest");
        assert_eq!(login.set_cookies, ["sid=login; Path=/"]);
        let member = fetch.post(request(Some("sid=login")), 64).await.unwrap();
        assert_eq!(member.body, b"sid=login");
        assert_eq!(fetch.post(request(None), 64).await.unwrap().body, b"guest");
        assert_eq!(fetch.get(&url, 64).await.unwrap().body, b"page=1");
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

        let fetch = Fetch::new(Duration::from_secs(5)).unwrap();
        let got = fetch
            .post(
                Post {
                    url: &url,
                    body: b"<methodCall/>".to_vec(),
                    content_type: "text/xml",
                    cookie: Some("bbsessionhash=prev"),
                },
                1024,
            )
            .await
            .unwrap();

        assert_eq!(got.status, 200);
        let body = String::from_utf8_lossy(&got.body);
        assert!(body.contains("ct=text/xml"), "{body}");
        assert!(body.contains("cookie=bbsessionhash=prev"), "{body}");
        assert!(body.contains("body=<methodCall/>"), "{body}");
        assert_eq!(got.set_cookies, ["sess=abc; Path=/", "extra=1"]);
    }
}
