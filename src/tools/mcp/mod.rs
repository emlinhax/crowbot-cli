//! An MCP server's tools as crowbot's: named `<server>__<tool>`, described as the server words
//! them, asking `mcp` by that name (and `mcp_write` unless read-only), and answered with the
//! server's reply as text.

mod result;

use std::sync::{Arc, LazyLock};

use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde_json::Value;

use super::{Check, Output, Refusal, Registry, Spec, Tool, ToolCx};
use crate::config::limits;
use crate::data;
use crate::live::event::AgentEvent;
use crate::mcp::Servers;
use crate::mcp::protocol::ToolInfo;
use crate::mcp::schema;
use crate::mcp::server::Server;
use crate::permission::catalog;
use crate::permission::gate::Ask;
use crate::text::template::fill;

static TEXT: LazyLock<Text> = data::load!("tools/mcp.toml");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    not_object: String,
    failed: String,
    again: String,
    no_output: String,
    media: String,
    resource: String,
    link: String,
    other: String,
    left_out: String,
    taken: String,
}

pub struct McpTool {
    spec: Spec,
    server: Arc<Server>,
    /// The name its server knows it by.
    tool: String,
    /// Its server says it changes nothing.
    // CEILING: that is the server's own claim, which PLAN and /undo take on trust. Upgrade: a
    // per-server setting that says whose hints to believe.
    read_only: bool,
}

/// Adds every running server's tools to `registry` after the others, servers in name order, so
/// each request lists them alike; one the model cannot be offered is left out, said at the start.
pub fn join(servers: &mut Servers, registry: &mut Registry) {
    let mut left_out = Vec::new();
    for server in servers.enabled() {
        for info in &server.tools() {
            let added = McpTool::new(server, info).and_then(|tool| {
                let taken = fill(&TEXT.taken, &[("name", &tool.spec.name)]);
                registry.add(Arc::new(tool), &[]).map_err(|_| taken)
            });
            if let Err(why) = added {
                let vars = [
                    ("server", server.name.as_str()),
                    ("tool", &info.name),
                    ("why", &why),
                ];
                left_out.push((server.name.clone(), fill(&TEXT.left_out, &vars)));
            }
        }
    }
    for (server, note) in left_out {
        servers.note(&server, note);
    }
}

impl McpTool {
    /// `Err` says why the model cannot be offered it.
    fn new(server: &Arc<Server>, info: &ToolInfo) -> Result<Self, String> {
        Ok(Self {
            spec: Spec {
                name: name(&server.name, &info.name),
                description: info.description.clone(),
                parameters: schema::parameters(&info.input_schema)?,
            },
            server: Arc::clone(server),
            tool: info.name.clone(),
            read_only: info.annotations.read_only,
        })
    }
}

/// `<server>__<tool>` in the characters a tool's name may hold, the tool's part cut so the whole
/// fits `mcp.name_chars`; the server's name is checked to fit already.
fn name(server: &str, tool: &str) -> String {
    let room = limits::get()
        .mcp
        .name_chars
        .value
        .saturating_sub(server.len() + 2);
    let tool: String = tool
        .chars()
        .map(
            |c| match c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                true => c,
                false => '_',
            },
        )
        .take(room)
        .collect();
    format!("{server}__{tool}")
}

impl Tool for McpTool {
    type Args = Value;

    fn spec(&self) -> &Spec {
        &self.spec
    }

    fn check(&self, args: &Value, _cx: &ToolCx<'_>) -> Result<Check, Refusal> {
        if !args.is_object() {
            return Err(Refusal::InvalidArgs(TEXT.not_object.clone()));
        }
        let name = &self.spec.name;
        let mut asks = vec![Ask::new(catalog::MCP.name, name.clone())];
        // Without `mcp_write`, PLAN decides it by the rules and /undo takes no snapshot first.
        if !self.read_only {
            asks.push(Ask::new(catalog::MCP_WRITE.name, name.clone()));
        }
        let preview = serde_json::to_string_pretty(args).unwrap_or_default();
        Ok(Check::new(asks).with_preview(preview))
    }

    fn run<'a>(&'a self, args: Value, cx: &'a ToolCx<'a>) -> BoxFuture<'a, Result<Output, String>> {
        Box::pin(async move {
            let called = self.server.call(&self.tool, self.read_only, args).await;
            let server = &self.server.name;
            if let Some(note) = called.note {
                (cx.emit)(AgentEvent::Mcp {
                    server: server.clone(),
                    note,
                });
            }
            let mut output = match called.answer {
                Ok(answer) => result::output(answer),
                Err(why) => {
                    let vars = [("server", server.as_str()), ("why", &why)];
                    Output::error(fill(&TEXT.failed, &vars))
                }
            };
            if called.again {
                let again = fill(&TEXT.again, &[("server", server)]);
                output.content.push_str(&format!("\n\n{again}"));
            }
            Ok(output)
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::config::settings::default_rules;
    use crate::mcp::server::testing::{Played, playing, said};
    use crate::mode;
    use crate::permission::gate::Decision;
    use crate::permission::rule::{Action, Rule};
    use crate::tools::testing::Project;

    fn info(name: &str, schema: Value) -> ToolInfo {
        serde_json::from_value(json!({"name": name, "description": "d", "inputSchema": schema}))
            .unwrap()
    }

    async fn echo() -> McpTool {
        let info = info("echo", json!({"type": "object"}));
        let server = playing("fake", vec![info.clone()], |_, params| {
            let text = params["arguments"]["text"].as_str().unwrap_or_default();
            Played::Answer(said(&format!("{}: {text}", params["name"])))
        });
        McpTool::new(&Arc::new(server.await), &info).unwrap()
    }

    #[test]
    fn names_join_server_and_tool_in_the_characters_a_name_may_hold_cut_to_fit() {
        assert_eq!(name("github", "get_issue"), "github__get_issue");
        assert_eq!(name("fs", "read.file v2"), "fs__read_file_v2");
        let long = name("server", &"x".repeat(100));
        assert_eq!(long.len(), limits::get().mcp.name_chars.value);
        assert!(long.starts_with("server__xxx"), "{long}");
    }

    #[tokio::test]
    async fn a_call_reaches_the_server_by_its_own_name_and_its_text_comes_back() {
        let tool = echo().await;
        assert_eq!(tool.spec.name, "fake__echo");
        assert_eq!(tool.spec.description, "d");
        let out = Project::new().run(&tool, json!({"text": "hi"})).await;
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(out.content, "\"echo\": hi");
    }

    #[tokio::test]
    async fn a_server_that_does_not_answer_fails_the_call_naming_it() {
        let info = info("wait", Value::Null);
        let server = playing("slow", vec![info.clone()], |_, _| Played::Silent).await;
        let tool = McpTool::new(&Arc::new(server), &info).unwrap();
        let out = Project::new().run(&tool, json!({})).await;
        assert!(out.is_error);
        assert!(
            out.content.starts_with("MCP server slow: "),
            "{}",
            out.content
        );
    }

    #[tokio::test]
    async fn manual_asks_auto_runs_plan_refuses_and_a_rule_can_allow_a_server() {
        let project = Project::new();
        let echo = echo().await;
        let check = project.check(&echo, &json!({"text": "hi"})).unwrap();
        assert!(project.check(&echo, &json!("hi")).is_err());
        let decide = |mode: &str, rules: &[Rule]| decide(mode, rules, &check.asks);
        let mut rules = default_rules();
        assert_eq!(decide("manual", &rules), Decision::Ask);
        assert_eq!(decide("auto", &rules), Decision::Allow);
        assert!(matches!(decide("plan", &rules), Decision::Deny { .. }));
        rules.push(allowing_fake());
        assert_eq!(decide("manual", &rules), Decision::Allow);
        assert!(matches!(decide("plan", &rules), Decision::Deny { .. }));
    }

    #[tokio::test]
    async fn a_read_only_tool_changes_nothing_so_plan_decides_it_by_the_rules() {
        let look: ToolInfo =
            serde_json::from_value(json!({"name": "look", "annotations": {"readOnlyHint": true}}))
                .unwrap();
        let server = playing("fake", vec![look.clone()], |_, _| Played::Silent).await;
        let tool = McpTool::new(&Arc::new(server), &look).unwrap();
        let check = Project::new().check(&tool, &json!({})).unwrap();
        assert!(
            check
                .asks
                .iter()
                .all(|a| !catalog::changes_things(&a.permission)),
            "{:?}",
            check.asks
        );
        let mut rules = default_rules();
        assert_eq!(decide("plan", &rules, &check.asks), Decision::Ask);
        rules.push(allowing_fake());
        assert_eq!(decide("plan", &rules, &check.asks), Decision::Allow);
    }

    fn decide(mode: &str, rules: &[Rule], asks: &[Ask]) -> Decision {
        let mode = mode::get(mode).unwrap();
        let locks = mode.locks("/home/u/.crowbot/plans/s1.md");
        mode.policy(rules, &locks).decide(asks)
    }

    fn allowing_fake() -> Rule {
        Rule {
            permission: "mcp".into(),
            pattern: "fake__*".into(),
            action: Action::Allow,
        }
    }
}
