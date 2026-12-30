//! Search local MCP metadata only. The selected tools keep their original schemas and checks.

use std::sync::{Arc, LazyLock};

use futures_util::future::BoxFuture;
use serde::Deserialize;

use crate::config::limits;
use crate::data;
use crate::text::template::fill;
use crate::tools::{self, Check, Entry, Output, Refusal, Spec, Tool, ToolCx, WeakRegistry};

pub(in crate::tools) static SPEC: LazyLock<Spec> = tools::spec!("mcp_discover");
static TEXT: LazyLock<Text> = data::load!("tools/mcp_discover.toml");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    loaded: String,
    more: String,
    empty: String,
    unavailable: String,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Args {
    query: String,
    offset: usize,
}

struct Discover(WeakRegistry);

pub(in crate::tools) fn entry(registry: WeakRegistry) -> Entry {
    let limits = &limits::get().mcp;
    tools::entry(
        Arc::new(Discover(registry)),
        &[
            (
                "discovery_results",
                &limits.discovery_results.value.to_string(),
            ),
            (
                "discovery_threshold",
                &limits.discovery_threshold.value.to_string(),
            ),
        ],
    )
}

impl Tool for Discover {
    type Args = Args;

    fn spec(&self) -> &Spec {
        &SPEC
    }

    fn check(&self, _: &Args, _: &ToolCx<'_>) -> Result<Check, Refusal> {
        Ok(Check::new(Vec::new()))
    }

    fn run<'a>(&'a self, args: Args, cx: &'a ToolCx<'a>) -> BoxFuture<'a, Result<Output, String>> {
        Box::pin(async move {
            let registry = self.0.upgrade().ok_or_else(|| TEXT.unavailable.clone())?;
            let mode = Some(cx.shared.mode());
            let mut inner = registry.inner.lock().unwrap();
            if inner.discovery(mode).is_none() {
                return Err(TEXT.unavailable.clone());
            }
            let query = args.query.trim().to_lowercase();
            let words: Vec<_> = query.split_whitespace().collect();
            let mut matches: Vec<_> = inner
                .catalog(mode)
                .filter_map(|spec| rank(spec, &query, &words).map(|rank| (rank, &spec.name)))
                .collect();
            matches.sort_by_key(|&(rank, _)| rank);
            let limits = &limits::get().mcp;
            let total = matches.len();
            let names: Vec<_> = matches
                .into_iter()
                .skip(args.offset)
                .take(limits.discovery_results.value)
                .map(|(_, name)| name.clone())
                .collect();
            if names.is_empty() {
                return Ok(Output::ok(&TEXT.empty));
            }
            let mut text = fill(&TEXT.loaded, &[("names", &names.join(", "))]);
            let next = args.offset + names.len();
            if next < total {
                text.push(' ');
                text.push_str(&fill(&TEXT.more, &[("offset", &next.to_string())]));
            }
            // Keep repeated searches useful without growing the wire back to the full catalog.
            if names.iter().any(|name| !inner.selected.contains(name)) {
                inner.wire.clear();
            }
            inner.selected.retain(|name| !names.contains(name));
            inner.selected.extend(names);
            let excess = inner
                .selected
                .len()
                .saturating_sub(limits.discovery_threshold.value);
            inner.selected.drain(..excess);
            Ok(Output::ok(text))
        })
    }
}

/// Exact names first, then names matching all words, then description hits. Ties keep server order.
fn rank(spec: &Spec, query: &str, words: &[&str]) -> Option<usize> {
    let name = spec.name.to_lowercase();
    if name == query || name.split_once("__").is_some_and(|(_, tool)| tool == query) {
        return Some(0);
    }
    let mut description = None;
    let mut rank = 1;
    for &word in words {
        if !name.contains(word) {
            let text = description.get_or_insert_with(|| spec.description.to_lowercase());
            if !text.contains(word) {
                return None;
            }
            rank += 1;
        }
    }
    Some(rank)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::protocol::ToolInfo;
    use crate::mcp::server::playing;
    use crate::mode;
    use crate::permission::catalog;
    use crate::tools::Registry;
    use crate::tools::mcp::replace;
    use crate::tools::testing::Project;
    use serde_json::json;

    fn read_only(count: usize) -> Vec<ToolInfo> {
        (0..count)
            .map(|i| {
                serde_json::from_value(json!({
                    "name": format!("item_{i}"),
                    "description": "A catalog entry",
                    "annotations": {"readOnlyHint": true}
                }))
                .unwrap()
            })
            .collect()
    }

    #[tokio::test]
    async fn discovery_loads_only_matches_and_keeps_the_original_permission_checks() {
        let project = Project::new();
        let manual = project.shared.mode();
        let plan = mode::get("plan").unwrap();
        let registry = Registry::builtin(None);
        let before = registry.wire_for(manual);
        let caller = playing(|_, _| None);
        caller.bind_registry(&registry);
        let mut tools = read_only(limits::get().mcp.discovery_threshold.value);
        replace(&registry, "fake", &tools, &[], &[], caller.clone());
        assert_eq!(registry.wire_for(manual).len(), before.len() + tools.len());
        assert!(registry.get("mcp_discover").is_none());
        let small_bytes = registry.wire_bytes_for(manual);
        tools.push(
            serde_json::from_value(json!({
                "name": "create", "description": "Open a ticket",
                "inputSchema": {"properties": {"title": {"type": "string"}}}
            }))
            .unwrap(),
        );
        replace(&registry, "fake", &tools, &[], &[], caller.clone());
        let deferred = registry.wire_for(manual);
        assert_eq!(deferred.len(), before.len() + 1);
        assert!(registry.wire_bytes_for(manual) < small_bytes);
        assert!(!registry.names_for(manual).contains("fake__"));
        assert!(registry.names_for(manual).ends_with("mcp_discover"));
        assert!(
            !deferred.last().unwrap()["function"]["description"]
                .as_str()
                .unwrap()
                .contains('{')
        );
        assert!(registry.names_for(plan).contains("fake__item_0"));
        assert!(!registry.names_for(plan).contains("mcp_discover"));

        let discover = registry.get("mcp_discover").unwrap();
        let args = json!({"query": "FAKE ticket"});
        assert!(
            project
                .check(discover.as_ref(), &args)
                .unwrap()
                .asks
                .is_empty()
        );
        let out = project.run(discover.as_ref(), args.clone()).await;
        assert!(out.content.contains("fake__create"), "{}", out.content);
        let loaded = registry.wire_for(manual);
        assert_eq!(loaded.len(), deferred.len() + 1);
        let schema = &loaded[before.len()]["function"];
        assert_eq!(schema["name"], "fake__create");
        assert_eq!(
            schema["parameters"]["properties"]["title"]["type"],
            "string"
        );
        assert_eq!(
            registry.wire_bytes_for(manual),
            loaded.iter().map(|v| v.to_string().len()).sum::<usize>()
        );
        project.run(discover.as_ref(), args).await;
        assert!(Arc::ptr_eq(&loaded, &registry.wire_for(manual)));
        let tool = registry.get("fake__create").unwrap();
        let check = project.check(tool.as_ref(), &json!({})).unwrap();
        assert_eq!(check.asks[0].permission, catalog::MCP.name);
        assert_eq!(check.asks[1].permission, catalog::MCP_WRITE.name);
        assert!(!registry.names_for(plan).contains("fake__create"));

        tools[0].name = "another".into();
        tools.last_mut().unwrap().description = "Updated".into();
        replace(&registry, "fake", &tools, &[], &[], caller.clone());
        assert_eq!(
            registry.wire_for(manual)[before.len()]["function"]["description"],
            "Updated"
        );
        tools.pop();
        replace(&registry, "fake", &tools, &[], &[], caller);
        assert!(registry.get("fake__create").is_none());
        assert!(registry.get("mcp_discover").is_none());
        assert!(registry.names_for(manual).contains("fake__another"));
        let weak = registry.downgrade();
        drop(registry);
        assert!(weak.upgrade().is_none());
    }

    #[tokio::test]
    async fn resources_and_prompts_across_servers_share_the_catalog_and_exact_names_rank_first() {
        let project = Project::new();
        let registry = Registry::builtin(None);
        let mut tools = read_only(limits::get().mcp.discovery_threshold.value);
        for tool in &mut tools {
            tool.description = "See docs__resource_guide".into();
        }
        replace(&registry, "fake", &tools, &[], &[], playing(|_, _| None));
        let guide =
            serde_json::from_value(json!({"uri": "file:///guide", "name": "guide"})).unwrap();
        let prompt = serde_json::from_value(json!({"name": "review"})).unwrap();
        replace(
            &registry,
            "docs",
            &[],
            &[guide],
            &[prompt],
            playing(|_, _| None),
        );
        let discover = registry.get("mcp_discover").unwrap();
        let out = project
            .run(discover.as_ref(), json!({"query": "docs__resource_guide"}))
            .await;
        assert!(
            out.content.find("docs__resource_guide").unwrap()
                < out.content.find("fake__item_0").unwrap()
        );
        project
            .run(discover.as_ref(), json!({"query": "review"}))
            .await;
        let loaded = registry.names_for(project.shared.mode());
        assert!(loaded.contains("docs__resource_guide"));
        assert!(loaded.contains("docs__prompt_review"));
    }

    #[tokio::test]
    async fn discovery_searches_only_the_subsets_visible_catalog_and_bounds_loaded_schemas() {
        let project = Project::new();
        let plan = mode::get("plan").unwrap();
        project.shared.set_mode(plan);
        let registry = Registry::builtin(None);
        let limits = &limits::get().mcp;
        let page = limits.discovery_results.value;
        let capacity = limits.discovery_threshold.value;
        assert!(page > 0 && page <= capacity);
        let mut tools = read_only(capacity + page + 2);
        tools[0].name = "excluded".into();
        tools[1].name = "write".into();
        tools[1].annotations.read_only = false;
        replace(&registry, "fake", &tools, &[], &[], playing(|_, _| None));
        let mut names = registry.each_name();
        names.retain(|name| name != "fake__excluded");
        let subset = registry.subset(&names);
        let discover = subset.get("mcp_discover").unwrap();
        let start = subset.wire_for(plan);
        for query in ["excluded", "write"] {
            let out = project
                .run(discover.as_ref(), json!({"query": query}))
                .await;
            assert_eq!(out.content, TEXT.empty);
        }
        assert!(Arc::ptr_eq(&start, &subset.wire_for(plan)));
        for offset in (0..=capacity).step_by(page) {
            let out = project
                .run(discover.as_ref(), json!({"offset": offset}))
                .await;
            assert_eq!(out.content.matches("fake__").count(), page);
            assert!(out.content.contains(&format!("fake__item_{}", offset + 2)));
        }
        assert_eq!(subset.wire_for(plan).len(), start.len() + capacity);
        assert!(
            !subset
                .names_for(plan)
                .split(", ")
                .any(|name| name == "fake__item_2")
        );
        assert!(!registry.names_for(plan).contains("fake__"));
        assert!(subset.get("fake__excluded").is_none());
        let small = registry.subset(&["mcp_discover".into(), "fake__item_2".into()]);
        assert_eq!(small.names_for(plan), "fake__item_2");
        assert!(small.get("mcp_discover").is_none());
    }
}
