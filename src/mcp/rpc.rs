//! JSON-RPC 2.0 over a pair of line channels, one message a line: requests matched to their
//! answers by id, and the server's own few requests answered. What fills the channels (a
//! program's stdin and stdout) is not this file's concern.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::io::clock;
use crate::live::lock::lock;

#[derive(Debug, PartialEq)]
pub enum Error {
    /// The server stopped: why, as best known, and whether the request may have reached it.
    Closed {
        why: String,
        sent: bool,
    },
    TimedOut,
    Remote(Refusal),
}

/// The error a server answered with.
#[derive(Debug, PartialEq)]
pub struct Refusal {
    pub code: i64,
    pub message: String,
    pub data: Value,
}

impl Refusal {
    fn of(error: &Value) -> Self {
        Self {
            code: error["code"].as_i64().unwrap_or_default(),
            message: error["message"].as_str().unwrap_or("an error").to_owned(),
            data: error["data"].clone(),
        }
    }
}

/// The end of what a server sends.
pub struct Gone {
    pub why: String,
    /// The request it turned away without acting on it, when that is how it showed.
    pub refused: Option<u64>,
}

impl From<String> for Gone {
    fn from(why: String) -> Self {
        Self { why, refused: None }
    }
}

type Waiting = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, Error>>>>>;

pub struct Rpc {
    outgoing: mpsc::UnboundedSender<String>,
    waiting: Waiting,
    next: AtomicU64,
    /// Why the server stopped, once it has.
    closed: Arc<Mutex<Option<String>>>,
    /// It has said that its tools are not the ones it listed last.
    tools_changed: Arc<AtomicBool>,
    /// What every message carries in `_meta`, to a server that wants it there.
    meta: Mutex<Option<Value>>,
}

impl Rpc {
    /// Talks over `outgoing` and `incoming`; `gone` says why when `incoming` ends with no reason.
    pub fn new(
        outgoing: mpsc::UnboundedSender<String>,
        incoming: mpsc::UnboundedReceiver<Result<String, impl Into<Gone> + Send + 'static>>,
        gone: String,
    ) -> Self {
        let waiting = Waiting::default();
        let closed = Arc::new(Mutex::new(None));
        let tools_changed = Arc::new(AtomicBool::new(false));
        tokio::spawn(dispatch(
            incoming,
            outgoing.clone(),
            waiting.clone(),
            closed.clone(),
            tools_changed.clone(),
            gone,
        ));
        Self {
            outgoing,
            waiting,
            next: AtomicU64::new(1),
            closed,
            tools_changed,
            meta: Mutex::new(None),
        }
    }

    /// Has every message from now on carry `meta` in `_meta`.
    pub fn carry(&self, meta: Value) {
        *lock(&self.meta) = Some(meta);
    }

    fn message(&self, method: &str, mut params: Value) -> Value {
        if let Some(meta) = &*lock(&self.meta) {
            params["_meta"] = meta.clone();
        }
        json!({"jsonrpc": "2.0", "method": method, "params": params})
    }

    /// Whether the server has said, since this was last asked, that its tools changed.
    pub fn take_tools_changed(&self) -> bool {
        self.tools_changed.swap(false, Ordering::Relaxed)
    }

    /// Why the server stopped, if it has.
    pub fn closed(&self) -> Option<String> {
        lock(&self.closed).clone()
    }

    /// Asks `method` and waits up to `limit` for the answer; given up on before it comes (past
    /// the limit, or dropped), the server is told so.
    pub async fn request(
        &self,
        method: &str,
        params: Value,
        limit: Duration,
    ) -> Result<Value, Error> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        lock(&self.waiting).insert(id, tx);
        // Whatever ends the wait (an answer, a timeout, the caller giving up) forgets the id.
        let _forget = Forget {
            rpc: self,
            id,
            // The protocol has `initialize` run to the end.
            cancel: method != "initialize",
        };
        let closed = |sent| Error::Closed {
            why: self.closed().unwrap_or_default(),
            sent,
        };
        // Looked at only now that `rx` waits: a server that stops from here on answers it.
        if self.closed().is_some() {
            return Err(closed(false));
        }
        let mut message = self.message(method, params);
        message["id"] = id.into();
        if self.outgoing.send(message.to_string()).is_err() {
            return Err(closed(false));
        }
        match clock::timeout(limit, rx).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(_)) => Err(closed(true)),
            Err(_) => Err(Error::TimedOut),
        }
    }

    /// Tells the server `method`, which it does not answer.
    pub fn notify(&self, method: &str, params: Value) {
        let message = self.message(method, params);
        let _ = self.outgoing.send(message.to_string());
    }
}

struct Forget<'a> {
    rpc: &'a Rpc,
    id: u64,
    cancel: bool,
}

impl Drop for Forget<'_> {
    fn drop(&mut self) {
        // Still waiting: nothing answered it, nor did the server stop.
        let abandoned = lock(&self.rpc.waiting).remove(&self.id).is_some();
        if abandoned && self.cancel {
            self.rpc
                .notify("notifications/cancelled", json!({"requestId": self.id}));
        }
    }
}

async fn dispatch(
    mut incoming: mpsc::UnboundedReceiver<Result<String, impl Into<Gone>>>,
    outgoing: mpsc::UnboundedSender<String>,
    waiting: Waiting,
    closed: Arc<Mutex<Option<String>>>,
    tools_changed: Arc<AtomicBool>,
    gone: String,
) {
    let Gone { why, refused } = loop {
        let line = match incoming.recv().await {
            Some(Ok(line)) => line,
            Some(Err(gone)) => break gone.into(),
            None => break gone.into(),
        };
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let id = message.get("id").cloned();
        match (message.get("method").and_then(Value::as_str), id) {
            // The server asks something of crowbot, which offers nothing but a ping's answer.
            (Some(method), Some(id)) => {
                let answer = match method {
                    "ping" => json!({"jsonrpc": "2.0", "id": id, "result": {}}),
                    _ => json!({"jsonrpc": "2.0", "id": id,
                        "error": {"code": -32601, "message": "crowbot offers no such method"}}),
                };
                let _ = outgoing.send(answer.to_string());
            }
            (Some("notifications/tools/list_changed"), None) => {
                tools_changed.store(true, Ordering::Relaxed);
            }
            (Some(_), None) => {}
            (None, Some(id)) => {
                let Some(id) = id.as_u64() else { continue };
                let Some(tx) = lock(&waiting).remove(&id) else {
                    continue;
                };
                let answer = match message.get("error") {
                    Some(error) => Err(Error::Remote(Refusal::of(error))),
                    None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
                };
                let _ = tx.send(answer);
            }
            (None, None) => {}
        }
    };
    *lock(&closed) = Some(why.clone());
    for (id, tx) in lock(&waiting).drain() {
        let _ = tx.send(Err(Error::Closed {
            why: why.clone(),
            sent: refused != Some(id),
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An `Rpc` and the other ends of its channels.
    fn pair() -> (
        Rpc,
        mpsc::UnboundedReceiver<String>,
        mpsc::UnboundedSender<Result<String, String>>,
    ) {
        let (out_tx, out_rx) = mpsc::unbounded_channel();
        let (in_tx, in_rx) = mpsc::unbounded_channel();
        (Rpc::new(out_tx, in_rx, "it exited".into()), out_rx, in_tx)
    }

    fn sent(line: Option<String>) -> Value {
        serde_json::from_str(&line.unwrap()).unwrap()
    }

    #[tokio::test]
    async fn answers_are_matched_to_requests_by_id_in_any_order() {
        let (rpc, mut out, answers) = pair();
        let rpc = Arc::new(rpc);
        let (a, b) = (rpc.clone(), rpc.clone());
        let first =
            tokio::spawn(async move { a.request("a", json!({}), Duration::from_secs(5)).await });
        let one = sent(out.recv().await);
        let second =
            tokio::spawn(async move { b.request("b", json!({}), Duration::from_secs(5)).await });
        let two = sent(out.recv().await);
        for (message, said) in [(&two, "second"), (&one, "first")] {
            let id = &message["id"];
            answers
                .send(Ok(
                    json!({"jsonrpc": "2.0", "id": id, "result": said}).to_string()
                ))
                .unwrap();
        }
        assert_eq!(first.await.unwrap(), Ok(json!("first")));
        assert_eq!(second.await.unwrap(), Ok(json!("second")));
    }

    #[tokio::test]
    async fn a_ping_is_answered_and_other_requests_refused() {
        let (_rpc, mut out, answers) = pair();
        answers
            .send(Ok(
                json!({"jsonrpc": "2.0", "id": 7, "method": "ping"}).to_string()
            ))
            .unwrap();
        assert_eq!(sent(out.recv().await)["result"], json!({}));
        answers
            .send(Ok(
                json!({"jsonrpc": "2.0", "id": 8, "method": "sampling/createMessage"}).to_string(),
            ))
            .unwrap();
        assert_eq!(sent(out.recv().await)["error"]["code"], -32601);
    }

    #[tokio::test]
    async fn a_server_that_says_its_tools_changed_is_heard_once() {
        let (rpc, mut out, answers) = pair();
        assert!(!rpc.take_tools_changed());
        let changed = json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"});
        answers.send(Ok(changed.to_string())).unwrap();
        // Lines are read in order, so the ping's answer comes after the notification was heard.
        let ping = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});
        answers.send(Ok(ping.to_string())).unwrap();
        out.recv().await.unwrap();
        assert!(rpc.take_tools_changed());
        assert!(!rpc.take_tools_changed());
    }

    #[tokio::test]
    async fn a_server_that_stops_fails_what_waits_and_what_comes_after() {
        let (rpc, mut out, answers) = pair();
        let rpc = Arc::new(rpc);
        let waiting = rpc.clone();
        let pending = tokio::spawn(async move {
            waiting
                .request("x", json!({}), Duration::from_secs(5))
                .await
        });
        let _ = out.recv().await;
        drop(answers);
        let closed = |sent| {
            Err(Error::Closed {
                why: "it exited".into(),
                sent,
            })
        };
        assert_eq!(pending.await.unwrap(), closed(true));
        let later = rpc.request("y", json!({}), Duration::from_secs(5)).await;
        assert_eq!(later, closed(false));
    }

    #[tokio::test]
    async fn a_request_past_its_limit_times_out_is_forgotten_and_the_server_told() {
        let (rpc, mut out, _answers) = pair();
        let done = rpc
            .request("slow", json!({}), Duration::from_millis(20))
            .await;
        assert_eq!(done, Err(Error::TimedOut));
        assert!(lock(&rpc.waiting).is_empty());
        let asked = sent(out.recv().await);
        let told = sent(out.recv().await);
        assert_eq!(told["method"], "notifications/cancelled");
        assert_eq!(told["params"]["requestId"], asked["id"]);
    }

    #[tokio::test]
    async fn a_request_dropped_unanswered_is_cancelled_and_an_answered_one_is_not() {
        let (rpc, mut out, answers) = pair();
        let rpc = Arc::new(rpc);
        let waiting = rpc.clone();
        let pending = tokio::spawn(async move {
            waiting
                .request("x", json!({}), Duration::from_secs(5))
                .await
        });
        let asked = sent(out.recv().await);
        pending.abort();
        let told = sent(out.recv().await);
        assert_eq!(told["params"]["requestId"], asked["id"]);

        let answering = rpc.clone();
        let answered = tokio::spawn(async move {
            answering
                .request("y", json!({}), Duration::from_secs(5))
                .await
        });
        let id = sent(out.recv().await)["id"].clone();
        let reply = json!({"jsonrpc": "2.0", "id": id, "result": {}});
        answers.send(Ok(reply.to_string())).unwrap();
        assert_eq!(answered.await.unwrap(), Ok(json!({})));
        rpc.notify("marker", json!({}));
        assert_eq!(sent(out.recv().await)["method"], "marker");
    }
}
