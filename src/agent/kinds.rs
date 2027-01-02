//! The kinds of subagent the `task` tool starts, one TOML file each: those in data/agents/,
//! registered in `SOURCES`, and the user's own in ~/.crowbot/agents/, where one named like a
//! built-in takes its place. Each says what it is for, which of the parent's tools it gets, and
//! what it adds to the parent's system prompt. Every kind runs under the parent's mode.
// CEILING: a kind cannot be stricter than the mode the user chose. Upgrade: a `mode = "<id>"` key
// giving its subagent a mode cell of its own.
// CEILING: the user's folder only. Upgrade: a trusted project's .crowbot/agents/, listed in the
// trust prompt beside its settings.

use std::sync::LazyLock;

use serde::Deserialize;

use crate::config::paths::Paths;
use crate::config::{limits, own_files};
use crate::data;
use crate::text::template::fill;
use crate::text::wildcard::wildcard;
use crate::tools::{self, Registry};

const SOURCES: &[(&str, &str)] = &[
    ("explore", data::raw!("agents/explore.toml")),
    ("general", data::raw!("agents/general.toml")),
];

/// What a preset's `agent` names besides a kind: the agent the user works with, and any subagent.
pub const MAIN: &str = "main";
pub const SUBAGENT: &str = "subagent";

static TEXT: LazyLock<Text> = data::load!("agents.toml");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    left_out: String,
    reserved: String,
    unknown_tool: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Kind {
    /// Its file's name without `.toml`.
    #[serde(skip)]
    pub id: String,
    pub summary: String,
    /// The parent's tools it gets; `*` stands for any run of characters.
    tools: Vec<String>,
    /// Those of them it does not.
    #[serde(default)]
    except: Vec<String>,
    pub prompt: String,
}

/// The kinds there are, in the order the model is told of them.
pub struct Kinds(Vec<Kind>);

impl Kinds {
    pub fn builtin() -> Self {
        let kinds = SOURCES.iter().map(|(id, src)| Kind {
            id: (*id).to_owned(),
            ..data::parse(src, "agents/*.toml")
        });
        Self(kinds.collect())
    }

    /// The built-in ones and the user's, and what the user should hear of each file of theirs
    /// that is left out.
    pub fn load(paths: &Paths) -> (Self, Vec<String>) {
        let mut kinds = Self::builtin().0;
        let mut left_out = Vec::new();
        for file in own_files::read(&paths.agents()) {
            match file.text.and_then(|text| parse(&file.id, &text)) {
                Ok(own) => match kinds.iter_mut().find(|k| k.id == own.id) {
                    Some(builtin) => *builtin = own,
                    None => kinds.push(own),
                },
                Err(problem) => {
                    let path = file.path.display().to_string();
                    let vars = [("path", path.as_str()), ("problem", &problem)];
                    left_out.push(fill(&TEXT.left_out, &vars));
                }
            }
        }
        (Self(kinds), left_out)
    }

    pub fn all(&self) -> &[Kind] {
        &self.0
    }

    pub fn get(&self, id: &str) -> Option<&Kind> {
        self.0.iter().find(|k| k.id == id)
    }
}

/// The user's kind `id` from its file's text, or why it cannot be used.
fn parse(id: &str, text: &str) -> Result<Kind, String> {
    if [MAIN, SUBAGENT].contains(&id) {
        return Err(fill(&TEXT.reserved, &[("id", id)]));
    }
    let kind: Kind = toml::from_str(text).map_err(|e| e.message().trim().to_owned())?;
    // An MCP server's tools are not known until it has started.
    let mistaken =
        kind.tools.iter().chain(&kind.except).find(|name| {
            !name.contains(['*', '?']) && !name.contains("__") && !tools::exists(name)
        });
    match mistaken {
        Some(tool) => Err(fill(&TEXT.unknown_tool, &[("tool", tool)])),
        None => Ok(Kind {
            id: id.to_owned(),
            ..kind
        }),
    }
}

/// The tools a subagent of `kind` gets from its parent's `registry`, `depth` runs below the
/// frontend's: never the one that hands over the session's plan, which is the parent's to do, nor
/// `task` at the depth limit, so it is never offered a call it could not make.
pub fn tools(kind: &Kind, registry: &Registry, depth: usize) -> Registry {
    let deepest = depth >= limits::get().subagent.max_depth.value;
    let among = |patterns: &[String], name: &str| patterns.iter().any(|p| wildcard(p, name));
    let names: Vec<&str> = registry
        .each_name()
        .filter(|name| among(&kind.tools, name) && !among(&kind.except, name))
        .filter(|name| *name != tools::PLAN_EXIT && !(deepest && *name == tools::TASK))
        .collect();
    registry.subset(&names)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io;
    use crate::tools::testing::{Project, sample};

    #[test]
    fn the_built_in_kinds_name_real_tools() {
        for (id, src) in SOURCES {
            assert!(parse(id, src).is_ok(), "{id}: {:?}", parse(id, src));
        }
    }

    #[test]
    fn general_gets_every_tool_but_handing_over_the_plan_and_starting_another() {
        let registry = Registry::every();
        let kinds = Kinds::builtin();
        let general = tools(kinds.get("general").unwrap(), &registry, 1);
        let want: Vec<&str> = registry
            .each_name()
            .filter(|n| ![tools::PLAN_EXIT, tools::TASK].contains(n))
            .collect();
        assert_eq!(general.each_name().collect::<Vec<_>>(), want);
    }

    #[test]
    fn explore_changes_nothing_and_never_gets_task() {
        let kinds = Kinds::builtin();
        let explore = kinds.get("explore").unwrap();
        let tools = tools(explore, &Registry::every(), 1);
        assert!(tools.get(crate::tools::TASK).is_none());
        let project = Project::new();
        for name in &explore.tools {
            let tool = tools.get(name).unwrap();
            let args = sample(&tool.spec().parameters);
            if let Ok(check) = project.check(tool.as_ref(), &args) {
                for ask in check.asks {
                    assert!(!ask.changes_things(), "{name}: {ask:?}");
                }
            }
        }
    }

    /// The kinds of a user with these files in their folder, and what is said of the others.
    fn with(files: &[(&str, &str)]) -> (Kinds, Vec<String>) {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().join("home"), dir.path().to_path_buf());
        for (name, text) in files {
            let path = paths.agents().join(name);
            io::fs::write_atomic(&path, text.as_bytes(), io::fs::Access::Shared).unwrap();
        }
        Kinds::load(&paths)
    }

    fn own(tools: &str) -> String {
        format!("summary = \"Reviews.\"\ntools = {tools}\nprompt = \"Review it.\"")
    }

    #[test]
    fn the_users_kinds_follow_the_built_in_ones_and_one_of_the_same_name_takes_its_place() {
        let mine = own(r#"["read"]"#);
        let (kinds, left_out) = with(&[
            ("reviewer.toml", &mine),
            ("explore.toml", &mine),
            ("notes.md", "not one"),
        ]);
        let ids: Vec<&str> = kinds.all().iter().map(|k| k.id.as_str()).collect();
        assert_eq!(ids, ["explore", "general", "reviewer"]);
        assert_eq!(kinds.get("explore").unwrap().summary, "Reviews.");
        assert!(left_out.is_empty(), "{left_out:?}");
    }

    #[test]
    fn a_file_that_cannot_be_used_is_left_out_and_said() {
        let good = own(r#"["read"]"#);
        for (name, text, said) in [
            ("bad.toml", "summary =", "bad.toml is left out: "),
            (
                "bad.toml",
                "summary = \"x\"\ntools = []",
                "missing field `prompt`",
            ),
            ("bad.toml", &own(r#"["grpe"]"#), "no tool `grpe`"),
            ("main.toml", &good, "`main`"),
        ] {
            let (kinds, left_out) = with(&[(name, text), ("good.toml", &good)]);
            assert_eq!(kinds.all().len(), SOURCES.len() + 1, "{name}: {text}");
            assert!(
                left_out.len() == 1 && left_out[0].contains(said) && !left_out[0].contains('\n'),
                "{left_out:?}"
            );
        }
    }

    #[test]
    fn a_pattern_stands_for_every_tool_it_matches_and_servers_tools_need_no_start() {
        let text = own(r#"["forum_*", "github__get_issue"]"#) + "\nexcept = [\"forum_post\"]";
        let kind = parse("reader", &text).unwrap();
        let registry = Registry::every();
        let given = tools(&kind, &registry, 1);
        let want: Vec<&str> = registry
            .each_name()
            .filter(|n| n.starts_with("forum_") && *n != "forum_post")
            .collect();
        assert!(!want.is_empty());
        assert_eq!(given.each_name().collect::<Vec<_>>(), want);
    }
}
