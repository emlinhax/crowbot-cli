//! A server reached at a URL over MCP's streamable HTTP: each message crowbot sends is a POST, and
//! the messages that answer it (one JSON body, or an SSE stream of them) come back as lines, so
//! `Rpc` talks to it as to a program's stdin and stdout.
//! What tells the versions apart here: up to 2025-11-25 the server may open a session, and a cancel
//! is a message; since 2026-07-28 each request says all of itself, and a cancel is a closed
//! connection.
// CEILING: no GET stream for messages a server starts on its own, no OAuth, no closing DELETE.
// Upgrade: each as a step of this carrier.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::task::{AbortHandle, JoinSet};

use crate::config::limits;
use crate::io::http::{Http, Method, Request, Streaming};
use crate::live::lock::lock;
use crate::mcp::headers;
use crate::mcp::protocol::{DATA, ToolInfo};
use crate::mcp::rpc::Gone;
use crate::text::sse::Parser;
use crate::text::template::fill;

/// The lines a server sends and the way to send it lines, as a started program has them.
pub struct Opened {
    pub incoming: mpsc::UnboundedReceiver<Result<String, Gone>>,
    pub outgoing: mpsc::UnboundedSender<String>,
    pub connection: Connection,
}

/// The task carrying crowbot's messages; dropping it drops every exchange still going.
pub struct Connection {
    carrier: tokio::task::JoinHandle<()>,
    link: Arc<Link>,
}

impl Connection {
    /// Sends the arguments `tools` mark for it as headers too, and marks the tools that cannot be
    /// called for theirs.
    pub fn mirror(&self, tools: &mut [ToolInfo]) {
        let mut mirrored = headers::Tools::new();
        for tool in tools {
            match headers::mirrored(&tool.input_schema) {
                Ok(arguments) => {
                    mirrored.insert(tool.name.clone(), arguments);
                }
                Err(why) => tool.unusable = Some(why),
            }
        }
        *lock(&self.link.mirrored) = mirrored;
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.carrier.abort();
    }
}

/// What every exchange with one server shares.
struct Link {
    http: Http,
    url: String,
    headers: BTreeMap<String, String>,
    /// How long an answer may take to start, and to arrive whole.
    limit: Duration,
    /// The session the server opened with its answer to `initialize`.
    session: Mutex<Option<String>>,
    /// The protocol version it answered with, sent on every request after.
    version: Mutex<Option<String>>,
    /// The arguments sent as headers too.
    mirrored: Mutex<headers::Tools>,
}

/// Starts carrying lines to the server at `url`, each POSTed on its own, so a slow call holds up
/// no other message (a cancel, a second call).
pub fn open(http: &Http, url: &str, headers: &BTreeMap<String, String>, limit: Duration) -> Opened {
    let (outgoing, mut sent) = mpsc::unbounded_channel::<String>();
    let (answers, incoming) = mpsc::unbounded_channel();
    let link = Arc::new(Link {
        http: http.clone(),
        url: url.to_owned(),
        headers: headers.clone(),
        limit,
        session: Mutex::new(None),
        version: Mutex::new(None),
        mirrored: Mutex::default(),
    });
    let shared = link.clone();
    let carrier = tokio::spawn(async move {
        let mut exchanges = JoinSet::new();
        let mut going: HashMap<u64, AbortHandle> = HashMap::new();
        loop {
            tokio::select! {
                line = sent.recv() => {
                    let Some(line) = line else { break };
                    let message: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
                    if let Some(id) = hung_up_on(&message) {
                        if let Some(exchange) = going.remove(&id) {
                            exchange.abort();
                        }
                        continue;
                    }
                    let id = message["id"].as_u64();
                    let handle = exchanges.spawn(exchange(shared.clone(), message, answers.clone()));
                    going.retain(|_, exchange| !exchange.is_finished());
                    going.extend(id.map(|id| (id, handle)));
                }
                Some(_) = exchanges.join_next(), if !exchanges.is_empty() => {}
            }
        }
    });
    Opened {
        incoming,
        outgoing,
        connection: Connection { carrier, link },
    }
}

/// The request `message` cancels by closing its connection, rather than by being sent.
fn hung_up_on(message: &Value) -> Option<u64> {
    let cancels = message["method"] == "notifications/cancelled";
    (cancels && headers::version(message).is_some())
        .then(|| message["params"]["requestId"].as_u64())?
}

type Answers = mpsc::UnboundedSender<Result<String, Gone>>;

/// Why a POST came to nothing.
enum Failure {
    /// The server no longer knows the session: it has started anew since, and did not act on it.
    Forgotten,
    Failed(String),
}

impl From<String> for Failure {
    fn from(why: String) -> Self {
        Self::Failed(why)
    }
}

/// POSTs one message and passes on what answers it. A request whose POST fails is answered with
/// a JSON-RPC error saying why, so only that call fails; a notification's failure goes unsaid. A
/// server that forgot the session has stopped, as a program that exits has.
async fn exchange(link: Arc<Link>, message: Value, answers: Answers) {
    let id = message.get("id");
    let answer = match (post(&link, &message, &answers).await, id) {
        (Err(Failure::Forgotten), _) => Err(Gone {
            why: DATA.text.forgotten.clone(),
            refused: id.and_then(Value::as_u64),
        }),
        (Err(Failure::Failed(why)), Some(id)) => {
            let error = json!({"code": -32000, "message": why});
            Ok(json!({"jsonrpc": "2.0", "id": id, "error": error}).to_string())
        }
        _ => return,
    };
    let _ = answers.send(answer);
}

async fn post(link: &Link, message: &Value, answers: &Answers) -> Result<(), Failure> {
    let (own, session) = match headers::version(message) {
        Some(version) => {
            let own = headers::of(message, version, &lock(&link.mirrored));
            (own, None)
        }
        None => {
            let session = lock(&link.session).clone();
            let said = [
                ("Mcp-Session-Id", session.clone()),
                ("MCP-Protocol-Version", lock(&link.version).clone()),
            ];
            let said = said.into_iter().filter_map(|(k, v)| Some((k.into(), v?)));
            (said.collect(), session)
        }
    };
    let mut headers = vec![("Accept", "application/json, text/event-stream")];
    headers.extend(own.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    headers.extend(link.headers.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    let answer = link
        .http
        .open(Request {
            method: Method::Post,
            url: link.url.clone(),
            bearer: None,
            headers: &headers,
            json: Some(message),
            timeout: link.limit,
        })
        .await
        .map_err(|e| e.to_string())?;
    if let Some(given) = answer.head.header("mcp-session-id") {
        *lock(&link.session) = Some(given.to_owned());
    }
    match answer.head.status {
        // A notification or an answer taken: nothing comes back.
        202 => Ok(()),
        200..=299 => Ok(read(link, answer, answers).await?),
        404 if session.is_some() => Err(Failure::Forgotten),
        status => {
            let limits = &limits::get().http;
            let (most, wait) = (limits.error_body_bytes.value, limits.error_body_ms.ms());
            let body = answer.collect(most, wait).await.body;
            if let Some(refusal) = refusal(&body, message) {
                let _ = answers.send(Ok(refusal));
                return Ok(());
            }
            let status = status.to_string();
            Err(fill(&DATA.text.http_status, &[("status", &status)]).into())
        }
    }
}

/// The JSON-RPC error in the body of an HTTP one, as the answer to `message`, whose id it may lack.
fn refusal(body: &[u8], message: &Value) -> Option<String> {
    let mut answer: Value = serde_json::from_slice(body).ok()?;
    answer["error"]["code"].as_i64()?;
    answer["id"] = message.get("id")?.clone();
    Some(answer.to_string())
}

/// Passes on each message of an answer: an SSE stream event by event as they arrive, or a JSON
/// body (one message, or a batch of them).
async fn read(link: &Link, mut answer: Streaming, answers: &Answers) -> Result<(), String> {
    let most = limits::get().mcp.line_bytes.value;
    let pass = |message: &str| {
        note_version(link, message);
        let _ = answers.send(Ok(message.to_owned()));
    };
    let streamed = answer
        .head
        .header("content-type")
        .is_some_and(|t| t.starts_with("text/event-stream"));
    if !streamed {
        let body = answer.collect(most, link.limit).await.body;
        let text = String::from_utf8_lossy(&body);
        match serde_json::from_str::<Value>(&text) {
            Ok(Value::Array(batch)) => batch.iter().for_each(|m| pass(&m.to_string())),
            _ => pass(text.trim()),
        }
        return Ok(());
    }
    let mut parser = Parser::new(most);
    while let Some(chunk) = answer.body.next().await {
        let chunk = chunk.map_err(|e| e.to_string())?;
        let events = parser
            .feed(&chunk)
            .map_err(|long| fill(&DATA.text.too_long, &[("bytes", &long.max.to_string())]))?;
        events.iter().for_each(|event| pass(event));
    }
    parser.finish().iter().for_each(|event| pass(event));
    Ok(())
}

/// Keeps the protocol version the server answered `initialize` with, for the requests after.
fn note_version(link: &Link, message: &str) {
    if lock(&link.version).is_some() {
        return;
    }
    let version = serde_json::from_str::<Value>(message)
        .ok()
        .and_then(|m| m["result"]["protocolVersion"].as_str().map(str::to_owned));
    if version.is_some() {
        *lock(&link.version) = version;
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use axum::Router;
    use axum::http::{HeaderMap, StatusCode, header};
    use axum::response::{IntoResponse, Response};
    use axum::routing::post;
    use serde_json::{Value, json};

    use tokio::sync::mpsc;

    use crate::config::paths::Paths;
    use crate::io::clock;
    use crate::io::http::Http;
    use crate::mcp::config::{Reach, Server as Config};
    use crate::mcp::running::{Failed, Running};

    /// A server over streamable HTTP: it opens session `s1` at `initialize` and refuses any later
    /// request without it or without the version it answered; it answers in SSE when `streamed`.
    fn answer(streamed: bool, headers: &HeaderMap, body: &Value) -> Response {
        let method = body["method"].as_str().unwrap_or_default();
        let id = body.get("id").cloned();
        if method != "initialize" {
            let seen = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
            if seen("mcp-session-id") != Some("s1") || seen("mcp-protocol-version").is_none() {
                return StatusCode::BAD_REQUEST.into_response();
            }
        }
        let Some(id) = id else {
            return StatusCode::ACCEPTED.into_response();
        };
        let result = match method {
            "initialize" => json!({
                "protocolVersion": body["params"]["protocolVersion"],
                "capabilities": {"tools": {}}
            }),
            "tools/list" => json!({"tools": [{"name": "echo", "inputSchema": {"type": "object"}}]}),
            // As a server that was restarted answers a session it opened before.
            "tools/call" if body["params"]["name"] == "forget" => {
                return StatusCode::NOT_FOUND.into_response();
            }
            "tools/call" => {
                let said = &body["params"]["arguments"]["text"];
                json!({"content": [{"type": "text", "text": said}]})
            }
            _ => return StatusCode::NOT_FOUND.into_response(),
        };
        let message = json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string();
        let mut response = if streamed {
            let events = format!(": opened\n\nevent: message\ndata: {message}\n\n");
            ([(header::CONTENT_TYPE, "text/event-stream")], events).into_response()
        } else {
            ([(header::CONTENT_TYPE, "application/json")], message).into_response()
        };
        if method == "initialize" {
            response
                .headers_mut()
                .insert("mcp-session-id", "s1".parse().unwrap());
        }
        response
    }

    async fn stand_in() -> String {
        crate::testing::serve(|_| {
            Router::new()
                .route(
                    "/json",
                    post(|h: HeaderMap, b: axum::Json<Value>| async move { answer(false, &h, &b) }),
                )
                .route(
                    "/sse",
                    post(|h: HeaderMap, b: axum::Json<Value>| async move { answer(true, &h, &b) }),
                )
                .route(
                    "/broken",
                    post(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
                )
        })
        .await
    }

    /// A server of MCP 2026-07-28 whose one tool never answers; `hung_up` hears of a call whose
    /// connection closed, and `posted` of every method POSTed.
    async fn without_handshake(
        posted: mpsc::UnboundedSender<String>,
        hung_up: mpsc::UnboundedSender<()>,
    ) -> String {
        struct HungUp(mpsc::UnboundedSender<()>);
        impl Drop for HungUp {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }
        crate::testing::serve(move |_| {
            let answer = move |body: axum::Json<Value>| async move {
                let method = body["method"].as_str().unwrap_or_default();
                let _ = posted.send(method.to_owned());
                let result = match method {
                    "server/discover" => json!({"supportedVersions": ["2026-07-28"]}),
                    "tools/list" => json!({"tools": [{"name": "slow"}]}),
                    "tools/call" => {
                        let _told = HungUp(hung_up);
                        std::future::pending().await
                    }
                    _ => {
                        let error = json!({"code": -32601, "message": "no such method"});
                        let refused = json!({"jsonrpc": "2.0", "error": error});
                        return (StatusCode::BAD_REQUEST, axum::Json(refused));
                    }
                };
                let answer = json!({"jsonrpc": "2.0", "id": body["id"], "result": result});
                (StatusCode::OK, axum::Json(answer))
            };
            Router::new().route("/", post(answer))
        })
        .await
    }

    #[tokio::test]
    async fn a_call_given_up_on_closes_its_connection_where_no_cancel_is_sent() {
        let (posted, mut methods) = mpsc::unbounded_channel();
        let (hung_up, mut told) = mpsc::unbounded_channel();
        let server = start(without_handshake(posted, hung_up).await)
            .await
            .unwrap();
        let limit = std::time::Duration::from_millis(300);
        let call = server.call("slow", json!({}));
        assert!(clock::timeout(limit, call).await.is_err());
        let heard = clock::timeout(std::time::Duration::from_secs(5), told.recv()).await;
        assert_eq!(heard.expect("the connection closes"), Some(()));
        let mut said = Vec::new();
        while let Ok(method) = methods.try_recv() {
            said.push(method);
        }
        assert_eq!(
            said,
            ["initialize", "server/discover", "tools/list", "tools/call"]
        );
    }

    async fn start(url: String) -> Result<Running, String> {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().join("home"), dir.path().to_path_buf());
        let config = Config {
            reach: Reach::Url {
                url,
                headers: BTreeMap::new(),
            },
            enabled: true,
            timeout_secs: Some(5),
            tools: None,
            from: None,
        };
        let web = Http::new(std::time::Duration::from_secs(2)).unwrap();
        let started = Running::start(&config, &paths, &web).await;
        started.map_err(|why| why.line)
    }

    #[tokio::test]
    async fn a_server_at_a_url_is_introduced_listed_and_called_in_json_or_sse() {
        let base = stand_in().await;
        for route in ["json", "sse"] {
            let server = start(format!("{base}/{route}")).await.unwrap();
            let names: Vec<String> = server.tools().into_iter().map(|t| t.name).collect();
            assert_eq!(names, ["echo"], "{route}");
            let done = server.call("echo", json!({"text": "hi"})).await.unwrap();
            assert_eq!(done.content[0]["text"], "hi", "{route}");
            server.stop().await;
        }
    }

    #[tokio::test]
    async fn a_server_that_forgot_the_session_has_stopped_without_the_call() {
        let base = stand_in().await;
        let server = start(format!("{base}/json")).await.unwrap();
        let why = match server.call("forget", json!({})).await {
            Err(Failed::Stopped { why, sent: false }) => why,
            other => panic!("{other:?}"),
        };
        assert!(why.line.contains("no longer knows"), "{why:?}");
        assert!(server.stopped());
    }

    #[tokio::test]
    async fn a_url_that_answers_an_error_or_nothing_is_not_running_and_says_why() {
        let base = stand_in().await;
        let broken = start(format!("{base}/broken")).await.err().unwrap();
        assert!(broken.contains("HTTP 500"), "{broken}");
        let closed = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let gone = start(format!("http://127.0.0.1:{closed}/mcp"))
            .await
            .err()
            .unwrap();
        assert!(gone.contains("connect"), "{gone}");
    }
}
