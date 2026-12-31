use std::time::Duration;

use futures_util::StreamExt;
use futures_util::stream::BoxStream;
use serde::Deserialize;
use url::Url;

/// What permission rules match for a URL: the host, and the port when one is given.
pub fn host(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default().to_lowercase();
    match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "UPPERCASE")]
pub enum Method {
    Get,
    Post,
}

pub struct Request<'a> {
    pub method: Method,
    pub url: String,
    pub bearer: Option<String>,
    pub headers: &'a [(&'a str, &'a str)],
    pub json: Option<&'a serde_json::Value>,
    /// Whole-request bound for `send`; for `open` it bounds only the wait for headers.
    pub timeout: Duration,
}

/// What a response says before its body.
pub struct Head {
    pub status: u16,
    pub request_id: Option<String>,
    pub retry_after: Option<Duration>,
    /// Every header, by lowercase name, for those a caller reads itself.
    pub headers: Vec<(String, String)>,
}

pub struct Response {
    pub head: Head,
    pub body: Vec<u8>,
}

/// A response whose body is still arriving.
pub struct Streaming {
    pub head: Head,
    pub body: BoxStream<'static, Result<Vec<u8>, HttpError>>,
}

impl Streaming {
    /// The body as far as it arrives within `timeout` and `max_bytes`; a read that fails or
    /// stalls ends it there, keeping what came.
    pub async fn collect(mut self, max_bytes: usize, timeout: Duration) -> Response {
        let mut body = Vec::new();
        let read = async {
            while body.len() < max_bytes
                && let Some(Ok(chunk)) = self.body.next().await
            {
                let take = chunk.len().min(max_bytes - body.len());
                body.extend_from_slice(&chunk[..take]);
            }
        };
        let _ = tokio::time::timeout(timeout, read).await;
        Response {
            head: self.head,
            body,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum HttpError {
    #[error("timed out")]
    Timeout,
    #[error("could not connect: {0}")]
    Connect(String),
    #[error("{0}")]
    Other(String),
}

#[derive(Clone)]
pub struct Http {
    client: reqwest::Client,
}

impl Http {
    pub fn new(connect_timeout: Duration) -> Result<Self, HttpError> {
        let client = reqwest::Client::builder()
            .connect_timeout(connect_timeout)
            .user_agent(concat!("crowbot/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| HttpError::Other(e.to_string()))?;
        Ok(Self { client })
    }

    async fn request(&self, req: &Request<'_>) -> Result<reqwest::Response, HttpError> {
        self.builder(req)
            .timeout(req.timeout)
            .send()
            .await
            .map_err(classify)
    }

    /// Whole-request timeout as in `send`, but stop at the first oversized chunk. `None`
    /// means the body was too large, never a partial document or an interrupted read.
    pub async fn send_limited(
        &self,
        req: Request<'_>,
        max_bytes: usize,
    ) -> Result<(Head, Option<Vec<u8>>), HttpError> {
        let resp = self.request(&req).await?;
        let head = Head::of(&resp);
        let mut chunks = resp.bytes_stream();
        let mut body = Vec::new();
        while let Some(chunk) = chunks.next().await {
            let chunk = chunk.map_err(classify)?;
            if chunk.len() > max_bytes - body.len() {
                return Ok((head, None));
            }
            body.extend_from_slice(&chunk);
        }
        Ok((head, Some(body)))
    }

    pub async fn send(&self, req: Request<'_>) -> Result<Response, HttpError> {
        let resp = self.request(&req).await?;
        let head = Head::of(&resp);
        let body = resp.bytes().await.map_err(classify)?.to_vec();
        Ok(Response { head, body })
    }

    /// Sends and returns as soon as headers arrive; the caller bounds each read of the body.
    pub async fn open(&self, req: Request<'_>) -> Result<Streaming, HttpError> {
        let resp = tokio::time::timeout(req.timeout, self.builder(&req).send())
            .await
            .map_err(|_| HttpError::Timeout)?
            .map_err(classify)?;
        Ok(Streaming {
            head: Head::of(&resp),
            body: resp
                .bytes_stream()
                .map(|chunk| chunk.map(|b| b.to_vec()).map_err(classify))
                .boxed(),
        })
    }

    fn builder(&self, req: &Request<'_>) -> reqwest::RequestBuilder {
        let mut builder = match req.method {
            Method::Get => self.client.get(&req.url),
            Method::Post => self.client.post(&req.url),
        };
        if let Some(key) = &req.bearer {
            builder = builder.bearer_auth(key);
        }
        for (name, value) in req.headers {
            builder = builder.header(*name, *value);
        }
        if let Some(body) = req.json {
            builder = builder.json(body);
        }
        builder
    }
}

impl Head {
    /// The header `name` (any case), if the response carried it.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn of(resp: &reqwest::Response) -> Self {
        let header = |name: &str| {
            resp.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        };
        Self {
            status: resp.status().as_u16(),
            request_id: header("x-request-id"),
            retry_after: header("retry-after").and_then(|v| retry_after(&v)),
            headers: resp
                .headers()
                .iter()
                .filter_map(|(n, v)| Some((n.as_str().to_owned(), v.to_str().ok()?.to_owned())))
                .collect(),
        }
    }
}

/// Seconds, or an HTTP-date (IMF-fixdate, RFC 2822) until when to wait; a date already past is
/// wait nothing.
fn retry_after(value: &str) -> Option<Duration> {
    parse_retry_after(value, crate::io::clock::now())
}

fn parse_retry_after(value: &str, now: jiff::Timestamp) -> Option<Duration> {
    let value = value.trim();
    if let Ok(secs) = value.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    let at = jiff::fmt::rfc2822::parse(value).ok()?.timestamp();
    let seconds = at.duration_since(now).as_secs();
    Some(Duration::from_secs(u64::try_from(seconds).unwrap_or(0)))
}

/// The URL is dropped from the message: a pairing poll's URL carries the live device code. A
/// connection that never opened is a connect failure even when it timed out (Windows retries a
/// refused one for seconds), named by its root cause.
fn classify(e: reqwest::Error) -> HttpError {
    let e = e.without_url();
    if e.is_connect() {
        let mut cause: &dyn std::error::Error = &e;
        while let Some(next) = cause.source() {
            cause = next;
        }
        HttpError::Connect(cause.to_string())
    } else if e.is_timeout() {
        HttpError::Timeout
    } else {
        HttpError::Other(e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_is_seconds_or_an_http_date() {
        let now: jiff::Timestamp = "2027-01-01T00:00:00Z".parse().unwrap();
        assert_eq!(retry_after("120"), Some(Duration::from_secs(120)));
        // 60 seconds after the clock: Fri, 01 Jan 2027 00:01:00 GMT.
        assert_eq!(
            parse_retry_after("Fri, 01 Jan 2027 00:01:00 GMT", now),
            Some(Duration::from_secs(60))
        );
        // A date in the past means retry at once, not never.
        assert_eq!(
            parse_retry_after("Thu, 31 Dec 2026 00:00:00 GMT", now),
            Some(Duration::from_secs(0))
        );
        assert_eq!(parse_retry_after("soon", now), None);
    }

    #[tokio::test]
    async fn limited_bodies_require_eof_and_do_not_wait_after_overflow() {
        use axum::body::Body;
        use axum::routing::get;
        use futures_util::stream;

        let base = crate::testing::serve(|_| {
            axum::Router::new()
                .route("/exact", get(|| async { "abc" }))
                .route(
                    "/long",
                    get(|| async {
                        let chunks = stream::iter([Ok::<_, std::io::Error>("abc"), Ok("d")]);
                        Body::from_stream(chunks.chain(stream::pending()))
                    }),
                )
                .route(
                    "/broken",
                    get(|| async {
                        Body::from_stream(stream::iter([
                            Ok("abc"),
                            Err(std::io::Error::other("broken")),
                        ]))
                    }),
                )
        })
        .await;
        let timeout = Duration::from_secs(3);
        let http = Http::new(timeout).unwrap();
        let req = |path: &str| Request {
            method: Method::Get,
            url: format!("{base}{path}"),
            bearer: None,
            headers: &[],
            json: None,
            timeout,
        };
        let (_, exact) = http.send_limited(req("/exact"), 3).await.unwrap();
        assert_eq!(exact, Some(b"abc".to_vec()));
        let (_, long) = http.send_limited(req("/long"), 3).await.unwrap();
        assert!(long.is_none());
        assert!(http.send_limited(req("/broken"), 3).await.is_err());
    }

    #[tokio::test]
    async fn an_error_never_repeats_the_url() {
        let closed = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        // Windows retries a refused connect for seconds: the request's own bound must outlast
        // the connect's, or it ends as a timeout first.
        let http = Http::new(Duration::from_secs(5)).unwrap();
        let sent = http
            .send(Request {
                method: Method::Get,
                url: format!("http://127.0.0.1:{closed}/api/pair/DEVICECODE"),
                bearer: None,
                headers: &[],
                json: None,
                timeout: Duration::from_secs(20),
            })
            .await;
        let Err(err) = sent else {
            panic!("a closed port answered");
        };
        assert!(!err.to_string().contains("DEVICECODE"), "{err}");
        assert!(matches!(err, HttpError::Connect(_)), "{err:?}");
    }
}
