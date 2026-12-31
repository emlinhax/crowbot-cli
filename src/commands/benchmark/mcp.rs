//! Refresh a synthetic server's catalog without ever starting a transport or running a tool.

use std::sync::Arc;

use anyhow::{Result, ensure};
use futures_util::future::BoxFuture;
use serde_json::{Value, json};

use super::{WORK, invalid, measure, registry};
use crate::tools::{AnyTool, Check, Output, Refusal, Spec, Tool, ToolCx};

struct Schema(Spec);

impl Tool for Schema {
    type Args = Value;

    fn spec(&self) -> &Spec {
        &self.0
    }

    fn check(&self, _: &Value, _: &ToolCx<'_>) -> Result<Check, Refusal> {
        Err(Refusal::Refused(invalid("mcp")))
    }

    fn run<'a>(&'a self, _: Value, _: &'a ToolCx<'a>) -> BoxFuture<'a, Result<Output, String>> {
        Box::pin(async { Err(invalid("mcp")) })
    }
}

pub(super) async fn run() -> Result<Value> {
    let tools = registry().subset(&["mcp_discover".into()]);
    let schemas: Vec<Arc<dyn AnyTool>> = (0..WORK.schemas).map(|i| {
        Arc::new(Schema(Spec {
            name: format!("fake__lookup_{i}"),
            description: format!("Look up an item in collection {i}."),
            parameters: json!({"type":"object", "properties":{"id":{"type":"string"}}, "required":["id"]}),
        })) as Arc<dyn AnyTool>
    }).collect();
    let names: Vec<_> = schemas.iter().map(|t| t.spec().name.clone()).collect();
    measure(
        "mcp",
        || async {
            tools.replace_prefix("fake__", schemas.clone());
            Ok(tools.wire())
        },
        |wire| {
            // Without the discovery helper the same registry offers every schema eagerly.
            let full = tools.subset(&names).wire();
            let full_bytes = serde_json::to_vec(full.as_ref())?.len();
            let wire_bytes = serde_json::to_vec(wire.as_ref())?.len();
            ensure!(
                full.len() == WORK.schemas
                    && wire.len() == 1
                    && wire[0]["function"]["name"] == "mcp_discover"
                    && wire_bytes < full_bytes
                    && Arc::ptr_eq(wire, &tools.wire()),
                "{}",
                invalid("mcp")
            );
            Ok(json!({
                "schemas": full.len(), "full_tools_bytes": full_bytes,
                "wire_tools": wire.len(), "wire_tools_bytes": wire_bytes,
            }))
        },
    )
    .await
}
