//! The run loop's test harness: a local fake chat endpoint that replays scripted replies, and a
//! project to run in. Shared by every test that drives a run.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::response::IntoResponse;
use axum::routing::post;
use serde_json::{Value, json};

use crate::agent::kinds::Kinds;
use crate::agent::{RunCtx, run};
use crate::api::Api;
use crate::api::models::Model;
use crate::app::App;
use crate::conversation::message::{Message, Part, ToolResult};
use crate::io::http::Http;
use crate::live::budget::Meter;
use crate::live::event::{AgentEvent, Ended};
use crate::live::state::Shared;
use crate::mode;
use crate::models::preset::Routes;
use crate::session::transcript::Transcript;
use crate::snapshot::Shadow;
use crate::tools::{Registry, Toolbox};

type Script = Arc<Mutex<(VecDeque<String>, Vec<Value>)>>;

/// How many requests the fake is answering at once, and the most it ever was.
#[derive(Default)]
struct InFlight {
    now: AtomicUsize,
    most: AtomicUsize,
}

/// One scripted reply; `calls` are (id, tool, arguments).
pub fn reply(text: &str, calls: &[(&str, &str, Value)], finish: &str) -> String {
    reply_sized(text, calls, finish, 10)
}

/// An error crowbot answers with instead of a reply.
pub fn refusal(status: u16, kind: &str) -> String {
    let body = json!({"error": {"message": format!("refused: {kind}"), "type": kind}});
    format!("STATUS {status} {body}")
}

/// `reply`, as though the request had sent `input` tokens.
pub fn reply_sized(text: &str, calls: &[(&str, &str, Value)], finish: &str, input: u64) -> String {
    let calls = calls
        .iter()
        .map(|(id, name, args)| (id.to_string(), name.to_string(), args.to_string()));
    crate::testing::sse::stream(text, calls, finish, (input, 2))
}

pub fn text(t: &str) -> String {
    reply(t, &[], "stop")
}

pub struct Harness {
    _dir: tempfile::TempDir,
    pub app: App,
    script: Script,
    in_flight: Arc<InFlight>,
    pub model: Model,
    /// What picks each request's model instead of `model`, when a test sets one.
    pub preset: Option<Routes>,
    pub shadow: Shadow,
}

impl Harness {
    pub async fn new(replies: Vec<String>) -> Self {
        Self::answering(replies, std::time::Duration::ZERO).await
    }

    /// `new`, with each answer `after` that long, so requests made together overlap.
    pub async fn answering(replies: Vec<String>, after: std::time::Duration) -> Self {
        let script: Script = Arc::new(Mutex::new((replies.into(), Vec::new())));
        let in_flight = Arc::new(InFlight::default());
        let (state, counted) = (script.clone(), in_flight.clone());
        let base = crate::testing::serve(|_| {
            Router::new().route(
                "/v1/chat/completions",
                post(move |body: String| {
                    let (state, counted) = (state.clone(), counted.clone());
                    async move {
                        let now = counted.now.fetch_add(1, Ordering::SeqCst) + 1;
                        counted.most.fetch_max(now, Ordering::SeqCst);
                        crate::io::clock::sleep(after).await;
                        counted.now.fetch_sub(1, Ordering::SeqCst);
                        let mut s = state.lock().unwrap();
                        s.1.push(serde_json::from_str(&body).unwrap());
                        let next = s.0.pop_front().unwrap_or_else(|| text("(unscripted)"));
                        // `refusal` scripts an error status and its envelope.
                        match next.strip_prefix("STATUS ").and_then(|r| r.split_once(' ')) {
                            Some((status, body)) => (
                                axum::http::StatusCode::from_u16(status.parse().unwrap()).unwrap(),
                                [("content-type", "application/json")],
                                body.to_owned(),
                            )
                                .into_response(),
                            None => ([("content-type", "text/event-stream")], next).into_response(),
                        }
                    }
                }),
            )
        })
        .await;

        let dir = tempfile::tempdir().unwrap();
        let mut app = App::for_tests(dir.path());
        let http = Http::new(std::time::Duration::from_secs(5)).unwrap();
        app.api = Api::redirected(http, "k", &base);
        let model = crate::testing::model(false);
        Self {
            _dir: dir,
            app,
            script,
            in_flight,
            model,
            preset: None,
            shadow: Shadow::none("no git in these tests".into()),
        }
    }

    /// The project made a git work tree with snapshots on; `None` on a machine without git.
    pub async fn with_git(mut self) -> Option<Self> {
        let program = crate::io::proc::which("git")?;
        let init = crate::io::proc::exec(&crate::io::proc::Program {
            program: &program,
            args: &["init".into(), "--quiet".into()],
            cwd: &self.app.paths.project,
            env: &[],
            unset: &[],
            timeout: std::time::Duration::from_secs(30),
        })
        .await
        .ok()?;
        assert!(init.ok());
        self.shadow = Shadow::open(&self.app.paths).await;
        assert_eq!(self.shadow.off(), None);
        Some(self)
    }

    /// More replies, for a script that depends on how the first ones went.
    pub fn then(&self, replies: impl IntoIterator<Item = String>) {
        self.script.lock().unwrap().0.extend(replies);
    }

    pub fn write(&self, path: &str, text: &str) {
        crate::io::fs::write_atomic(
            &self.app.paths.project.join(path),
            text.as_bytes(),
            crate::io::fs::Access::Shared,
        )
        .unwrap();
    }

    /// Runs one prompt in a new conversation; `on` sees every event and may drive `shared`
    /// like a frontend does.
    pub async fn run(
        &self,
        shared: &Shared,
        on: impl Fn(&AgentEvent, &Shared) + Send + Sync,
    ) -> (Ended, Transcript, Vec<Value>) {
        self.run_in(Transcript::create(&self.app.paths), shared, on)
            .await
    }

    /// `run`, in a conversation the test has made.
    pub async fn run_in(
        &self,
        mut transcript: Transcript,
        shared: &Shared,
        on: impl Fn(&AgentEvent, &Shared) + Send + Sync,
    ) -> (Ended, Transcript, Vec<Value>) {
        let shell = self.app.settings.shell.as_deref();
        let tools = Toolbox::fixed(Registry::builtin(shell, Kinds::builtin()));
        let events = Mutex::new(Vec::new());
        let emit = |event: AgentEvent| {
            on(&event, shared);
            events
                .lock()
                .unwrap()
                .push(serde_json::to_value(&event).unwrap());
        };
        let cx = RunCtx {
            app: &self.app,
            model: &self.model,
            effort: None,
            preset: self.preset.as_ref(),
            agent: None,
            system: "sys",
            tools: &tools,
            emit: &emit,
            shadow: &self.shadow,
        };
        let prompt = vec![Part::Text { text: "go".into() }];
        shared.begin_run();
        let ended = run::run(&cx, &mut transcript, shared, prompt).await;
        (ended, transcript, events.into_inner().unwrap())
    }

    /// The most requests the fake was ever answering at once.
    pub fn most_in_flight(&self) -> usize {
        self.in_flight.most.load(Ordering::SeqCst)
    }

    pub fn requests(&self) -> Vec<Value> {
        self.script.lock().unwrap().1.clone()
    }
}

pub fn shared(mode: &str) -> Shared {
    Shared::new(mode::get(mode).unwrap(), Meter::default())
}

pub fn last_message(request: &Value) -> Value {
    request["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .clone()
}

/// The conversation's tool results, in order.
pub fn results(transcript: &Transcript) -> Vec<&ToolResult> {
    let each = transcript.messages.iter();
    each.filter_map(|m| match m {
        Message::Tool(result) => Some(result),
        _ => None,
    })
    .collect()
}
