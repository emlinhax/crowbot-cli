//! The start of every command crowbot runs, so no way of starting a program can forget to take out
//! what none of them may see.

use std::path::Path;
use std::process::Command;
use std::sync::LazyLock;

use serde::Deserialize;

use crate::data;

static HIDDEN: LazyLock<Hidden> = data::load!("hidden_env.toml");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Hidden {
    names: Vec<String>,
}

/// `program` with `env`, inheriting neither the hidden variables (data/hidden_env.toml) nor those
/// in `unset`. One that `env` sets is set all the same: a server's own config may hand it a key.
pub fn command(program: &Path, unset: &[String], env: &[(String, String)]) -> Command {
    let mut command = Command::new(program);
    for name in HIDDEN.names.iter().chain(unset) {
        command.env_remove(name);
    }
    command.envs(env.iter().map(|(name, value)| (name, value)));
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(command: &Command, name: &str) -> Option<Option<String>> {
        let (_, value) = command.get_envs().find(|(n, _)| *n == name)?;
        Some(value.map(|v| v.to_string_lossy().into_owned()))
    }

    #[test]
    fn every_command_drops_crowbots_key_and_what_the_caller_unsets() {
        let command = command(Path::new("git"), &["GIT_DIR".into()], &[]);
        for name in [crate::auth::ENV_VAR, "CROWBOT_SMOKE_KEY", "GIT_DIR"] {
            assert_eq!(seen(&command, name), Some(None), "{name}");
        }
        assert_eq!(seen(&command, "PATH"), None, "the rest is inherited");
    }

    #[test]
    fn a_hidden_variable_the_caller_sets_itself_is_set() {
        let key = crate::auth::ENV_VAR.to_owned();
        let command = command(Path::new("server"), &[], &[(key.clone(), "theirs".into())]);
        assert_eq!(seen(&command, &key), Some(Some("theirs".into())));
    }
}
