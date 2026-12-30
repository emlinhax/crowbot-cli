//! From a prepared turn to the JSON request body, without opening a connection.

use anyhow::{Result, ensure};
use serde_json::{Value, json};

use super::{invalid, measure, registry, transcript};
use crate::agent::context;
use crate::api::{chat::Turn, wire::Request};
use crate::models;

pub(super) async fn run() -> Result<Value> {
    let models = models::snapshot();
    let tools = registry().wire();
    let messages = context::build(None, &transcript());
    let turn = Turn {
        model: models
            .first()
            .ok_or_else(|| anyhow::anyhow!("{}", invalid("serialize")))?,
        effort: None,
        system: "Review the changes.",
        messages: &messages,
        tools: &tools,
        tool_choice: None,
    };
    measure(
        "serialize",
        || async {
            let body = serde_json::to_value(Request::from(&turn))?;
            Ok(serde_json::to_vec(&body)?)
        },
        |bytes| {
            let body: Value = serde_json::from_slice(bytes)?;
            ensure!(
                body["messages"][0]["role"] == "system"
                    && body["messages"]
                        .as_array()
                        .is_some_and(|m| m.len() == messages.len() + 1)
                    && body["tools"].as_array() == Some(tools.as_ref())
                    && !tools.is_empty(),
                "{}",
                invalid("serialize")
            );
            Ok(json!({
                "messages": messages.len() + 1, "tools": tools.len(), "request_bytes": bytes.len(),
            }))
        },
    )
    .await
}
