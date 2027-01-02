//! Where a command line runs: a command that names the folder the shell is already in is read as
//! if it named nothing (data/workdir.toml), so `cd <project> && cargo test` asks about `cargo test`.

use std::path::Path;
use std::sync::LazyLock;

use serde::Deserialize;

use crate::data;

static FILE: LazyLock<File> = data::load!("workdir.toml");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    moves: Vec<String>,
    strip: Vec<Strip>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Strip {
    words: Vec<String>,
    keep: usize,
}

/// `command` (one command of a split line) as the gate should read it, or `None` when naming where
/// the shell already is was all it did.
pub fn strip(command: &str, here: &Path) -> Option<String> {
    let words = words(command);
    let form = FILE.strip.iter().find(|form| {
        form.words.len() <= words.len()
            && form
                .words
                .iter()
                .zip(&words)
                .all(|(want, (got, _))| match want.as_str() {
                    "{dir}" => is_here(got, here),
                    want => want == got,
                })
    });
    let Some(form) = form else {
        return Some(command.to_owned());
    };
    let rest = command[words[form.words.len() - 1].1..].trim_start();
    let kept = words[..form.keep].iter().map(|(w, _)| w.as_str());
    let left: Vec<&str> = kept.chain([rest]).filter(|w| !w.is_empty()).collect();
    (!left.is_empty()).then(|| left.join(" "))
}

/// Whether the commands after `command` run somewhere else.
pub fn moves(command: &str) -> bool {
    words(command)
        .first()
        .is_some_and(|(first, _)| FILE.moves.contains(first))
}

/// The folder `command` changes to, as written, when all it does is `cd` there.
pub fn enters(command: &str) -> Option<String> {
    let mut words = words(command).into_iter().map(|(word, _)| word);
    let (cd, dir, more) = (words.next()?, words.next()?, words.next());
    (cd == "cd" && !dir.starts_with('-') && more.is_none()).then_some(dir)
}

fn is_here(dir: &str, here: &Path) -> bool {
    matches!(dir, "." | "./") || Path::new(dir) == here
}

/// Each word with its quotes removed, and the byte offset just past it.
fn words(command: &str) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut quote: Option<char> = None;
    let mut quoted = false;
    for (i, c) in command.char_indices() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => word.push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                quoted = true;
            }
            (None, c) if c.is_whitespace() => {
                if quoted || !word.is_empty() {
                    out.push((std::mem::take(&mut word), i));
                }
                quoted = false;
            }
            (None, c) => word.push(c),
        }
    }
    if quoted || !word.is_empty() {
        out.push((word, command.len()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn naming_the_project_as_the_directory_is_read_as_naming_nothing() {
        let project = Path::new("/tmp/my project");
        let strip = |c: &str| strip(c, project);
        assert_eq!(strip("cd '/tmp/my project'"), None);
        assert_eq!(strip("cd \"/tmp/my project/\""), None);
        assert_eq!(strip("cd ."), None);
        assert_eq!(
            strip("git -C '/tmp/my project' log --oneline -5").as_deref(),
            Some("git log --oneline -5")
        );
        assert_eq!(strip("git -C . status").as_deref(), Some("git status"));
        for elsewhere in [
            "cd /tmp",
            "cd src",
            "git -C /etc log",
            "cd /tmp/my",
            "git log",
        ] {
            assert_eq!(strip(elsewhere).as_deref(), Some(elsewhere));
        }
        assert_eq!(enters("cd 'my dir'").as_deref(), Some("my dir"));
        for not_one_folder in ["cd", "cd -", "cd -P a", "cd a b", "pushd a", "ls a"] {
            assert_eq!(enters(not_one_folder), None, "{not_one_folder}");
        }
        assert!(moves("cd src") && moves("pushd /tmp"));
        assert!(!moves("cdx") && !moves("git -C x log"));
    }
}
