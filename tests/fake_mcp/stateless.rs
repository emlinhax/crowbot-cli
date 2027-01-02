//! MCP 2026-07-28 as a server without the older versions speaks it: no `initialize`, and every
//! request says its version, its client and what that client can do.

use serde_json::{Value, json};

const VERSION: &str = "2026-07-28";

/// The error a request gets that is not as this version has it.
pub fn refusal(message: &Value) -> Option<Value> {
    if message["method"] == "initialize" {
        let why = format!("no such method: this server speaks MCP {VERSION}");
        return Some(json!({"code": -32601, "message": why}));
    }
    let meta = |name: &str| &message["params"]["_meta"][format!("io.modelcontextprotocol/{name}")];
    let version = meta("protocolVersion");
    if !version.is_string() || !meta("clientCapabilities").is_object() {
        return Some(json!({"code": -32602, "message": "_meta lacks what each request must say"}));
    }
    (version != VERSION).then(|| {
        let data = json!({"supported": [VERSION], "requested": version});
        json!({"code": -32022, "message": "Unsupported protocol version", "data": data})
    })
}

pub fn discovered(instructions: &Option<String>) -> Value {
    let mut found = json!({"supportedVersions": [VERSION], "capabilities": {"tools": {}},
        "ttlMs": 0, "cacheScope": "private"});
    if let Some(text) = instructions {
        found["instructions"] = text.as_str().into();
    }
    found
}
