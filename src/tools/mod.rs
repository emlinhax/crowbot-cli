//! Tools the model can call. Each is one file implementing `Tool`, registered once below.

mod ast_grep;
mod bash;
mod decompile;
mod edit;
mod finish;
pub mod forum;
mod fs;
mod github_search;
mod glob;
mod grep;
mod lsp;
mod many;
pub mod mcp;
mod obscura;
mod plan_exit;
mod question;
mod read;
mod symbols;
mod target;
mod task;
#[cfg(test)]
pub mod testing;
mod todowrite;
mod write;
mod zword;

pub(crate) use bash::job as shell_job;
pub use bash::shell;
pub use finish::NAME as FINISH;
pub use plan_exit::NAME as PLAN_EXIT;
pub use target::plan_file;
pub use task::NAME as TASK;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, Weak};

use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::app::App;
use crate::config::limits;
use crate::conversation::message::Usage;
use crate::data;
use crate::live::event::AgentEvent;
use crate::live::files::Files;
use crate::live::prompt::{self, Prompt, Reply};
use crate::live::state::Shared;
use crate::permission::gate::Ask;
use crate::text::template;
use crate::text::truncate::{self, Keep};

/// A `LazyLock` of tool `name`'s spec: data/tools/<name>.md and <name>.schema.json.
macro_rules! spec {
    ($name:literal) => {
        std::sync::LazyLock::new(|| {
            $crate::tools::Spec::load(
                $name,
                $crate::data::raw!("tools/", $name, ".md"),
                $crate::data::raw!("tools/", $name, ".schema.json"),
            )
        })
    };
}
pub(crate) use spec;

/// A tool's name, description and argument schema: a built-in's from data/tools/<name>.md and
/// <name>.schema.json, or what another source (an MCP server) says of its own.
pub struct Spec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

impl Spec {
    pub fn load(name: &str, description: &str, schema: &str) -> Self {
        Self {
            name: name.to_owned(),
            description: description.to_owned(),
            parameters: serde_json::from_str(schema).expect("tool schemas are checked by tests"),
        }
    }
}

static TEXT: LazyLock<Text> = data::load!("tools/output.toml");

/// What any tool says about its own output.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Text {
    pub cut: String,
    pub item_failed: String,
    pub cancelled: String,
}

pub fn text() -> &'static Text {
    &TEXT
}

/// What a call needs before it may run, and what it would do, for the permission prompt.
pub struct Check {
    pub asks: Vec<Ask>,
    pub preview: Option<String>,
    /// The user confirms this call every time, even where rules and mode allow it; a deny still
    /// wins.
    pub confirm: bool,
}

impl Check {
    pub fn new(asks: Vec<Ask>) -> Self {
        Self {
            asks,
            preview: None,
            confirm: false,
        }
    }

    pub fn with_preview(mut self, preview: impl Into<String>) -> Self {
        self.preview = Some(preview.into());
        self
    }

    pub fn confirmed(mut self) -> Self {
        self.confirm = true;
        self
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Refusal {
    /// The arguments do not fit the schema; the model is told so once, in batch.
    #[error("{0}")]
    InvalidArgs(String),
    /// Well-formed, but cannot be done (e.g. a missing file).
    #[error("{0}")]
    Refused(String),
}

impl From<String> for Refusal {
    fn from(why: String) -> Self {
        Self::Refused(why)
    }
}

pub struct Output {
    pub content: String,
    pub is_error: bool,
    pub details: Option<Value>,
    /// What the call's own requests cost (a subagent's), recorded with its result.
    pub usage: Option<Usage>,
    /// The user declined something inside the call without a word, as at a prompt of the run's
    /// own: the run stops after this batch.
    pub stop: bool,
}

impl Output {
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
            details: None,
            usage: None,
            stop: false,
        }
    }

    pub fn error(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
            details: None,
            usage: None,
            stop: false,
        }
    }

    /// `text` from its head, cut to the tool limits, with a note saying so when it was.
    pub fn head(text: &str) -> Self {
        let limits = &limits::get().tools;
        let cut = truncate::cut(
            text,
            Keep::Head,
            limits.max_lines.value,
            limits.max_bytes.value,
        );
        let mut content = cut.text.clone();
        if cut.truncated() {
            content.push_str("\n\n");
            content.push_str(&template::fill(
                &TEXT.cut,
                &[
                    ("kept", &cut.kept_lines.to_string()),
                    ("total", &cut.total_lines.to_string()),
                ],
            ));
        }
        Self::ok(content)
    }

    /// The call was interrupted before it finished.
    pub fn cancelled() -> Self {
        Self::error(TEXT.cancelled.clone())
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    pub fn with_usage(mut self, usage: Usage) -> Self {
        self.usage = Some(usage);
        self
    }

    /// Stops the run after this batch, as a plain No at its own prompt does.
    pub fn stopping(mut self) -> Self {
        self.stop = true;
        self
    }
}

pub struct ToolCx<'a> {
    pub app: &'a App,
    /// The session: what the model has read, the mode, and the way to ask the user.
    pub shared: &'a Shared,
    pub emit: &'a (dyn Fn(AgentEvent) + Send + Sync),
    pub call_id: &'a str,
    /// The only file PLAN mode may write.
    pub plan_file: &'a str,
    /// Fires when the user interrupts; long-running tools stop on it.
    pub cancel: tokio_util::sync::CancellationToken,
    /// The run making the call, for a tool that starts a run under it (`task`); `None` only where
    /// a test calls a tool on its own.
    pub run: Option<&'a crate::agent::Run<'a>>,
}

impl ToolCx<'_> {
    pub fn files(&self) -> &Files {
        &self.shared.files
    }

    /// Puts a question to the user and waits; `None` when the run was interrupted.
    pub async fn ask(&self, prompt: Prompt) -> Option<Reply> {
        prompt::ask(
            &self.shared.prompts,
            self.emit,
            self.call_id,
            prompt,
            &self.cancel,
        )
        .await
    }
}

pub trait Tool: Send + Sync {
    /// The call's arguments, parsed from the model's JSON before `check` and `run` see them.
    type Args: DeserializeOwned + Send;
    fn spec(&self) -> &Spec;
    /// Validates the call and says what it needs permission for; runs before any prompt.
    fn check(&self, args: &Self::Args, cx: &ToolCx<'_>) -> Result<Check, Refusal>;
    /// An `Err` reaches the model as an error output.
    fn run<'a>(
        &'a self,
        args: Self::Args,
        cx: &'a ToolCx<'a>,
    ) -> BoxFuture<'a, Result<Output, String>>;
    /// Whether the tool ends on an interrupt by itself, so the run waits for it rather than
    /// dropping it: a subagent records its last turn and what it spent.
    fn stops_on_cancel(&self) -> bool {
        false
    }

    /// Whether this tool is left out of `mode`'s tool list (always refused there).
    fn hidden_in(&self, _mode: &crate::mode::Mode) -> bool {
        false
    }
}

/// A `Tool` that takes the model's JSON, so tools with different arguments share one registry.
pub trait AnyTool: Send + Sync {
    fn spec(&self) -> &Spec;
    fn check(&self, args: &Value, cx: &ToolCx<'_>) -> Result<Check, Refusal>;
    fn run<'a>(&'a self, args: Value, cx: &'a ToolCx<'a>) -> BoxFuture<'a, Output>;
    fn stops_on_cancel(&self) -> bool;
    fn hidden_in(&self, mode: &crate::mode::Mode) -> bool;
}

impl<T: Tool> AnyTool for T {
    fn spec(&self) -> &Spec {
        Tool::spec(self)
    }

    fn check(&self, args: &Value, cx: &ToolCx<'_>) -> Result<Check, Refusal> {
        let args = T::Args::deserialize(args).map_err(|e| Refusal::InvalidArgs(e.to_string()))?;
        Tool::check(self, &args, cx)
    }

    fn run<'a>(&'a self, args: Value, cx: &'a ToolCx<'a>) -> BoxFuture<'a, Output> {
        Box::pin(async move {
            // `check` has vetted the arguments, so this only fails when a caller skipped it.
            let done = match serde_json::from_value(args) {
                Ok(args) => Tool::run(self, args, cx).await,
                Err(e) => Err(e.to_string()),
            };
            done.unwrap_or_else(Output::error)
        })
    }

    fn stops_on_cancel(&self) -> bool {
        Tool::stops_on_cancel(self)
    }

    fn hidden_in(&self, mode: &crate::mode::Mode) -> bool {
        Tool::hidden_in(self, mode)
    }
}

/// The tools a run offers, in the order the model is shown them. Shared, so a server's tools
/// that change mid-session (`notifications/tools/list_changed`) replace their entries in place
/// for the next run.
#[derive(Clone)]
pub struct Registry {
    inner: Arc<Mutex<RegistryInner>>,
}

/// A server may update its registry, but must not keep it (and itself) alive.
#[derive(Default)]
pub(crate) struct WeakRegistry(Weak<Mutex<RegistryInner>>);

impl WeakRegistry {
    pub(crate) fn upgrade(&self) -> Option<Registry> {
        self.0.upgrade().map(|inner| Registry { inner })
    }
}

#[derive(Default)]
struct RegistryInner {
    entries: Vec<Arc<Entry>>,
    discovery: Option<Entry>,
    /// Most recently discovered names, oldest first. The wire keeps registry order.
    selected: Vec<String>,
    /// The wire array and its serialized size by mode (`""` unfiltered), built once per
    /// tool-list version and mode.
    wire: HashMap<String, WireCache>,
}

#[derive(Clone)]
struct WireCache {
    values: Arc<Vec<Value>>,
    bytes: usize,
}

struct Entry {
    tool: Arc<dyn AnyTool>,
    /// The tool as a chat request lists it, built once when it joins, so every request sends the
    /// same bytes and the vendor's cache of them holds.
    wire: Value,
}

impl Entry {
    fn visible(&self, mode: Option<&crate::mode::Mode>) -> bool {
        mode.is_none_or(|mode| {
            !mode.hidden_tools.contains(&self.tool.spec().name) && !self.tool.hidden_in(mode)
        })
    }

    fn is_mcp(&self) -> bool {
        // `__` is reserved for <server>__<tool>, including resources and prompts.
        self.tool.spec().name.contains("__")
    }
}

impl RegistryInner {
    fn insert(&mut self, tool: Arc<dyn AnyTool>, vars: &[(&str, &str)]) -> Result<(), Taken> {
        let name = tool.spec().name.as_str();
        if name == mcp::discovery::SPEC.name
            || self.entries.iter().any(|e| e.tool.spec().name == name)
        {
            return Err(Taken);
        }
        self.entries.push(Arc::new(entry(tool, vars)));
        self.wire.clear();
        Ok(())
    }

    fn discovery(&self, mode: Option<&crate::mode::Mode>) -> Option<&Entry> {
        let helper = self.discovery.as_ref().filter(|e| e.visible(mode))?;
        self.catalog(mode)
            .nth(limits::get().mcp.discovery_threshold.value)?;
        Some(helper)
    }

    fn catalog<'a>(
        &'a self,
        mode: Option<&'a crate::mode::Mode>,
    ) -> impl Iterator<Item = &'a Spec> {
        self.entries
            .iter()
            .filter(move |e| e.is_mcp() && e.visible(mode))
            .map(|e| e.tool.spec())
    }
}

/// The tool's name is another's already; the first keeps it.
#[derive(Debug)]
pub struct Taken;

impl Registry {
    fn new(entries: Vec<Arc<Entry>>, discovery: bool) -> Self {
        let inner = Arc::new_cyclic(|weak| {
            Mutex::new(RegistryInner {
                entries,
                discovery: discovery.then(|| mcp::discovery::entry(WeakRegistry(weak.clone()))),
                ..RegistryInner::default()
            })
        });
        Self { inner }
    }

    pub(crate) fn downgrade(&self) -> WeakRegistry {
        WeakRegistry(Arc::downgrade(&self.inner))
    }

    /// Every tool, with bash running `shell` (the `shell` setting; `None` picks one).
    pub fn builtin(shell: Option<&str>) -> Self {
        Self::with_shell(bash::shell::resolve(shell))
    }

    pub(crate) fn configured(settings: &crate::config::settings::Settings) -> Self {
        let tools = Self::with_shell(bash::shell::configured(settings));
        if settings.isolation.is_some() {
            tools.subset(&crate::io::proc::isolation::DATA.tools)
        } else {
            tools
        }
    }

    fn with_shell(shell: bash::shell::Shell) -> Self {
        let mut vars = limits::vars("tools");
        vars.push(("shell_note".to_owned(), shell.note.clone()));
        let vars: Vec<(&str, &str)> = vars.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let tools: Vec<Arc<dyn AnyTool>> = vec![
            Arc::new(read::Read),
            Arc::new(write::Write),
            Arc::new(edit::Edit),
            Arc::new(fs::Fs),
            Arc::new(bash::Bash::new(shell)),
            Arc::new(bash::BashJob),
            Arc::new(glob::Glob),
            Arc::new(grep::Grep),
            Arc::new(ast_grep::AstGrep),
            Arc::new(symbols::Symbols),
            Arc::new(lsp::Lsp::default()),
            Arc::new(decompile::Decompile),
            Arc::new(zword::Zword),
            Arc::new(obscura::Obscura),
            Arc::new(github_search::GithubSearch),
            Arc::new(forum::Sections),
            Arc::new(forum::Topics),
            Arc::new(forum::ThreadTool),
            Arc::new(forum::Search),
            Arc::new(forum::Post),
            Arc::new(todowrite::TodoWrite),
            Arc::new(question::Question),
            Arc::new(plan_exit::PlanExit),
            Arc::new(task::Task),
            Arc::new(finish::Finish),
        ];
        let registry = Self::new(Vec::new(), true);
        for tool in tools {
            registry
                .add(tool, &vars)
                .expect("built-in tools have names of their own");
        }
        registry
    }

    /// Adds `tool` after the others, its description's `{placeholders}` filled from `vars`; a
    /// tool from outside passes none, so its words go out as written.
    pub fn add(&self, tool: Arc<dyn AnyTool>, vars: &[(&str, &str)]) -> Result<(), Taken> {
        self.inner.lock().unwrap().insert(tool, vars)
    }

    /// Replaces every tool whose name starts with `prefix` (one MCP server's) with `tools`, for
    /// the next request's tool list; names another tool holds are skipped.
    pub fn replace_prefix(&self, prefix: &str, tools: Vec<Arc<dyn AnyTool>>) {
        let mut inner = self.inner.lock().unwrap();
        inner
            .entries
            .retain(|e| !e.tool.spec().name.starts_with(prefix));
        for tool in tools {
            let _ = inner.insert(tool, &[]);
        }
        let RegistryInner {
            entries, selected, ..
        } = &mut *inner;
        selected.retain(|name| entries.iter().any(|e| e.tool.spec().name == *name));
        inner.wire.clear();
    }

    /// The tools of this registry that `names` names, in this registry's order, so their wire
    /// list keeps it.
    pub fn subset(&self, names: &[String]) -> Self {
        let names: HashSet<_> = names.iter().collect();
        let inner = self.inner.lock().unwrap();
        let entries = inner
            .entries
            .iter()
            .filter(|e| names.contains(&e.tool.spec().name))
            .cloned()
            .collect();
        Self::new(
            entries,
            inner.discovery.is_some() && names.contains(&mcp::discovery::SPEC.name),
        )
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn AnyTool>> {
        let inner = self.inner.lock().unwrap();
        if name == mcp::discovery::SPEC.name {
            return inner.discovery(None).map(|e| Arc::clone(&e.tool));
        }
        inner
            .entries
            .iter()
            .find(|e| e.tool.spec().name == name)
            .map(|e| Arc::clone(&e.tool))
    }

    pub fn each_name(&self) -> Vec<String> {
        let inner = self.inner.lock().unwrap();
        inner
            .entries
            .iter()
            .map(Arc::as_ref)
            .chain(inner.discovery(None))
            .map(|e| e.tool.spec().name.clone())
            .collect()
    }

    pub fn names(&self) -> String {
        self.each_name().join(", ")
    }

    /// Only names offered on the wire, so an unknown call never expands the deferred catalog.
    pub fn names_for(&self, mode: &crate::mode::Mode) -> String {
        self.wire_for(mode)
            .iter()
            .filter_map(|tool| tool["function"]["name"].as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The `tools` array of a chat request, shared and rebuilt only when the tools change.
    pub fn wire(&self) -> Arc<Vec<Value>> {
        self.cached_wire(None).values
    }

    /// Serialized bytes of `wire()`, computed once per tool-list version.
    pub fn wire_bytes(&self) -> usize {
        self.cached_wire(None).bytes
    }

    /// The tools for a request in `mode`: tools the mode cannot use are left out.
    pub fn wire_for(&self, mode: &crate::mode::Mode) -> Arc<Vec<Value>> {
        self.cached_wire(Some(mode)).values
    }

    /// Fetch both under the same lock, even when MCP changes during a turn.
    pub(crate) fn request_tools(&self, mode: &crate::mode::Mode) -> (Arc<Vec<Value>>, usize) {
        let cached = self.cached_wire(Some(mode));
        (cached.values, cached.bytes)
    }

    /// Serialized bytes of `wire_for(mode)`.
    pub fn wire_bytes_for(&self, mode: &crate::mode::Mode) -> usize {
        self.cached_wire(Some(mode)).bytes
    }

    fn cached_wire(&self, mode: Option<&crate::mode::Mode>) -> WireCache {
        let key = mode.map_or("", |m| m.id.as_str());
        let mut inner = self.inner.lock().unwrap();
        if let Some(cache) = inner.wire.get(key) {
            return cache.clone();
        }
        let discovery = inner.discovery(mode);
        let mut values = Vec::new();
        for entry in &inner.entries {
            if discovery.is_some()
                && entry.is_mcp()
                && !inner.selected.contains(&entry.tool.spec().name)
            {
                continue;
            }
            if entry.visible(mode) {
                values.push(entry.wire.clone());
            }
        }
        if let Some(helper) = discovery {
            values.push(helper.wire.clone());
        }
        let bytes = values
            .iter()
            .map(|value| serde_json::to_string(value).map_or(0, |s| s.len()))
            .sum();
        let cache = WireCache {
            values: Arc::new(values),
            bytes,
        };
        inner.wire.insert(key.to_owned(), cache.clone());
        cache
    }
}

fn entry(tool: Arc<dyn AnyTool>, vars: &[(&str, &str)]) -> Entry {
    let spec = tool.spec();
    let wire = json!({
        "type": "function",
        "function": {
            "name": spec.name,
            "description": template::fill(&spec.description, vars).trim(),
            "parameters": spec.parameters,
        }
    });
    Entry { tool, wire }
}

#[cfg(test)]
mod tests {
    use super::testing::{Project, sample};
    use super::*;

    #[test]
    fn every_schema_fits_its_arguments() {
        let project = Project::new();
        let registry = Registry::builtin(None);
        for name in registry.each_name() {
            let tool = registry.get(&name).unwrap();
            let args = sample(&tool.spec().parameters);
            if let Err(Refusal::InvalidArgs(e)) = project.check(tool.as_ref(), &args) {
                panic!("{name}: schema sample rejected: {e}");
            }
        }
    }

    #[test]
    fn a_long_reply_keeps_its_head_and_says_where_it_was_cut() {
        let max = limits::get().tools.max_lines.value;
        let text: String = (0..max + 5).map(|i| format!("{i}\n")).collect();
        let out = Output::head(&text);
        assert!(out.content.starts_with("0\n1\n"), "{}", out.content);
        let note = format!("[Cut at {max} of {} lines.]", max + 5);
        assert!(out.content.ends_with(&note), "{}", out.content);
        assert_eq!(Output::head("short").content, "short");
    }

    #[test]
    fn wire_specs_fill_every_placeholder() {
        for spec in Registry::builtin(None).wire().iter() {
            let text = spec["function"]["description"].as_str().unwrap();
            assert!(!text.contains('{'), "unfilled placeholder in: {text}");
        }
    }

    #[test]
    fn wire_is_cached_until_the_tool_list_changes() {
        let registry = Registry::builtin(None);
        let first = registry.wire();
        let second = registry.wire();
        assert!(Arc::ptr_eq(&first, &second));
        let before = registry.wire_bytes();
        registry
            .add(outside("server__echo", "Echoes."), &[])
            .unwrap();
        let changed = registry.wire();
        assert!(!Arc::ptr_eq(&first, &changed));
        assert_eq!(changed.len(), first.len() + 1);
        assert!(registry.wire_bytes() > before);
    }

    #[test]
    fn a_modes_tool_list_leaves_out_tools_it_cannot_use() {
        let registry = Registry::builtin(None);
        let names = |mode: &crate::mode::Mode| {
            registry
                .wire_for(mode)
                .iter()
                .filter_map(|v| v["function"]["name"].as_str().map(str::to_owned))
                .collect::<Vec<_>>()
        };
        for mode in crate::mode::all() {
            let listed = names(mode);
            for hidden in &mode.hidden_tools {
                assert!(
                    registry.get(hidden).is_some(),
                    "{} hides unknown tool {hidden}",
                    mode.id
                );
                assert!(!listed.contains(hidden), "{} still lists {hidden}", mode.id);
            }
        }
        let plan = names(crate::mode::get("plan").unwrap());
        let manual = names(crate::mode::get("manual").unwrap());
        assert!(plan.contains(&"plan_exit".to_owned()));
        assert!(!manual.contains(&"plan_exit".to_owned()));
        assert!(!plan.contains(&"bash_job".to_owned()));
        assert!(manual.contains(&"bash_job".to_owned()));
        assert!(registry.wire_bytes_for(crate::mode::get("plan").unwrap()) < registry.wire_bytes());
        let cached = registry.wire_for(crate::mode::get("plan").unwrap());
        assert!(Arc::ptr_eq(
            &cached,
            &registry.wire_for(crate::mode::get("plan").unwrap())
        ));
    }

    /// A tool from outside, named and worded by `name` and `description`.
    struct Outside(Spec);

    impl Tool for Outside {
        type Args = Value;
        fn spec(&self) -> &Spec {
            &self.0
        }
        fn check(&self, _: &Value, _: &ToolCx<'_>) -> Result<Check, Refusal> {
            Ok(Check::new(Vec::new()))
        }
        fn run<'a>(&'a self, _: Value, _: &'a ToolCx<'a>) -> BoxFuture<'a, Result<Output, String>> {
            Box::pin(async { Ok(Output::ok("")) })
        }
    }

    fn outside(name: &str, description: &str) -> Arc<dyn AnyTool> {
        Arc::new(Outside(Spec::load(
            name,
            description,
            r#"{"type":"object"}"#,
        )))
    }

    #[test]
    fn a_tool_added_later_keeps_its_words_and_a_taken_name_is_refused() {
        let registry = Registry::builtin(None);
        let before = registry.wire();
        registry
            .add(outside("server__echo", "Echoes {max_lines} lines."), &[])
            .unwrap();
        let wire = registry.wire();
        assert_eq!(wire[..before.len()], before[..]);
        let added = &wire[before.len()]["function"];
        assert_eq!(added["description"], "Echoes {max_lines} lines.");
        assert!(registry.add(outside("read", "another read"), &[]).is_err());
        assert_eq!(registry.wire().len(), before.len() + 1);
        registry.replace_prefix("server__", vec![outside("server__new", "New tool.")]);
        let names = registry.each_name();
        assert!(!names.iter().any(|n| n == "server__echo"));
        assert!(names.iter().any(|n| n == "server__new"));
    }
}
