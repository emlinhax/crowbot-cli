//! The MCP messages crowbot sends and reads, as far as it reads them.

use std::sync::LazyLock;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::data;
use crate::release;

pub static DATA: LazyLock<Data> = data::load!("mcp.toml");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Data {
    pub protocol: String,
    pub accepted: Vec<String>,
    pub client: String,
    pub text: Text,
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
    pub stopped: String,
    pub uncertain: String,
    pub changed: String,
    pub invalid_tool: String,
    pub unnamed: String,
    pub http_status: String,
    pub too_long: String,
}

/// What `initialize` asks with: the version crowbot speaks, no capabilities of its own.
pub fn initialize() -> Value {
    json!({
        "protocolVersion": DATA.protocol,
        "capabilities": {},
        "clientInfo": {"name": DATA.client, "version": release::shown()},
    })
}

#[derive(Deserialize)]
pub struct Initialized {
    #[serde(rename = "protocolVersion")]
    pub protocol_version: String,
    /// How to use its tools, for the model.
    #[serde(default)]
    pub instructions: Option<String>,
    #[serde(default)]
    pub capabilities: Option<Capabilities>,
}

/// What a server says it offers, when it sends a capabilities object.
#[derive(Debug, Default, Deserialize)]
pub struct Capabilities {
    #[serde(default)]
    pub tools: Option<Value>,
    #[serde(default)]
    pub resources: Option<Value>,
    #[serde(default)]
    pub prompts: Option<Value>,
}

/// One page of `tools/list`.
#[derive(Deserialize)]
pub struct ToolPage {
    #[serde(default)]
    // Decode entries separately: one bad tool must not hide the rest of the page.
    pub tools: Vec<Value>,
    #[serde(rename = "nextCursor", default)]
    pub next_cursor: Option<String>,
}

/// A static resource a server lists.
#[derive(Clone, Debug, Deserialize)]
pub struct ResourceInfo {
    pub uri: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(rename = "mimeType", default)]
    pub mime_type: Option<String>,
}

/// One page of `resources/list`.
#[derive(Deserialize)]
pub struct ResourcePage {
    #[serde(default)]
    pub resources: Vec<ResourceInfo>,
    #[serde(rename = "nextCursor", default)]
    pub next_cursor: Option<String>,
}

/// What `resources/read` answers.
#[derive(Debug, Deserialize)]
pub struct ResourceResult {
    #[serde(default)]
    pub contents: Vec<Value>,
}

/// An argument a server's prompt takes.
#[derive(Clone, Debug, Deserialize)]
pub struct PromptArgument {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub required: bool,
}

/// A prompt template a server lists.
#[derive(Clone, Debug, Deserialize)]
pub struct PromptInfo {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub arguments: Vec<PromptArgument>,
}

/// One page of `prompts/list`.
#[derive(Deserialize)]
pub struct PromptPage {
    #[serde(default)]
    pub prompts: Vec<PromptInfo>,
    #[serde(rename = "nextCursor", default)]
    pub next_cursor: Option<String>,
}

/// What `prompts/get` answers: messages with text or other content blocks.
#[derive(Debug, Deserialize)]
pub struct PromptResult {
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub messages: Vec<PromptMessage>,
}

#[derive(Debug, Deserialize)]
pub struct PromptMessage {
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub content: Value,
}

/// A tool as its server describes it.
#[derive(Clone, Debug, Deserialize)]
pub struct ToolInfo {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// A JSON Schema of its arguments.
    #[serde(rename = "inputSchema", default = "empty_schema")]
    pub input_schema: Value,
    #[serde(default)]
    pub annotations: Annotations,
}

fn empty_schema() -> Value {
    json!({})
}

impl ToolInfo {
    pub(crate) fn listed(raw: Value) -> Result<Self, String> {
        let name = raw["name"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| DATA.text.unnamed.clone())?
            .to_owned();
        let mut info: Self = serde_json::from_value(raw).map_err(|_| name.clone())?;
        let schema = &mut info.input_schema;
        if !super::schema::prepare(schema) {
            return Err(name);
        }
        // Legacy no-argument tools omit these; chat providers expect both.
        schema["type"] = json!("object");
        if schema.get("properties").is_none() {
            schema["properties"] = json!({});
        }
        Ok(info)
    }
}

/// What a server says of how a tool behaves; hints, not promises.
#[derive(Clone, Debug, Default, Deserialize)]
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
}
