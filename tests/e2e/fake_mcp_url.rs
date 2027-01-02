//! MCP servers over streamable HTTP, as the fake crowbot serves them: one of the versions with a
//! handshake and a session, and one that speaks 2026-07-28 and nothing older.

use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

/// An MCP server over streamable HTTP with one tool, `echo`: it opens session `fake-session` at
/// `initialize` and turns away anything later that does not carry it.
pub async fn handshake(headers: HeaderMap, axum::Json(body): axum::Json<Value>) -> Response {
    let method = body["method"].as_str().unwrap_or_default();
    let session = headers.get("mcp-session-id").and_then(|v| v.to_str().ok());
    if method != "initialize" && session != Some("fake-session") {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Some(id) = body.get("id").cloned() else {
        return StatusCode::ACCEPTED.into_response();
    };
    let result = match method {
        "initialize" => json!({"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}}),
        "tools/list" => json!({"tools": [{"name": "echo", "description": "Says back its text.",
            "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}}]}),
        "tools/call" => {
            let text = &body["params"]["arguments"]["text"];
            json!({"content": [{"type": "text", "text": text}]})
        }
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let message = json!({"jsonrpc": "2.0", "id": id, "result": result});
    let mut response = axum::Json(message).into_response();
    if method == "initialize" {
        let session = header::HeaderValue::from_static("fake-session");
        response.headers_mut().insert("mcp-session-id", session);
    }
    response
}

/// One of MCP 2026-07-28 with one tool, `where`, that wants its `region` as a header too. A
/// request whose headers do not say what its body says is refused, as the specification has it.
pub async fn stateless(headers: HeaderMap, axum::Json(body): axum::Json<Value>) -> Response {
    const VERSION: &str = "2026-07-28";
    let id = body["id"].clone();
    let refused = |status: StatusCode, code: i64, message: &str| {
        let error = json!({"code": code, "message": message});
        let message = json!({"jsonrpc": "2.0", "id": id, "error": error});
        (status, axum::Json(message)).into_response()
    };
    let params = &body["params"];
    let wanted = [
        ("mcp-protocol-version", Some(VERSION)),
        ("mcp-method", body["method"].as_str()),
        ("mcp-name", params["name"].as_str()),
        ("mcp-param-region", params["arguments"]["region"].as_str()),
        ("mcp-session-id", None),
    ];
    for (name, value) in wanted {
        if headers.get(name).and_then(|v| v.to_str().ok()) != value {
            let why = format!("Header mismatch: {name}");
            return refused(StatusCode::BAD_REQUEST, -32020, &why);
        }
    }
    if params["_meta"]["io.modelcontextprotocol/protocolVersion"] != VERSION {
        return refused(StatusCode::BAD_REQUEST, -32020, "Header mismatch: the body");
    }
    let mut result = match body["method"].as_str().unwrap_or_default() {
        "server/discover" => json!({"supportedVersions": [VERSION], "capabilities": {"tools": {}},
            "instructions": "Regions are written in small letters."}),
        "tools/list" => json!({"tools": [{"name": "where", "description": "Looks in a region.",
            "inputSchema": {"type": "object", "properties":
                {"region": {"type": "string", "x-mcp-header": "Region"}}}}]}),
        "tools/call" => {
            let text = format!("looked in {}", params["arguments"]["region"]);
            json!({"content": [{"type": "text", "text": text}]})
        }
        _ => return refused(StatusCode::NOT_FOUND, -32601, "Method not found"),
    };
    result["resultType"] = "complete".into();
    axum::Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
}
