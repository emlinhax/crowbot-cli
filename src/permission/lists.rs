//! Named shell command lists (data/command_lists.toml), written once for every rule and mode lock
//! that takes one by `list = "<name>"`.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use serde::Deserialize;

use crate::data;
use crate::text::wildcard::wildcard;

static LISTS: LazyLock<BTreeMap<String, List>> = data::load!("command_lists.toml");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct List {
    #[serde(default)]
    commands: Vec<String>,
    #[serde(default)]
    patterns: Vec<String>,
}

/// The rule patterns list `name` stands for, or `None` when there is no such list.
pub fn patterns(name: &str) -> Option<Vec<String>> {
    let list = LISTS.get(name)?;
    Some(
        commands(&list.commands)
            .chain(list.patterns.iter().cloned())
            .collect(),
    )
}

/// Whether `command` only looks: an inspection, with no flag that makes it write or run another
/// program.
pub fn only_inspects(command: &str) -> bool {
    let listed = |name| {
        patterns(name)
            .into_iter()
            .flatten()
            .any(|p| wildcard(&p, command))
    };
    listed("inspect") && !listed("unsafe_flags")
}

/// Each command matches alone or followed by arguments: `git log` and `git log -5`, never
/// `git logx`.
pub fn commands(commands: &[String]) -> impl Iterator<Item = String> + '_ {
    commands.iter().flat_map(|c| [c.clone(), format!("{c} *")])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_parse_and_commands_take_arguments() {
        let inspect = patterns("inspect").unwrap();
        assert!(inspect.iter().any(|p| p == "git log *"));
        assert!(inspect.iter().any(|p| p == "git branch -a"));
        assert!(!inspect.iter().any(|p| p == "git branch *"));
        assert!(patterns("checks").is_some() && patterns("unsafe_flags").is_some());
        assert!(patterns("nope").is_none());
    }

    #[test]
    fn an_inspection_that_can_write_is_not_only_one() {
        for looks in ["git log -5", "ls", "find . -name '*.rs'", "git branch"] {
            assert!(only_inspects(looks), "{looks}");
        }
        for writes in [
            "make",
            "find . -delete",
            "git diff --output=x",
            "git branch new",
        ] {
            assert!(!only_inspects(writes), "{writes}");
        }
    }
}
