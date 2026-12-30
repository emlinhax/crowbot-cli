//! An MCP server's tools, resources and prompts as crowbot's: tools named `<server>__<tool>`,
//! resources `<server>__resource_<name>`, prompts `<server>__prompt_<name>`. All ask `mcp` by
//! that name (and `mcp_write` for a tool the server does not claim read-only), and answer with
//! the server's reply as text.

pub(super) mod discovery;
mod result;

use std::sync::{Arc, LazyLock};

use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{Check, Output, Refusal, Registry, Spec, Tool, ToolCx};
use crate::config::limits;
use crate::data;
use crate::live::event::AgentEvent;
use crate::mcp::Servers;
use crate::mcp::protocol::{PromptArgument, PromptInfo, ResourceInfo, ToolInfo};
use crate::mcp::server::Caller;
use crate::permission::catalog;
use crate::permission::gate::Ask;
use crate::text::template::fill;

static TEXT: LazyLock<Text> = data::load!("tools/mcp.toml");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    not_object: String,
    failed: String,
    no_output: String,
    media: String,
    resource: String,
    link: String,
    other: String,
    prompt_message: String,
    resource_description: String,
    prompt_description: String,
    left_out: String,
}

#[derive(Clone)]
enum Action {
    Tool { name: String, read_only: bool },
    Resource { uri: String },
    Prompt { name: String },
}

pub struct McpTool {
    spec: Spec,
    server: String,
    action: Action,
    caller: Caller,
}

/// Adds every running server's tools, resources and prompts to `registry` after the others,
/// servers in name order, so each request lists them alike; one whose name another tool has is
/// left out, said at the start.
pub fn join(servers: &mut Servers, registry: &Registry) {
    let mut left_out = Vec::new();
    for server in servers.running() {
        let caller = server.caller();
        caller.bind_registry(registry);
        for note in caller.take_notices() {
            left_out.push((server.name.clone(), note));
        }
        for info in server.tools() {
            add(
                registry,
                &mut left_out,
                &server.name,
                McpTool::new(&server.name, &info, caller.clone()),
                &info.name,
            );
        }
        for info in server.resources() {
            let label = if info.name.is_empty() {
                info.uri.as_str()
            } else {
                info.name.as_str()
            };
            add(
                registry,
                &mut left_out,
                &server.name,
                McpTool::resource(&server.name, &info, caller.clone()),
                label,
            );
        }
        for info in server.prompts() {
            add(
                registry,
                &mut left_out,
                &server.name,
                McpTool::prompt(&server.name, &info, caller.clone()),
                &info.name,
            );
        }
    }
    for (server, note) in left_out {
        servers.note(&server, note);
    }
}

fn add(
    registry: &Registry,
    left_out: &mut Vec<(String, String)>,
    server: &str,
    tool: McpTool,
    label: &str,
) {
    let name = tool.spec.name.clone();
    if registry.add(Arc::new(tool), &[]).is_err() {
        let vars = [("server", server), ("tool", label), ("name", &name)];
        left_out.push((server.to_owned(), fill(&TEXT.left_out, &vars)));
    }
}

/// Replaces one server's tools, resources and prompts in `registry` after it re-listed or
/// restarted: the next run's request lists the new set.
pub(crate) fn replace(
    registry: &Registry,
    server: &str,
    tools: &[ToolInfo],
    resources: &[ResourceInfo],
    prompts: &[PromptInfo],
    caller: Caller,
) {
    let fresh: Vec<Arc<dyn crate::tools::AnyTool>> = tools
        .iter()
        .map(|info| {
            Arc::new(McpTool::new(server, info, caller.clone())) as Arc<dyn crate::tools::AnyTool>
        })
        .chain(resources.iter().map(|info| {
            Arc::new(McpTool::resource(server, info, caller.clone()))
                as Arc<dyn crate::tools::AnyTool>
        }))
        .chain(prompts.iter().map(|info| {
            Arc::new(McpTool::prompt(server, info, caller.clone()))
                as Arc<dyn crate::tools::AnyTool>
        }))
        .collect();
    registry.replace_prefix(&format!("{server}__"), fresh);
}

impl McpTool {
    fn new(server: &str, info: &ToolInfo, caller: Caller) -> Self {
        Self {
            spec: Spec {
                name: name(server, &info.name),
                description: info.description.clone(),
                parameters: info.input_schema.clone(),
            },
            server: server.to_owned(),
            action: Action::Tool {
                name: info.name.clone(),
                // CEILING: that is the server's own claim, which PLAN and /undo take on trust.
                // Upgrade: a per-server setting that says whose hints to believe.
                read_only: info.annotations.read_only,
            },
            caller,
        }
    }

    fn resource(server: &str, info: &ResourceInfo, caller: Caller) -> Self {
        let label = if info.name.trim().is_empty() {
            info.uri.as_str()
        } else {
            info.name.as_str()
        };
        let description = fill(
            &TEXT.resource_description,
            &[
                ("name", label),
                ("uri", &info.uri),
                ("description", &info.description),
            ],
        );
        Self {
            spec: Spec {
                name: name(server, &format!("resource_{label}")),
                description: description.trim().to_owned(),
                parameters: arguments_schema(&[]),
            },
            server: server.to_owned(),
            action: Action::Resource {
                uri: info.uri.clone(),
            },
            caller,
        }
    }

    fn prompt(server: &str, info: &PromptInfo, caller: Caller) -> Self {
        let description = fill(
            &TEXT.prompt_description,
            &[("name", &info.name), ("description", &info.description)],
        );
        Self {
            spec: Spec {
                name: name(server, &format!("prompt_{}", info.name)),
                description: description.trim().to_owned(),
                parameters: arguments_schema(&info.arguments),
            },
            server: server.to_owned(),
            action: Action::Prompt {
                name: info.name.clone(),
            },
            caller,
        }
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

/// Prompt arguments (and resources, with none) as a flat string-object schema.
fn arguments_schema(arguments: &[PromptArgument]) -> Value {
    let mut properties = Map::new();
    let mut required = Vec::new();
    for arg in arguments {
        properties.insert(
            arg.name.clone(),
            json!({"type": "string", "description": arg.description}),
        );
        if arg.required {
            required.push(arg.name.clone());
        }
    }
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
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
        if matches!(
            &self.action,
            Action::Tool {
                read_only: false,
                ..
            }
        ) {
            asks.push(Ask::new(catalog::MCP_WRITE.name, name.clone()));
        }
        let preview = serde_json::to_string_pretty(args).unwrap_or_default();
        Ok(Check::new(asks).with_preview(preview))
    }

    fn hidden_in(&self, mode: &crate::mode::Mode) -> bool {
        matches!(
            &self.action,
            Action::Tool {
                read_only: false,
                ..
            }
        ) && mode.lock_denies(catalog::MCP_WRITE.name, &self.spec.name)
    }

    fn run<'a>(&'a self, args: Value, cx: &'a ToolCx<'a>) -> BoxFuture<'a, Result<Output, String>> {
        Box::pin(async move {
            let action = self.action.clone();
            let answer = match action {
                Action::Tool { name, read_only } => self
                    .caller
                    .call_checked(&name, args, read_only)
                    .await
                    .map(result::output),
                Action::Resource { uri } => {
                    self.caller.read_resource(&uri).await.map(result::resource)
                }
                Action::Prompt { name } => self
                    .caller
                    .get_prompt(&name, args)
                    .await
                    .map(result::prompt),
            };
            for note in self.caller.take_notices() {
                (cx.emit)(AgentEvent::Mcp {
                    server: self.server.clone(),
                    note,
                });
            }
            answer.map_err(|failed| {
                if let Some(note) = failed.stopped {
                    (cx.emit)(AgentEvent::Mcp {
                        server: self.server.clone(),
                        note,
                    });
                }
                fill(
                    &TEXT.failed,
                    &[("server", &self.server), ("why", &failed.why)],
                )
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::settings::default_rules;
    use crate::mcp::server::playing;
    use crate::mode;
    use crate::permission::gate::Decision;
    use crate::permission::rule::{Action, Rule};
    use crate::tools::testing::Project;

    fn info(name: &str, schema: Value) -> ToolInfo {
        serde_json::from_value(json!({"name": name, "description": "d", "inputSchema": schema}))
            .unwrap()
    }

    fn echo() -> McpTool {
        let caller = playing(|method, params| {
            (method == "tools/call").then(|| {
                let said = params["arguments"]["text"].as_str().unwrap_or_default();
                json!({"content": [{"type": "text", "text": format!("{}: {said}", params["name"])}]})
            })
        });
        McpTool::new("fake", &info("echo", json!({"type": "object"})), caller)
    }

    #[tokio::test]
    async fn plan_hides_mutating_mcp_tools_and_keeps_read_only_ones() {
        let plan = mode::get("plan").unwrap();
        let manual = mode::get("manual").unwrap();
        let writing = echo();
        assert!(Tool::hidden_in(&writing, plan));
        assert!(!Tool::hidden_in(&writing, manual));
        let mut read = info("look", json!({"type": "object"}));
        read.annotations.read_only = true;
        let reading = McpTool::new("fake", &read, playing(|_, _| None));
        assert!(!Tool::hidden_in(&reading, plan));
    }

    #[tokio::test]
    async fn resources_and_prompts_become_read_only_tools() {
        let caller = playing(|method, params| match method {
            "resources/read" => Some(json!({
                "contents": [{"uri": params["uri"], "text": "resource body"}]
            })),
            "prompts/get" => Some(json!({
                "messages": [{"role": "user", "content": {"type": "text", "text": "prompt body"}}]
            })),
            _ => None,
        });
        let resource: ResourceInfo = serde_json::from_value(json!({
            "uri": "file:///docs/guide.md",
            "name": "guide",
            "description": "The guide"
        }))
        .unwrap();
        let tool = McpTool::resource("fake", &resource, caller.clone());
        assert_eq!(tool.spec.name, "fake__resource_guide");
        assert_eq!(tool.spec.parameters["additionalProperties"], false);
        let check = Project::new().check(&tool, &json!({})).unwrap();
        assert_eq!(check.asks.len(), 1);
        assert_eq!(check.asks[0].permission, catalog::MCP.name);
        let out = Project::new().run(&tool, json!({})).await;
        assert_eq!(out.content, "resource body");

        let prompt: PromptInfo = serde_json::from_value(json!({
            "name": "review",
            "description": "Review a change",
            "arguments": [{"name": "diff", "description": "The diff", "required": true}]
        }))
        .unwrap();
        let tool = McpTool::prompt("fake", &prompt, caller);
        assert_eq!(tool.spec.name, "fake__prompt_review");
        assert_eq!(tool.spec.parameters["required"], json!(["diff"]));
        assert_eq!(tool.spec.parameters["properties"]["diff"]["type"], "string");
        let out = Project::new().run(&tool, json!({"diff": "x"})).await;
        assert_eq!(out.content, "user: prompt body");
    }

    #[test]
    fn names_join_server_and_tool_in_the_characters_a_name_may_hold_cut_to_fit() {
        assert_eq!(name("github", "get_issue"), "github__get_issue");
        assert_eq!(name("fs", "read.file v2"), "fs__read_file_v2");
        let long = name("server", &"x".repeat(100));
        assert_eq!(long.len(), limits::get().mcp.name_chars.value);
        assert!(long.starts_with("server__xxx"), "{long}");
    }

    #[test]
    fn a_schema_goes_out_as_written_with_what_an_object_schema_needs() {
        let full =
            json!({"type": "object", "properties": {"a": {"type": "string"}}, "required": ["a"]});
        let parameters = |schema: Value| {
            ToolInfo::listed(json!({"name": "test", "inputSchema": schema}))
                .unwrap()
                .input_schema
        };
        assert_eq!(parameters(full.clone()), full);
        assert_eq!(
            parameters(json!({})),
            json!({"type": "object", "properties": {}})
        );
        let bare = parameters(json!({"additionalProperties": false}));
        assert_eq!(bare["type"], "object");
        assert_eq!(bare["additionalProperties"], false);
    }

    #[tokio::test]
    async fn a_call_reaches_the_server_by_its_own_name_and_its_text_comes_back() {
        let tool = echo();
        assert_eq!(tool.spec.name, "fake__echo");
        assert_eq!(tool.spec.description, "d");
        let out = Project::new().run(&tool, json!({"text": "hi"})).await;
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(out.content, "\"echo\": hi");
    }

    #[tokio::test]
    async fn a_server_that_does_not_answer_fails_the_call_naming_it() {
        let caller = playing(|_, _| None);
        let tool = McpTool::new("slow", &info("wait", Value::Null), caller);
        let out = Project::new().run(&tool, json!({})).await;
        assert!(out.is_error);
        assert!(out.content.contains("Check the server's state"));
        assert!(
            out.content.starts_with("MCP server slow: "),
            "{}",
            out.content
        );
    }

    #[tokio::test]
    async fn manual_asks_auto_runs_plan_refuses_and_a_rule_can_allow_a_server() {
        let project = Project::new();
        let check = project.check(&echo(), &json!({"text": "hi"})).unwrap();
        assert!(project.check(&echo(), &json!("hi")).is_err());
        let decide = |mode: &str, rules: &[Rule]| decide(mode, rules, &check.asks);
        let mut rules = default_rules();
        assert_eq!(decide("manual", &rules), Decision::Ask);
        assert_eq!(decide("auto", &rules), Decision::Allow);
        assert!(matches!(decide("plan", &rules), Decision::Deny(_)));
        rules.push(allowing_fake());
        assert_eq!(decide("manual", &rules), Decision::Allow);
        assert!(matches!(decide("plan", &rules), Decision::Deny(_)));
    }

    #[tokio::test]
    async fn a_read_only_tool_changes_nothing_so_plan_decides_it_by_the_rules() {
        let look: ToolInfo =
            serde_json::from_value(json!({"name": "look", "annotations": {"readOnlyHint": true}}))
                .unwrap();
        let tool = McpTool::new("fake", &look, playing(|_, _| None));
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
