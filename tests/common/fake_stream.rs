//! SSE frames for a scripted chat reply, shared by the run loop's unit-test fake
//! (src/agent/testing.rs) and the e2e fake crowbot (tests/e2e/fake_crowbot.rs), so both speak the
//! same wire shape and a frame change lands in one place.

use serde_json::json;

/// One streamed reply's SSE body: optional text, calls as (id, tool name, arguments JSON text),
/// finish reason, and usage tokens.
pub fn stream(
    text: Option<&str>,
    calls: &[(String, String, String)],
    finish: &str,
    input: u64,
    completion: u64,
) -> String {
    let mut frames = Vec::new();
    if let Some(text) = text.filter(|t| !t.is_empty()) {
        frames.push(json!({"choices": [{"index": 0, "delta": {"content": text}}]}));
    }
    for (i, (id, name, arguments)) in calls.iter().enumerate() {
        frames.push(json!({"choices": [{"index": 0, "delta": {"tool_calls": [
            {"index": i, "id": id, "type": "function",
             "function": {"name": name, "arguments": arguments}}]}}]}));
    }
    frames.push(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": finish}]}));
    frames.push(
        json!({"choices": [], "usage": {"prompt_tokens": input, "completion_tokens": completion}}),
    );
    let mut body: String = frames.iter().map(|f| format!("data: {f}\n\n")).collect();
    body.push_str("data: [DONE]\n\n");
    body
}
