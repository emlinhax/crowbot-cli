//! A scripted chat reply as crowbot streams it, for every fake that plays the model.

use serde_json::json;

/// The whole SSE body: what the model says, its calls as (id, tool, arguments as it wrote them),
/// why it stopped, and the tokens in and out.
pub fn stream(
    text: &str,
    calls: impl IntoIterator<Item = (String, String, String)>,
    finish: &str,
    (input, output): (u64, u64),
) -> String {
    let mut frames = Vec::new();
    if !text.is_empty() {
        frames.push(json!({"choices": [{"index": 0, "delta": {"content": text}}]}));
    }
    for (i, (id, name, arguments)) in calls.into_iter().enumerate() {
        let call = json!({"index": i, "id": id, "type": "function",
            "function": {"name": name, "arguments": arguments}});
        frames.push(json!({"choices": [{"index": 0, "delta": {"tool_calls": [call]}}]}));
    }
    frames.push(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": finish}]}));
    let usage = json!({"prompt_tokens": input, "completion_tokens": output});
    frames.push(json!({"choices": [], "usage": usage}));
    let mut body: String = frames.iter().map(|f| format!("data: {f}\n\n")).collect();
    body.push_str("data: [DONE]\n\n");
    body
}
