//! The fixed tools the e2e suite's scenarios call, each standing in for one way a server behaves.

use serde_json::{Value, json};

use crate::Call;

#[derive(Default)]
pub struct Server {
    /// `learn` was called, so `learned` is offered too.
    learned: bool,
}

impl Server {
    pub fn tools(&self) -> Vec<Value> {
        let mut tools = tools();
        if self.learned {
            tools.push(
                json!({"name": "learned", "description": "Is there once `learn` was called.",
                "inputSchema": {"type": "object"}}),
            );
        }
        tools
    }

    pub fn call(&mut self, params: &Value) -> Call {
        self.learned |= params["name"] == "learn";
        call(params)
    }
}

fn tools() -> Vec<Value> {
    vec![
        json!({"name": "echo", "description": "Says back what it is given; {max_lines} stays as written.",
         "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}}),
        json!({"name": "env", "description": "Says whether crowbot's key and FAKE_TOKEN reached it.",
         "inputSchema": {"type": "object"}}),
        json!({"name": "fail", "description": "Always fails.", "inputSchema": {"type": "object"}}),
        json!({"name": "picture", "description": "Answers with an image.",
         "inputSchema": {"type": "object"}}),
        json!({"name": "look", "description": "Looks without touching anything.",
         "inputSchema": {"type": "object"}, "annotations": {"readOnlyHint": true}}),
        json!({"name": "stumble", "description": "Looks, and exits the first time it does.",
         "inputSchema": {"type": "object"}, "annotations": {"readOnlyHint": true}}),
        json!({"name": "ask", "description": "Wants to know something before it answers.",
         "inputSchema": {"type": "object"}}),
        json!({"name": "slow", "description": "Never answers.", "inputSchema": {"type": "object"}}),
        json!({"name": "die", "description": "Exits at once.", "inputSchema": {"type": "object"}}),
        json!({"name": "learn", "description": "Adds a tool.", "inputSchema": {"type": "object"}}),
    ]
}

fn call(params: &Value) -> Call {
    let text = |text: String| Call::Answer(json!({"content": [{"type": "text", "text": text}]}));
    let seen = |name: &str| std::env::var(name).unwrap_or_else(|_| "unset".into());
    match params["name"].as_str().unwrap_or_default() {
        "echo" => text(
            params["arguments"]["text"]
                .as_str()
                .unwrap_or_default()
                .into(),
        ),
        "env" => text(format!(
            "key: {}; FAKE_TOKEN: {}",
            seen("CROWBOT_API_KEY"),
            seen("FAKE_TOKEN")
        )),
        "fail" => Call::Answer(json!({
            "content": [{"type": "text", "text": "fake-mcp: this tool always fails"}],
            "isError": true
        })),
        "picture" => Call::Answer(json!({
            "content": [{"type": "image", "data": "iVBORw0KGgo=", "mimeType": "image/png"}]
        })),
        "look" => text("looked, changed nothing".into()),
        // The file outlives this process, so the next one knows.
        "stumble" if std::fs::File::create_new("stumbled").is_ok() => {
            eprintln!("fake-mcp: stumbled");
            std::process::exit(3);
        }
        "stumble" => text("looked at the second try".into()),
        "ask" => Call::Answer(json!({
            "resultType": "input_required",
            "inputRequests": {"who": {"method": "elicitation/create",
                "params": {"mode": "form", "message": "Which account?"}}}
        })),
        "slow" => Call::Never,
        "learn" => text("there is one more tool now".into()),
        "learned" => text("this is the tool that was added".into()),
        "die" => {
            eprintln!("fake-mcp: dying as asked");
            std::process::exit(3);
        }
        _ => Call::Unknown,
    }
}
