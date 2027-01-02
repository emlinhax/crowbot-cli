//! The MCP messages crowbot sends and reads, as far as it reads them.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::data;
use crate::release;
use crate::text::template::fill;

pub static DATA: LazyLock<Data> = data::load!("mcp.toml");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Data {
    pub protocol: String,
    pub accepted: Vec<String>,
    pub stateless: Vec<String>,
    pub client: String,
    pub text: Text,
    pub gist: Gist,
}

/// How the line that matters is found in what a failed server printed (why.rs).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Gist {
    pub errors: Vec<String>,
    pub aside: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Text {
    pub not_found: String,
    pub no_start: String,
    pub timed_out: String,
    pub version: String,
    pub closed: String,
    pub said: String,
    pub not_running: String,
    pub starting: String,
    pub started_again: String,
    pub stopped: String,
    pub not_again: String,
    pub unsure: String,
    pub changed: String,
    pub http_status: String,
    pub forgotten: String,
    pub too_long: String,
    pub wants_input: String,
    pub wants_unsaid: String,
    pub unknown_result: String,
    pub bad_header: String,
}

/// What `initialize` asks with: the version crowbot speaks, no capabilities of its own.
pub fn initialize() -> Value {
    json!({
        "protocolVersion": DATA.protocol,
        "capabilities": {},
        "clientInfo": {"name": DATA.client, "version": release::shown()},
    })
}

/// Where a request says which version it speaks, from 2026-07-28 on.
pub const VERSION: &str = "io.modelcontextprotocol/protocolVersion";

/// JSON-RPC's code for a version the server does not speak; the error's data names those it does.
pub const UNSUPPORTED_VERSION: i64 = -32022;

/// What every request carries in `_meta` to a server without a handshake: what `initialize` said
/// once.
pub fn meta(version: &str) -> Value {
    json!({
        VERSION: version,
        "io.modelcontextprotocol/clientInfo": {"name": DATA.client, "version": release::shown()},
        "io.modelcontextprotocol/clientCapabilities": {},
    })
}

/// A server's answer to `server/discover`.
#[derive(Deserialize)]
pub struct Discovered {
    #[serde(rename = "supportedVersions")]
    pub versions: Vec<String>,
    /// How to use its tools, for the model.
    #[serde(default)]
    pub instructions: Option<String>,
}

#[derive(Deserialize)]
pub struct Initialized {
    #[serde(rename = "protocolVersion")]
    pub protocol_version: String,
    /// How to use its tools, for the model.
    #[serde(default)]
    pub instructions: Option<String>,
}

/// One page of `tools/list`.
#[derive(Deserialize)]
pub struct ToolPage {
    #[serde(default)]
    pub tools: Vec<ToolInfo>,
    #[serde(rename = "nextCursor", default)]
    pub next_cursor: Option<String>,
}

/// A tool as its server describes it.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct ToolInfo {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// A JSON Schema of its arguments.
    #[serde(rename = "inputSchema", default)]
    pub input_schema: Value,
    #[serde(default)]
    pub annotations: Annotations,
    /// Why crowbot cannot call it, when it cannot.
    #[serde(skip)]
    pub unusable: Option<String>,
}

/// What a server says of how a tool behaves; hints, not promises.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct Annotations {
    /// It changes nothing.
    #[serde(rename = "readOnlyHint", default)]
    pub read_only: bool,
}

/// What `tools/call` asks with.
pub fn call(tool: &str, arguments: Value) -> Value {
    json!({"name": tool, "arguments": arguments})
}

/// A tool's answer: its content, and whether the tool itself failed.
#[derive(Debug, Deserialize)]
pub struct CallResult {
    #[serde(default)]
    pub content: Vec<Value>,
    /// The same answer as JSON, from a tool that declares an output schema.
    #[serde(rename = "structuredContent", default)]
    pub structured: Option<Value>,
    #[serde(rename = "isError", default)]
    pub is_error: bool,
    /// Whether this is the answer; always, from a server that does not say.
    #[serde(rename = "resultType", default)]
    result_type: Option<String>,
    /// What the server wants to know before it answers, by names of its own.
    #[serde(rename = "inputRequests", default)]
    input_requests: BTreeMap<String, Value>,
}

impl CallResult {
    /// The answer, or why there is none yet.
    // CEILING: what a server asks back is told to the model, not put to the user. Upgrade: a card
    // for `elicitation/create`, and the call made again with what was answered.
    pub fn finished(self) -> Result<Self, String> {
        match self.result_type.as_deref() {
            None | Some("complete") => Ok(self),
            Some("input_required") => {
                let asked = self.input_requests.values().map(|request| {
                    let message = request["params"]["message"].as_str();
                    message.or(request["method"].as_str()).unwrap_or_default()
                });
                let mut asks = asked.collect::<Vec<_>>().join("; ");
                if asks.is_empty() {
                    asks.clone_from(&DATA.text.wants_unsaid);
                }
                Err(fill(&DATA.text.wants_input, &[("asks", &asks)]))
            }
            Some(other) => Err(fill(&DATA.text.unknown_result, &[("type", other)])),
        }
    }
}
