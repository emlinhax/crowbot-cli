//! One run of an MCP server: started as the program config.toml names or reached at its URL,
//! introduced, its tools listed, called, and stopped.

use std::sync::Mutex;
use std::time::Duration;

use serde_json::{Value, json};

use crate::config::limits;
use crate::config::paths::Paths;
use crate::io;
use crate::io::http::Http;
use crate::io::proc::child::{self, Process, Service, Stderr};
use crate::live::lock::lock;
use crate::mcp::config::{self, Reach};
use crate::mcp::http;
use crate::mcp::protocol::{self, CallResult, DATA, Discovered, Initialized, ToolInfo, ToolPage};
use crate::mcp::rpc::{self, Rpc};
use crate::mcp::why::Why;
use crate::text::template::fill;
use crate::text::wildcard::wildcard;

pub struct Running {
    /// The tools it offers: those it listed last that its `tools` setting lets through.
    tools: Mutex<Vec<ToolInfo>>,
    /// That setting.
    allowed: Option<Vec<String>>,
    /// What it said of how to use its tools, when it said anything.
    pub instructions: Option<String>,
    rpc: Rpc,
    /// How long a call may take.
    limit: Duration,
    /// What a program crowbot started prints on stderr; a server at a URL has none.
    stderr: Option<Stderr>,
    /// Gone once it was told to stop.
    link: Mutex<Option<Link>>,
}

/// What crowbot holds of a running server, and so what stopping it takes.
enum Link {
    /// A program crowbot started; boxed, as on Windows its job handle makes it the far larger.
    Program(Box<Process>),
    /// A server at a URL: the task carrying crowbot's messages to it.
    Url(http::Connection),
}

/// Why a call came back with no answer.
#[derive(Debug)]
pub enum Failed {
    /// The server has stopped; `sent` when the call may have reached it before.
    Stopped {
        why: Why,
        sent: bool,
    },
    Unanswered(String),
}

impl Failed {
    pub fn why(self) -> String {
        match self {
            Self::Stopped { why, .. } => why.line,
            Self::Unanswered(why) => why,
        }
    }
}

impl Running {
    /// Starts the server in the project, or reaches it at its URL, and asks for its tools;
    /// `Err` says why it is not running.
    pub async fn start(cfg: &config::Server, paths: &Paths, web: &Http) -> Result<Self, Why> {
        let text = &DATA.text;
        let limits = &limits::get().mcp;
        let limit = cfg
            .timeout_secs
            .map_or(limits.call_secs.secs(), Duration::from_secs);
        let (rpc, link) = match &cfg.reach {
            Reach::Program { command, args, env } => {
                let running = run(command, args, env, paths)?;
                let rpc = Rpc::new(running.outgoing, running.incoming, text.closed.clone());
                (rpc, Link::Program(Box::new(running.process)))
            }
            Reach::Url { url, headers } => {
                let opened = http::open(web, url, headers, limit);
                let rpc = Rpc::new(opened.outgoing, opened.incoming, text.closed.clone());
                (rpc, Link::Url(opened.connection))
            }
        };
        let started = io::clock::timeout(limits.start_secs.secs(), handshake(&rpc)).await;
        let listed = started.unwrap_or_else(|_| {
            let secs = limits.start_secs.value.to_string();
            Err(fill(&text.timed_out, &[("secs", &secs)]))
        });
        let stderr = match &link {
            Link::Program(process) => Some(process.stderr()),
            Link::Url(_) => None,
        };
        match listed {
            Ok(mut introduced) => {
                link.mirror(&mut introduced.tools);
                Ok(Self {
                    tools: Mutex::new(offered(introduced.tools, cfg.tools.as_deref())),
                    allowed: cfg.tools.clone(),
                    instructions: introduced.instructions,
                    rpc,
                    limit,
                    stderr,
                    link: Mutex::new(Some(link)),
                })
            }
            Err(why) => {
                link.stop().await;
                Err(said(&why, stderr.as_ref()).await)
            }
        }
    }

    pub fn tools(&self) -> Vec<ToolInfo> {
        lock(&self.tools).clone()
    }

    /// Asks for its tools again if it has said they changed. One that does not answer keeps the
    /// list it gave before: calling a tool that is gone says so.
    pub async fn relist(&self) {
        if !self.rpc.take_tools_changed() {
            return;
        }
        if let Ok(mut tools) = list(&self.rpc).await {
            if let Some(link) = &*lock(&self.link) {
                link.mirror(&mut tools);
            }
            *lock(&self.tools) = offered(tools, self.allowed.as_deref());
        }
    }

    /// Whether it has stopped since it started.
    pub fn stopped(&self) -> bool {
        self.rpc.closed().is_some()
    }

    /// Calls its tool `tool`, by the server's name for it. One that has stopped fails it at once.
    pub async fn call(&self, tool: &str, arguments: Value) -> Result<CallResult, Failed> {
        let params = protocol::call(tool, arguments);
        match self.rpc.request("tools/call", params, self.limit).await {
            Ok(answer) => serde_json::from_value(answer)
                .map_err(|e| e.to_string())
                .and_then(CallResult::finished)
                .map_err(Failed::Unanswered),
            Err(rpc::Error::Closed { why, sent }) => Err(Failed::Stopped {
                why: said(&why, self.stderr.as_ref()).await,
                sent,
            }),
            Err(e) => Err(Failed::Unanswered(why(&e, self.limit))),
        }
    }

    /// Closes its stdin, gives it `mcp.stop_ms` to finish, then ends it; a server at a URL is
    /// only let go.
    pub async fn stop(&self) {
        let link = lock(&self.link).take();
        if let Some(link) = link {
            link.stop().await;
        }
    }
}

impl Link {
    /// Readies it for calls to `tools`, which at a URL may want arguments as headers too.
    fn mirror(&self, tools: &mut [ToolInfo]) {
        if let Self::Url(connection) = self {
            connection.mirror(tools);
        }
    }

    async fn stop(self) {
        match self {
            Self::Program(process) => process.stop(limits::get().mcp.stop_ms.ms()).await,
            Self::Url(connection) => drop(connection),
        }
    }
}

/// Starts `command` in the project, its environment `env` and never crowbot's key.
fn run(
    command: &str,
    args: &[String],
    env: &std::collections::BTreeMap<String, String>,
    paths: &Paths,
) -> Result<child::Running, String> {
    let text = &DATA.text;
    let program =
        io::proc::which(command).ok_or_else(|| fill(&text.not_found, &[("command", command)]))?;
    let env: Vec<(String, String)> = env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    let limits = &limits::get().mcp;
    child::start(&Service {
        program: &program,
        args,
        cwd: &paths.project,
        env: &env,
        line_bytes: limits.line_bytes.value,
        stderr_bytes: limits.stderr_bytes.value,
    })
    .map_err(|e| fill(&text.no_start, &[("error", &e.to_string())]))
}

/// The tools `allowed` names, by the server's names; all of them without it.
fn offered(tools: Vec<ToolInfo>, allowed: Option<&[String]>) -> Vec<ToolInfo> {
    let Some(allowed) = allowed else {
        return tools;
    };
    tools
        .into_iter()
        .filter(|t| allowed.iter().any(|pattern| wildcard(pattern, &t.name)))
        .collect()
}

/// `why`, with the end of what the server printed on stderr, if it printed anything.
async fn said(why: &str, stderr: Option<&Stderr>) -> Why {
    match stderr {
        Some(stderr) => Why::printing(why, &stderr.tail(limits::get().mcp.stop_ms.ms()).await),
        None => why.to_owned().into(),
    }
}

/// What a server told crowbot when introduced.
#[derive(Debug)]
pub struct Introduced {
    pub tools: Vec<ToolInfo>,
    pub instructions: Option<String>,
}

/// Introduces crowbot, settles on a version both speak, and lists the server's tools. One that
/// refuses `initialize` is asked as MCP 2026-07-28 has it, which did away with that.
// CEILING: a server of 2026-07-28 says that its tools changed only to who listens for it
// (`subscriptions/listen`), so they are seen once it is started again. Upgrade: listen.
pub async fn handshake(rpc: &Rpc) -> Result<Introduced, String> {
    let wait = limits::get().mcp.start_secs.secs();
    let instructions = match rpc
        .request("initialize", protocol::initialize(), wait)
        .await
    {
        Ok(answer) => {
            let hello: Initialized = serde_json::from_value(answer).map_err(|e| e.to_string())?;
            if !DATA.accepted.contains(&hello.protocol_version) {
                return Err(speaks(&hello.protocol_version));
            }
            rpc.notify("notifications/initialized", json!({}));
            hello.instructions
        }
        Err(rpc::Error::Remote(refused)) => match discover(rpc, wait).await? {
            Some(found) => found.instructions,
            None => return Err(refused.message),
        },
        Err(e) => return Err(why(&e, wait)),
    };
    Ok(Introduced {
        tools: list(rpc).await?,
        instructions: instructions.filter(|text| !text.trim().is_empty()),
    })
}

/// What a server without a handshake says of itself; from then on every message says what crowbot
/// is and the version it speaks. `None` when this is no such server.
async fn discover(rpc: &Rpc, wait: Duration) -> Result<Option<Discovered>, String> {
    let mut theirs = Vec::new();
    for version in &DATA.stateless {
        rpc.carry(protocol::meta(version));
        theirs = match rpc.request("server/discover", json!({}), wait).await {
            Ok(answer) => match serde_json::from_value::<Discovered>(answer) {
                Ok(found) if found.versions.contains(version) => return Ok(Some(found)),
                Ok(found) => found.versions,
                Err(_) => return Ok(None),
            },
            Err(rpc::Error::Remote(refused)) if refused.code == protocol::UNSUPPORTED_VERSION => {
                serde_json::from_value(refused.data["supported"].clone()).unwrap_or_default()
            }
            Err(_) => return Ok(None),
        };
    }
    Err(speaks(&theirs.join(", ")))
}

/// That a server speaks `version`, and crowbot others.
fn speaks(version: &str) -> String {
    let accepted = [DATA.accepted.as_slice(), &DATA.stateless].concat();
    let vars = [("version", version), ("accepted", &accepted.join(", "))];
    fill(&DATA.text.version, &vars)
}

/// Every tool the server lists, page by page.
async fn list(rpc: &Rpc) -> Result<Vec<ToolInfo>, String> {
    let wait = limits::get().mcp.start_secs.secs();
    let mut tools = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..limits::get().mcp.list_pages.value {
        let params = cursor
            .as_ref()
            .map_or(json!({}), |c| json!({ "cursor": c }));
        let page: ToolPage = rpc
            .request("tools/list", params, wait)
            .await
            .map_err(|e| why(&e, wait))
            .and_then(|v| serde_json::from_value(v).map_err(|e| e.to_string()))?;
        tools.extend(page.tools);
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    Ok(tools)
}

/// An RPC failure in the words /status and the start notice use.
fn why(error: &rpc::Error, waited: Duration) -> String {
    match error {
        rpc::Error::Closed { why, .. } => why.clone(),
        rpc::Error::Remote(refused) => refused.message.clone(),
        rpc::Error::TimedOut => {
            let secs = waited.as_secs().to_string();
            fill(&DATA.text.timed_out, &[("secs", &secs)])
        }
    }
}

/// A server played by a test over an `Rpc`'s channels.
#[cfg(test)]
pub mod testing {
    use super::*;

    /// What a played server does with a request.
    #[derive(Clone)]
    pub enum Played {
        Answer(Value),
        /// Answers with this error.
        Refuses(Value),
        /// Leaves it unanswered.
        Silent,
        /// Stops, as a program that exits.
        Dies,
    }

    /// A server's answer to `initialize`.
    pub fn hello(version: &str) -> Value {
        json!({"protocolVersion": version, "capabilities": {"tools": {}}})
    }

    /// A tool's answer of one text.
    pub fn said(text: &str) -> Value {
        json!({"content": [{"type": "text", "text": text}]})
    }

    /// Plays a server: each request's method and params are met by `play`.
    pub fn serve(play: impl Fn(&str, &Value) -> Played + Send + 'static) -> Rpc {
        let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let (in_tx, in_rx) = tokio::sync::mpsc::unbounded_channel::<Result<String, String>>();
        tokio::spawn(async move {
            while let Some(line) = out_rx.recv().await {
                let message: Value = serde_json::from_str(&line).unwrap();
                let (Some(id), Some(method)) = (message.get("id"), message["method"].as_str())
                else {
                    continue;
                };
                match play(method, &message["params"]) {
                    Played::Answer(result) => {
                        let reply = json!({"jsonrpc": "2.0", "id": id, "result": result});
                        let _ = in_tx.send(Ok(reply.to_string()));
                    }
                    Played::Refuses(error) => {
                        let reply = json!({"jsonrpc": "2.0", "id": id, "error": error});
                        let _ = in_tx.send(Ok(reply.to_string()));
                    }
                    Played::Silent => {}
                    Played::Dies => break,
                }
            }
        });
        Rpc::new(out_tx, in_rx, "it exited".into())
    }

    /// A run offering `tools` whose calls are met by `play`, given their params; one left
    /// unanswered times out within a second.
    pub fn played(
        tools: Vec<ToolInfo>,
        play: impl Fn(&Value) -> Played + Send + 'static,
    ) -> Running {
        over(tools, serve(move |_, params| play(params)))
    }

    /// A run offering `tools` that has stopped already.
    pub fn stopped(tools: Vec<ToolInfo>) -> Running {
        let (outgoing, _) = tokio::sync::mpsc::unbounded_channel();
        let (_, incoming) = tokio::sync::mpsc::unbounded_channel::<Result<String, String>>();
        over(tools, Rpc::new(outgoing, incoming, "it exited".into()))
    }

    fn over(tools: Vec<ToolInfo>, rpc: Rpc) -> Running {
        Running {
            tools: Mutex::new(tools),
            allowed: None,
            instructions: None,
            rpc,
            limit: Duration::from_secs(1),
            stderr: None,
            link: Mutex::new(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{Played, hello, serve};
    use super::*;

    #[tokio::test]
    async fn the_handshake_follows_pages_of_tools() {
        let rpc = serve(|method, params| {
            Played::Answer(match method {
                "initialize" => hello("2025-06-18"),
                _ if params.get("cursor").is_none() => {
                    json!({"tools": [{"name": "a"}], "nextCursor": "2"})
                }
                _ => json!({"tools": [{"name": "b"}]}),
            })
        });
        let tools = handshake(&rpc).await.unwrap().tools;
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["a", "b"]);
    }

    #[test]
    fn a_tools_setting_offers_only_what_it_names() {
        let listed: Vec<ToolInfo> = ["get_issue", "get_pr", "delete_repo"]
            .iter()
            .map(|name| serde_json::from_value(json!({"name": name})).unwrap())
            .collect();
        let names = |allowed: Option<&[String]>| -> Vec<String> {
            offered(listed.clone(), allowed)
                .into_iter()
                .map(|t| t.name)
                .collect()
        };
        assert_eq!(names(None).len(), 3);
        let allowed = ["get_*".to_owned()];
        assert_eq!(names(Some(&allowed)), ["get_issue", "get_pr"]);
    }

    #[tokio::test]
    async fn a_server_speaking_another_version_is_refused() {
        let rpc = serve(|_, _| Played::Answer(hello("1999-01-01")));
        let why = handshake(&rpc).await.unwrap_err();
        assert!(
            why.contains("1999-01-01") && why.contains("2025-06-18"),
            "{why}"
        );
    }

    /// A server that refuses `initialize`, and answers the rest with `play`.
    fn refusing(play: impl Fn(&str, &Value) -> Played + Send + 'static) -> Rpc {
        serve(move |method, params| match method {
            "initialize" => Played::Refuses(json!({"code": -32601, "message": "what is that"})),
            _ => play(method, params),
        })
    }

    #[tokio::test]
    async fn a_server_that_knows_no_handshake_is_told_all_with_each_request() {
        let rpc = refusing(|method, params| {
            let meta = &params["_meta"];
            assert_eq!(meta[protocol::VERSION], "2026-07-28", "{method}");
            assert_eq!(
                meta["io.modelcontextprotocol/clientInfo"]["name"],
                "crowbot"
            );
            assert!(meta["io.modelcontextprotocol/clientCapabilities"].is_object());
            Played::Answer(match method {
                "server/discover" => json!({"supportedVersions": ["2026-07-28"],
                    "capabilities": {"tools": {}}, "instructions": "Ask nicely."}),
                _ => json!({"resultType": "complete", "tools": [{"name": "a"}]}),
            })
        });
        let found = handshake(&rpc).await.unwrap();
        assert_eq!(found.instructions.as_deref(), Some("Ask nicely."));
        assert_eq!(found.tools.len(), 1);
    }

    #[tokio::test]
    async fn a_server_of_a_version_still_to_come_says_which_it_speaks() {
        let newer = ["2031-01-01"];
        let refuses = json!({"code": -32022, "message": "no", "data": {"supported": newer}});
        let answers = json!({"supportedVersions": newer, "capabilities": {}});
        for (said, play) in [
            ("refused", Played::Refuses(refuses)),
            ("answered", Played::Answer(answers)),
        ] {
            let rpc = refusing(move |_, _| play.clone());
            let why = handshake(&rpc).await.unwrap_err();
            let named = why.contains("2031-01-01") && why.contains("2026-07-28");
            assert!(named, "{said}: {why}");
        }
    }

    #[tokio::test]
    async fn a_server_that_refuses_either_way_says_why_it_refused_the_first() {
        let rpc = refusing(|_, _| Played::Refuses(json!({"code": -32601, "message": "nor that"})));
        assert_eq!(handshake(&rpc).await.unwrap_err(), "what is that");
    }

    #[test]
    fn what_a_server_asks_back_is_said_and_is_no_answer() {
        let finished = |answer: Value| {
            let result: CallResult = serde_json::from_value(answer).unwrap();
            result.finished().map(|done| done.content)
        };
        let asks = json!({"resultType": "input_required", "inputRequests": {
            "who": {"method": "elicitation/create", "params": {"message": "Who are you?"}},
            "why": {"method": "roots/list"}}});
        let why = finished(asks).unwrap_err();
        assert!(why.contains("Who are you?; roots/list"), "{why}");
        let later = json!({"resultType": "input_required", "requestState": "x"});
        let why = finished(later).unwrap_err();
        assert!(why.contains("did not say what"), "{why}");
        let why = finished(json!({"resultType": "task"})).unwrap_err();
        assert!(why.contains("task"), "{why}");
        assert!(finished(json!({"resultType": "complete", "content": []})).is_ok());
    }

    #[tokio::test]
    async fn a_server_that_lists_forever_is_cut_off() {
        let rpc = serve(|method, _| {
            Played::Answer(match method {
                "initialize" => hello("2025-06-18"),
                _ => json!({"tools": [{"name": "again"}], "nextCursor": "more"}),
            })
        });
        let tools = handshake(&rpc).await.unwrap().tools;
        assert_eq!(tools.len(), limits::get().mcp.list_pages.value);
    }
}
