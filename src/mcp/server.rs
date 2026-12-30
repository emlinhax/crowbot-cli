//! One MCP server: started as the program config.toml names or reached at its URL, introduced
//! (`initialize`), its tools listed, called, and stopped with the session.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use crate::auth;
use crate::config::limits;
use crate::config::paths::Paths;
use crate::io;
use crate::io::http::Http;
use crate::io::proc::child::{self, Process, Service, Stderr};
use crate::mcp::config::{self, Reach};
use crate::mcp::http;
use crate::mcp::protocol::{
    self, CallResult, DATA, Initialized, PromptInfo, PromptPage, PromptResult, ResourceInfo,
    ResourcePage, ResourceResult, ToolInfo, ToolPage,
};
use crate::mcp::rpc::{self, Rpc};
use crate::text::template::fill;
use crate::text::wildcard::wildcard;
use crate::tools::{Registry, WeakRegistry};

pub struct Server {
    pub name: String,
    /// What it said of how to use them, when it said anything.
    pub instructions: Option<String>,
    caller: Caller,
}

/// What crowbot holds of a running server, and so what stopping it takes.
enum Link {
    /// A program crowbot started; boxed, as on Windows its job handle makes it the far larger.
    Program(Box<Process>),
    /// A server at a URL: the task carrying crowbot's messages to it.
    Url(http::Connection),
}

struct Live {
    rpc: Arc<Rpc>,
    link: Option<Link>,
    /// What a program crowbot started prints on stderr; a server at a URL has none.
    stderr: Option<Stderr>,
}

/// What a stopped server needs to start again, once, when a call finds it gone.
struct Restart {
    cfg: config::Server,
    paths: Paths,
    web: Http,
}

struct Inner {
    server: String,
    limit: Duration,
    /// The `tools` setting, applied again when the server re-lists its tools.
    filter: Option<Vec<String>>,
    /// Whether a call has said yet that the server stopped.
    told_stopped: AtomicBool,
    /// Its tools as last listed.
    tools: Mutex<Vec<ToolInfo>>,
    omitted: Mutex<Vec<String>>,
    /// Its static resources and prompt templates, listed once at the handshake.
    resources: Mutex<Vec<ResourceInfo>>,
    prompts: Mutex<Vec<PromptInfo>>,
    live: Mutex<Option<Live>>,
    restart: Option<Restart>,
    /// The registry its tools were added to, so a changed list replaces them there.
    registry: Mutex<WeakRegistry>,
    /// Serialises re-listing and reconnecting.
    refreshing: tokio::sync::Mutex<()>,
}

/// The way to call a server's tools, which they all share.
#[derive(Clone)]
pub struct Caller {
    inner: Arc<Inner>,
}

/// Why a call came back with no answer.
#[derive(Debug)]
pub struct Failed {
    pub why: String,
    /// That the server stopped, for the first call to find it so: said once a session.
    pub stopped: Option<String>,
}

impl Server {
    /// Starts server `name` in the project, or reaches it at its URL, and asks for its tools;
    /// `Err` says why it is not running, with the end of what it printed when it printed anything.
    pub async fn start(
        name: &str,
        cfg: &config::Server,
        paths: &Paths,
        web: &Http,
    ) -> Result<Self, String> {
        let Opened {
            rpc,
            link,
            stderr,
            introduced,
        } = open(cfg, paths, web).await?;
        let Introduced {
            tools,
            omitted,
            resources,
            prompts,
            instructions,
        } = introduced;
        let tools = offered(tools, cfg.tools.as_deref());
        let caller = Caller {
            inner: Arc::new(Inner {
                server: name.to_owned(),
                limit: call_limit(cfg),
                filter: cfg.tools.clone(),
                told_stopped: AtomicBool::new(false),
                tools: Mutex::new(tools),
                omitted: Mutex::new(omitted),
                resources: Mutex::new(resources),
                prompts: Mutex::new(prompts),
                live: Mutex::new(Some(Live {
                    rpc,
                    link: Some(link),
                    stderr,
                })),
                restart: Some(Restart {
                    cfg: cfg.clone(),
                    paths: paths.clone(),
                    web: web.clone(),
                }),
                registry: Mutex::default(),
                refreshing: tokio::sync::Mutex::new(()),
            }),
        };
        Ok(Self {
            name: name.to_owned(),
            instructions,
            caller,
        })
    }

    pub fn caller(&self) -> Caller {
        self.caller.clone()
    }

    /// The tools it offers now: those it last listed that its `tools` setting lets through.
    pub fn tools(&self) -> Vec<ToolInfo> {
        self.caller.tools()
    }

    /// Static resources the server listed.
    pub fn resources(&self) -> Vec<ResourceInfo> {
        self.caller.resources()
    }

    /// Prompt templates the server listed.
    pub fn prompts(&self) -> Vec<PromptInfo> {
        self.caller.prompts()
    }

    /// Whether it has stopped since it started.
    pub fn stopped(&self) -> bool {
        self.caller.stopped()
    }

    /// Closes its stdin, gives it `mcp.stop_ms` to finish, then ends it; a server at a URL is
    /// only let go.
    pub async fn stop(self) {
        self.caller.stop().await;
    }
}

impl Link {
    async fn stop(self) {
        match self {
            Self::Program(process) => process.stop(limits::get().mcp.stop_ms.ms()).await,
            Self::Url(connection) => drop(connection),
        }
    }
}

/// What starting a server produced before it is put behind a `Caller`.
struct Opened {
    rpc: Arc<Rpc>,
    link: Link,
    stderr: Option<Stderr>,
    introduced: Introduced,
}

fn call_limit(cfg: &config::Server) -> Duration {
    cfg.timeout_secs
        .map_or(limits::get().mcp.call_secs.secs(), Duration::from_secs)
}

/// Starts the program or opens the URL and runs the handshake, stopping it again on failure.
async fn open(cfg: &config::Server, paths: &Paths, web: &Http) -> Result<Opened, String> {
    let text = &DATA.text;
    let limits = &limits::get().mcp;
    let limit = call_limit(cfg);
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
        Ok(introduced) => Ok(Opened {
            rpc: Arc::new(rpc),
            link,
            stderr,
            introduced,
        }),
        Err(why) => {
            link.stop().await;
            Err(said(&why, stderr.as_ref()).await)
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
        unset: auth::hidden_env(),
        line_bytes: limits.line_bytes.value,
        stderr_bytes: limits.stderr_bytes.value,
    })
    .map_err(|e| fill(&text.no_start, &[("error", &e.to_string())]))
}

impl Caller {
    /// Remembers the registry this server's tools joined, so a re-list replaces them there.
    pub(crate) fn bind_registry(&self, registry: &Registry) {
        *self.inner.registry.lock().unwrap() = registry.downgrade();
    }

    pub fn tools(&self) -> Vec<ToolInfo> {
        self.inner.tools.lock().unwrap().clone()
    }

    pub(crate) fn take_notices(&self) -> Vec<String> {
        let omitted = std::mem::take(&mut *self.inner.omitted.lock().unwrap());
        omitted
            .iter()
            .map(|tool| {
                fill(
                    &DATA.text.invalid_tool,
                    &[("server", &self.inner.server), ("tool", tool)],
                )
            })
            .collect()
    }

    pub fn resources(&self) -> Vec<ResourceInfo> {
        self.inner.resources.lock().unwrap().clone()
    }

    pub fn prompts(&self) -> Vec<PromptInfo> {
        self.inner.prompts.lock().unwrap().clone()
    }

    pub fn stopped(&self) -> bool {
        match self.rpc() {
            Some(rpc) => rpc.closed().is_some(),
            None => true,
        }
    }

    fn rpc(&self) -> Option<Arc<Rpc>> {
        self.inner
            .live
            .lock()
            .unwrap()
            .as_ref()
            .map(|live| Arc::clone(&live.rpc))
    }

    fn read_only(&self, name: &str) -> Option<bool> {
        let tools = self.inner.tools.lock().unwrap();
        let mut hints = tools
            .iter()
            .filter(|tool| tool.name == name)
            .map(|tool| tool.annotations.read_only);
        let hint = hints.next()?;
        hints.all(|other| other == hint).then_some(hint)
    }

    async fn stop(&self) {
        let live = self.inner.live.lock().unwrap().take();
        if let Some(live) = live
            && let Some(link) = live.link
        {
            link.stop().await;
        }
    }

    pub async fn call(&self, tool: &str, arguments: Value) -> Result<CallResult, Failed> {
        self.call_checked(tool, arguments, self.read_only(tool).unwrap_or(false))
            .await
    }

    /// Keep the hint that governed the permission check, even across a reconnect.
    pub(crate) async fn call_checked(
        &self,
        tool: &str,
        arguments: Value,
        read_only: bool,
    ) -> Result<CallResult, Failed> {
        let answer = self
            .request(
                "tools/call",
                protocol::call(tool, arguments),
                Some((tool, read_only)),
            )
            .await?;
        serde_json::from_value(answer).map_err(|e| Failed {
            why: outcome(e.to_string(), read_only),
            stopped: None,
        })
    }

    /// Reads a static resource (`resources/read`).
    pub async fn read_resource(&self, uri: &str) -> Result<ResourceResult, Failed> {
        let answer = self
            .request("resources/read", json!({"uri": uri}), None)
            .await?;
        serde_json::from_value(answer).map_err(|e| Failed {
            why: e.to_string(),
            stopped: None,
        })
    }

    /// Gets a prompt template (`prompts/get`) with the model's arguments.
    pub async fn get_prompt(&self, name: &str, arguments: Value) -> Result<PromptResult, Failed> {
        let mut params = json!({"name": name});
        if !arguments.as_object().is_some_and(|o| o.is_empty()) {
            params["arguments"] = arguments;
        }
        let answer = self.request("prompts/get", params, None).await?;
        serde_json::from_value(answer).map_err(|e| Failed {
            why: e.to_string(),
            stopped: None,
        })
    }

    async fn request(
        &self,
        method: &str,
        params: Value,
        tool: Option<(&str, bool)>,
    ) -> Result<Value, Failed> {
        let read_only = tool.is_none_or(|(_, hint)| hint);
        let mut restarted = false;
        loop {
            // Snapshot the connection and its catalog together, but don't serialize calls.
            let (rpc, stderr) = {
                let _guard = self.inner.refreshing.lock().await;
                if tool.is_some()
                    && let Some(rpc) = self.rpc()
                    && rpc.take_tools_changed()
                    && rpc.closed().is_none()
                {
                    self.refresh(&rpc).await?;
                }
                let live = self.inner.live.lock().unwrap();
                let Some(live) = live.as_ref() else {
                    return Err(Failed {
                        why: DATA.text.closed.clone(),
                        stopped: None,
                    });
                };
                if let Some((name, hint)) = tool
                    && self.read_only(name) != Some(hint)
                {
                    return Err(Failed {
                        why: fill(&DATA.text.changed, &[("tool", name)]),
                        stopped: None,
                    });
                }
                (live.rpc.clone(), live.stderr.clone())
            };
            let error = match rpc.request(method, params.clone(), self.inner.limit).await {
                Ok(answer) => return Ok(answer),
                Err(error) => error,
            };
            let unsent = matches!(error, rpc::Error::Unsent(_));
            let disconnected = unsent || matches!(error, rpc::Error::Closed(_));
            if disconnected && !restarted && (unsent || read_only) && self.restart().await {
                restarted = true;
                continue;
            }
            let mut why = why(&error, self.inner.limit);
            let mut stopped = None;
            if disconnected {
                why = said(&why, stderr.as_ref()).await;
                if self
                    .rpc()
                    .is_some_and(|current| Arc::ptr_eq(&rpc, &current))
                    && !self.inner.told_stopped.swap(true, Ordering::Relaxed)
                {
                    stopped = Some(fill(
                        &DATA.text.stopped,
                        &[("server", &self.inner.server), ("why", &why)],
                    ));
                }
            }
            if matches!(error, rpc::Error::Closed(_) | rpc::Error::TimedOut) {
                why = outcome(why, read_only);
            }
            return Err(Failed { why, stopped });
        }
    }

    /// Lists the tools again after `notifications/tools/list_changed`.
    async fn refresh(&self, rpc: &Rpc) -> Result<(), Failed> {
        let wait = limits::get().mcp.start_secs.secs();
        let (tools, omitted) = match list_tools(rpc, wait).await {
            Ok(listed) => listed,
            // The tool request itself will be Unsent, allowing a reconnect.
            Err(_) if rpc.closed().is_some() => return Ok(()),
            Err(error) => {
                rpc.retry_refresh();
                return Err(Failed {
                    why: why(&error, wait),
                    stopped: None,
                });
            }
        };
        self.inner.omitted.lock().unwrap().extend(omitted);
        let tools = offered(tools, self.inner.filter.as_deref());
        *self.inner.tools.lock().unwrap() = tools.clone();
        self.sync_registry(&tools);
        Ok(())
    }

    /// Starts the server again once, after a call found it stopped; `false` when it cannot.
    async fn restart(&self) -> bool {
        let Some(info) = &self.inner.restart else {
            return false;
        };
        let _guard = self.inner.refreshing.lock().await;
        if self.rpc().is_some_and(|rpc| rpc.closed().is_none()) {
            return true;
        }
        let Ok(Opened {
            rpc,
            link,
            stderr,
            introduced,
        }) = open(&info.cfg, &info.paths, &info.web).await
        else {
            return false;
        };
        let Introduced {
            tools,
            omitted,
            resources,
            prompts,
            instructions: _,
        } = introduced;
        let tools = offered(tools, self.inner.filter.as_deref());
        let old = {
            let mut live = self.inner.live.lock().unwrap();
            *self.inner.tools.lock().unwrap() = tools.clone();
            self.inner.omitted.lock().unwrap().extend(omitted);
            *self.inner.resources.lock().unwrap() = resources;
            *self.inner.prompts.lock().unwrap() = prompts;
            live.replace(Live {
                rpc,
                link: Some(link),
                stderr,
            })
        };
        self.inner.told_stopped.store(false, Ordering::Relaxed);
        if let Some(old) = old
            && let Some(link) = old.link
        {
            link.stop().await;
        }
        self.sync_registry(&tools);
        true
    }

    fn sync_registry(&self, tools: &[ToolInfo]) {
        let registry = self.inner.registry.lock().unwrap().upgrade();
        if let Some(registry) = registry {
            crate::tools::mcp::replace(
                &registry,
                &self.inner.server,
                tools,
                &self.resources(),
                &self.prompts(),
                self.clone(),
            );
        }
    }
}

fn outcome(why: String, read_only: bool) -> String {
    if read_only {
        why
    } else {
        fill(&DATA.text.uncertain, &[("why", &why)])
    }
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
async fn said(why: &str, stderr: Option<&Stderr>) -> String {
    let Some(stderr) = stderr else {
        return why.to_owned();
    };
    let stderr = stderr.tail(limits::get().mcp.stop_ms.ms()).await;
    match stderr.is_empty() {
        true => why.to_owned(),
        false => fill(&DATA.text.said, &[("why", why), ("stderr", &stderr)]),
    }
}

/// What a server told crowbot when introduced.
#[derive(Debug)]
pub struct Introduced {
    pub tools: Vec<ToolInfo>,
    pub omitted: Vec<String>,
    pub resources: Vec<ResourceInfo>,
    pub prompts: Vec<PromptInfo>,
    pub instructions: Option<String>,
}

/// Introduces crowbot, checks the version the server answers with, and lists its tools.
// CEILING: the `initialize` handshake of 2025-06-18 and before; 2026-07-28 replaces it with
// `server/discover`, which servers on that version alone would expect. Upgrade: probe
// `server/discover` first and fall back to `initialize`.
pub async fn handshake(rpc: &Rpc) -> Result<Introduced, String> {
    let wait = limits::get().mcp.start_secs.secs();
    let answer = rpc
        .request("initialize", protocol::initialize(), wait)
        .await
        .map_err(|e| why(&e, wait))?;
    let hello: Initialized = serde_json::from_value(answer).map_err(|e| e.to_string())?;
    if !DATA.accepted.contains(&hello.protocol_version) {
        let accepted = DATA.accepted.join(", ");
        return Err(fill(
            &DATA.text.version,
            &[
                ("version", &hello.protocol_version),
                ("accepted", &accepted),
            ],
        ));
    }
    rpc.notify("notifications/initialized", json!({}));
    // Older servers sometimes omit capabilities entirely; keep probing tools for those.
    let caps = hello.capabilities.as_ref();
    let (tools, omitted) = if caps.is_none_or(|c| c.tools.is_some()) {
        list_tools(rpc, wait).await.map_err(|e| why(&e, wait))?
    } else {
        (Vec::new(), Vec::new())
    };
    let resources = if caps.is_some_and(|c| c.resources.is_some()) {
        list_resources(rpc, wait).await.map_err(|e| why(&e, wait))?
    } else {
        Vec::new()
    };
    let prompts = if caps.is_some_and(|c| c.prompts.is_some()) {
        list_prompts(rpc, wait).await.map_err(|e| why(&e, wait))?
    } else {
        Vec::new()
    };
    Ok(Introduced {
        tools,
        omitted,
        resources,
        prompts,
        instructions: hello.instructions.filter(|text| !text.trim().is_empty()),
    })
}

/// Every static resource a server lists, following `nextCursor` up to `mcp.list_pages`.
async fn list_resources(rpc: &Rpc, wait: Duration) -> Result<Vec<ResourceInfo>, rpc::Error> {
    let mut resources = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..limits::get().mcp.list_pages.value {
        let params = cursor
            .as_ref()
            .map_or(json!({}), |c| json!({ "cursor": c }));
        let page: ResourcePage =
            rpc.request("resources/list", params, wait)
                .await
                .and_then(|v| {
                    serde_json::from_value(v).map_err(|e| rpc::Error::Remote(e.to_string()))
                })?;
        resources.extend(page.resources);
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    Ok(resources)
}

/// Every prompt template a server lists, following `nextCursor` up to `mcp.list_pages`.
async fn list_prompts(rpc: &Rpc, wait: Duration) -> Result<Vec<PromptInfo>, rpc::Error> {
    let mut prompts = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..limits::get().mcp.list_pages.value {
        let params = cursor
            .as_ref()
            .map_or(json!({}), |c| json!({ "cursor": c }));
        let page: PromptPage = rpc
            .request("prompts/list", params, wait)
            .await
            .and_then(|v| {
                serde_json::from_value(v).map_err(|e| rpc::Error::Remote(e.to_string()))
            })?;
        prompts.extend(page.prompts);
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    Ok(prompts)
}

/// Every tool a server lists, following `nextCursor` up to `mcp.list_pages`.
async fn list_tools(rpc: &Rpc, wait: Duration) -> Result<(Vec<ToolInfo>, Vec<String>), rpc::Error> {
    let mut tools = Vec::new();
    let mut omitted = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..limits::get().mcp.list_pages.value {
        let params = cursor
            .as_ref()
            .map_or(json!({}), |c| json!({ "cursor": c }));
        let page: ToolPage = rpc
            .request("tools/list", params, wait)
            .await
            .and_then(|v| {
                serde_json::from_value(v).map_err(|e| rpc::Error::Remote(e.to_string()))
            })?;
        for raw in page.tools {
            match ToolInfo::listed(raw) {
                Ok(tool) => tools.push(tool),
                Err(name) => omitted.push(name),
            }
        }
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    Ok((tools, omitted))
}

/// An RPC failure in the words /status and the start notice use.
fn why(error: &rpc::Error, waited: Duration) -> String {
    match error {
        rpc::Error::Unsent(why) | rpc::Error::Closed(why) | rpc::Error::Remote(why) => why.clone(),
        rpc::Error::TimedOut => {
            let secs = waited.as_secs().to_string();
            fill(&DATA.text.timed_out, &[("secs", &secs)])
        }
    }
}

/// A server's answer to `initialize`, for tests that play the server.
#[cfg(test)]
pub fn hello(version: &str) -> Value {
    json!({"protocolVersion": version, "capabilities": {"tools": {}}})
}

/// Plays a server over an `Rpc`'s channels: each request's method and params answered by
/// `answer`, or left unanswered when it gives `None`.
#[cfg(test)]
fn serve(answer: impl Fn(&str, &Value) -> Option<Value> + Send + 'static) -> Rpc {
    let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let (in_tx, in_rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(line) = out_rx.recv().await {
            let message: Value = serde_json::from_str(&line).unwrap();
            let (Some(id), Some(method)) = (message.get("id"), message["method"].as_str()) else {
                continue;
            };
            if let Some(result) = answer(method, &message["params"]) {
                let reply = json!({"jsonrpc": "2.0", "id": id, "result": result});
                let _ = in_tx.send(Ok(reply.to_string()));
            }
        }
    });
    Rpc::new(out_tx, in_rx, "it stopped".into())
}

/// A caller whose server is played by `answer`, as `serve` plays one; a call it leaves
/// unanswered times out within a second.
#[cfg(test)]
pub fn playing(answer: impl Fn(&str, &Value) -> Option<Value> + Send + 'static) -> Caller {
    played(serve(answer))
}

/// A caller whose server has stopped already.
#[cfg(test)]
pub fn stopped() -> Caller {
    let (out_tx, out_rx) = tokio::sync::mpsc::unbounded_channel();
    let (in_tx, in_rx) = tokio::sync::mpsc::unbounded_channel();
    drop((out_rx, in_tx));
    played(Rpc::new(out_tx, in_rx, "it exited".into()))
}

#[cfg(test)]
fn played(rpc: Rpc) -> Caller {
    Caller {
        inner: Arc::new(Inner {
            server: "fake".into(),
            limit: Duration::from_secs(1),
            filter: None,
            told_stopped: AtomicBool::new(false),
            tools: Mutex::new(
                ["echo", "wait"]
                    .into_iter()
                    .map(|name| ToolInfo::listed(json!({"name": name})).unwrap())
                    .collect(),
            ),
            omitted: Mutex::default(),
            resources: Mutex::new(Vec::new()),
            prompts: Mutex::new(Vec::new()),
            live: Mutex::new(Some(Live {
                rpc: Arc::new(rpc),
                link: None,
                stderr: None,
            })),
            restart: None,
            registry: Mutex::default(),
            refreshing: tokio::sync::Mutex::new(()),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_stale_read_only_permission_never_reaches_a_changed_or_missing_tool() {
        let caller = playing(|_, _| Some(json!({"content": []})));
        for name in ["echo", "missing"] {
            let err = caller
                .call_checked(name, json!({}), true)
                .await
                .unwrap_err();
            assert!(err.why.contains("not sent"));
            assert!(err.stopped.is_none());
        }
    }

    #[tokio::test]
    async fn a_changed_tool_list_is_relisted_and_replaces_the_registry_tools() {
        let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let (in_tx, in_rx) = tokio::sync::mpsc::unbounded_channel();
        let notify = in_tx.clone();
        tokio::spawn(async move {
            while let Some(line) = out_rx.recv().await {
                let message: Value = serde_json::from_str(&line).unwrap();
                let (Some(id), Some(method)) = (message.get("id"), message["method"].as_str())
                else {
                    continue;
                };
                let result = match method {
                    "tools/list" => json!({"tools": [
                        {"name": "fresh", "description": "d", "inputSchema": {"type": "object"}},
                        {"name": "broken", "inputSchema": {"type": "string"}}
                    ]}),
                    "tools/call" => json!({"content": [{"type": "text", "text": "ok"}]}),
                    _ => continue,
                };
                let _ = in_tx.send(Ok(
                    json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string()
                ));
            }
        });
        let caller = played(Rpc::new(out_tx, in_rx, "stopped".into()));
        let registry = Registry::builtin(None);
        caller.bind_registry(&registry);
        notify
            .send(Ok(
                json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}).to_string(),
            ))
            .unwrap();
        crate::io::clock::sleep(Duration::from_millis(50)).await;
        let done = caller.call("fresh", json!({})).await.unwrap();
        assert_eq!(done.content[0]["text"], "ok");
        let names = registry.each_name();
        assert!(names.iter().any(|n| n == "fake__fresh"), "{names:?}");
        assert!(!names.iter().any(|n| n == "fake__broken"));
        let notes = caller.take_notices();
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("broken"));
        assert!(caller.take_notices().is_empty());
    }

    #[tokio::test]
    async fn the_handshake_follows_pages_of_tools() {
        let rpc = serve(|method, params| match method {
            "initialize" => Some(hello("2025-06-18")),
            "tools/list" if params.get("cursor").is_none() => {
                Some(json!({"tools": [{"name": "a"}], "nextCursor": "2"}))
            }
            "tools/list" => Some(json!({"tools": [{"name": "b"}]})),
            _ => None,
        });
        let tools = handshake(&rpc).await.unwrap().tools;
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["a", "b"]);
    }

    #[tokio::test]
    async fn a_malformed_entry_does_not_hide_its_neighbors_or_the_next_page() {
        let rpc = serve(|method, params| match method {
            "initialize" => Some(hello("2025-06-18")),
            "tools/list" if params.get("cursor").is_none() => Some(json!({
                "tools": [
                    {"name": "a"}, null, {"name": "bad", "inputSchema": null},
                    {"name": "hint", "annotations": {"readOnlyHint": "yes"}},
                    {"name": "b", "inputSchema": {"properties": {}}}
                ], "nextCursor": "2"
            })),
            "tools/list" => Some(json!({"tools": [{"name": "c"}]})),
            _ => None,
        });
        let intro = handshake(&rpc).await.unwrap();
        let names: Vec<_> = intro.tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["a", "b", "c"]);
        assert_eq!(intro.omitted, ["(unnamed)", "bad", "hint"]);
        assert_eq!(intro.tools[0].input_schema["type"], "object");
    }

    #[tokio::test]
    async fn the_handshake_skips_tools_for_a_resource_only_server() {
        let rpc = serve(|method, _| match method {
            "initialize" => Some(json!({
                "protocolVersion": "2025-06-18", "capabilities": {"resources": {}}
            })),
            "resources/list" => Some(json!({"resources": [{"uri": "file:///guide"}]})),
            _ => Some(Value::Null),
        });
        let intro = handshake(&rpc).await.unwrap();
        assert!(intro.tools.is_empty());
        assert_eq!(intro.resources[0].uri, "file:///guide");
    }

    #[tokio::test]
    async fn the_handshake_still_probes_tools_when_capabilities_are_omitted() {
        let rpc = serve(|method, _| match method {
            "initialize" => Some(json!({"protocolVersion": "2025-06-18"})),
            "tools/list" => Some(json!({"tools": [{"name": "legacy"}]})),
            _ => Some(Value::Null),
        });
        assert_eq!(handshake(&rpc).await.unwrap().tools[0].name, "legacy");
    }

    #[tokio::test]
    async fn the_handshake_lists_resources_and_prompts_when_the_server_offers_them() {
        let rpc = serve(|method, _| match method {
            "initialize" => Some(json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {"tools": {}, "resources": {}, "prompts": {}}
            })),
            "tools/list" => Some(json!({"tools": [{"name": "tool"}]})),
            "resources/list" => Some(json!({"resources": [
                {"uri": "file:///a", "name": "a"},
                {"uri": "file:///b", "name": "b"}
            ]})),
            "prompts/list" => Some(json!({"prompts": [
                {"name": "review", "arguments": [{"name": "diff", "required": true}]}
            ]})),
            _ => None,
        });
        let introduced = handshake(&rpc).await.unwrap();
        assert_eq!(introduced.tools.len(), 1);
        let uris: Vec<&str> = introduced
            .resources
            .iter()
            .map(|r| r.uri.as_str())
            .collect();
        assert_eq!(uris, ["file:///a", "file:///b"]);
        assert_eq!(introduced.prompts[0].name, "review");
        assert!(introduced.prompts[0].arguments[0].required);
    }

    #[tokio::test]
    async fn calls_to_a_server_that_stopped_fail_and_only_the_first_says_so() {
        let caller = stopped();
        let first = caller.call("echo", json!({})).await.unwrap_err();
        let second = caller.call("echo", json!({})).await.unwrap_err();
        assert!(!first.why.contains("may already"));
        let note = first.stopped.unwrap();
        assert!(note.starts_with("MCP server fake stopped"), "{note}");
        assert!(second.stopped.is_none(), "{second:?}");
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
        let rpc = serve(|method, _| (method == "initialize").then(|| hello("1999-01-01")));
        let why = handshake(&rpc).await.unwrap_err();
        assert!(
            why.contains("1999-01-01") && why.contains("2025-06-18"),
            "{why}"
        );
    }

    #[tokio::test]
    async fn a_server_that_lists_forever_is_cut_off() {
        let rpc = serve(|method, _| match method {
            "initialize" => Some(hello("2025-06-18")),
            _ => Some(json!({"tools": [{"name": "again"}], "nextCursor": "more"})),
        });
        let tools = handshake(&rpc).await.unwrap().tools;
        assert_eq!(tools.len(), limits::get().mcp.list_pages.value);
    }
}
