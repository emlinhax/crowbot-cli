//! Named bookmarks into append-only session logs. Resume forks the saved prefix, never rewinds
//! the source or replays its tools.

use std::path::PathBuf;
use std::sync::LazyLock;

use anyhow::{Context, ensure};
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};

use super::{Command, Ctx, Effect, Outcome, Spec};
use crate::config::paths::Paths;
use crate::data;
use crate::io::fs;
use crate::session::{list::project_header, reader, store::Store, transcript::Transcript};
use crate::text::{digest::sha256_hex, template::fill};

static SPEC: LazyLock<Spec> = super::spec!("checkpoint");
static TEXT: LazyLock<Text> = data::load!("commands/checkpoint.toml", "text");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    invalid: String,
    empty: String,
    none: String,
    missing: String,
    exists: String,
    saved: String,
    resumed: String,
    changed: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Bookmark {
    session: String,
    bytes: usize,
    digest: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckpointAction {
    Save(String),
    Resume(String),
}

pub struct Checkpoint;

impl Command for Checkpoint {
    fn spec(&self) -> &Spec {
        &SPEC
    }

    fn run<'a>(
        &'a self,
        cx: &'a Ctx<'a>,
        args: &'a [String],
    ) -> BoxFuture<'a, anyhow::Result<Outcome>> {
        Box::pin(async move {
            let action = match args {
                [] => return Ok(list(&cx.app.paths)?.into()),
                [arg] if arg == "list" => return Ok(list(&cx.app.paths)?.into()),
                [verb, name] if verb == "save" => CheckpointAction::Save(name.clone()),
                [verb, name] if verb == "resume" => CheckpointAction::Resume(name.clone()),
                _ => return Err(cx.usage(&SPEC)),
            };
            Ok(Effect::Checkpoint(action).into())
        })
    }
}

fn valid(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

fn path(paths: &Paths, name: &str) -> anyhow::Result<PathBuf> {
    ensure!(valid(name), "{}", TEXT.invalid);
    Ok(paths.checkpoints_dir().join(format!("mark-{name}.json")))
}

fn list(paths: &Paths) -> anyhow::Result<String> {
    let dir = paths.checkpoints_dir();
    if !fs::exists(&dir) {
        return Ok(TEXT.none.clone());
    }
    let names: Vec<_> = fs::list_dir(&dir)?
        .into_iter()
        .filter_map(|entry| {
            let name = entry.name.strip_prefix("mark-")?.strip_suffix(".json")?;
            (!entry.is_dir && bookmark(paths, name).is_ok()).then(|| format!("- `{name}`"))
        })
        .collect();
    Ok(if names.is_empty() {
        TEXT.none.clone()
    } else {
        names.join("\n")
    })
}

fn bookmark(paths: &Paths, name: &str) -> anyhow::Result<Bookmark> {
    let file = path(paths, name)?;
    ensure!(!fs::is_link(&file), "{}", TEXT.changed);
    let mark: Bookmark = fs::read_json(&file)
        .context(TEXT.changed.clone())?
        .with_context(|| fill(&TEXT.missing, &[("name", name)]))?;
    ensure!(
        valid(&mark.session)
            && mark.bytes > 0
            && mark.digest.len() == 64
            && mark.digest.bytes().all(|b| b.is_ascii_hexdigit()),
        "{}",
        TEXT.changed
    );
    Ok(mark)
}

fn sources(paths: &Paths, session: &str) -> impl Iterator<Item = PathBuf> {
    let name = format!("{session}.jsonl");
    [paths.sessions_dir(), paths.legacy_sessions_dir()]
        .into_iter()
        .filter(|dir| !fs::is_link(dir))
        .map(move |dir| dir.join(&name))
        .filter(|file| fs::file_stats(file).is_some())
}

fn belongs(paths: &Paths, text: &str) -> bool {
    text.lines()
        .next()
        .is_some_and(|line| project_header(&paths.project, line))
}

impl CheckpointAction {
    pub(crate) fn apply(
        &self,
        paths: &Paths,
        current: &Transcript,
    ) -> anyhow::Result<(String, Option<PathBuf>)> {
        match self {
            Self::Save(name) => {
                let file = path(paths, name)?;
                ensure!(
                    current.path().is_some() && current.last_id().is_some(),
                    "{}",
                    TEXT.empty
                );
                ensure!(
                    valid(current.id())
                        && sources(paths, current.id()).any(|p| p == current.file()),
                    "{}",
                    TEXT.changed
                );
                let saved = fs::read_string(current.file())?.context(TEXT.changed.clone())?;
                ensure!(belongs(paths, &saved), "{}", TEXT.changed);
                let head = reader::read(&saved).branch.pop().map(|(id, _)| id);
                ensure!(head.as_deref() == current.last_id(), "{}", TEXT.changed);
                let mark = Bookmark {
                    session: current.id().to_owned(),
                    bytes: saved.len(),
                    digest: sha256_hex(saved.as_bytes()),
                };
                let mut writer = fs::Appender::create(&file, fs::Access::Private).map_err(|e| {
                    if e.kind() == std::io::ErrorKind::AlreadyExists {
                        anyhow::anyhow!(fill(&TEXT.exists, &[("name", name)]))
                    } else {
                        e.into()
                    }
                })?;
                writer.append(&serde_json::to_vec(&mark)?)?;
                Ok((fill(&TEXT.saved, &[("name", name)]), None))
            }
            Self::Resume(name) => {
                let mark = bookmark(paths, name)?;
                let prefix = sources(paths, &mark.session)
                    .filter_map(|file| fs::read_prefix(&file, mark.bytes).ok())
                    .find(|text| belongs(paths, text) && sha256_hex(text.as_bytes()) == mark.digest)
                    .context(TEXT.changed.clone())?;
                let fork = Store::fork(paths, &prefix)?;
                Ok((fill(&TEXT.resumed, &[("name", name)]), Some(fork)))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::message::Message;
    use crate::session::entry::{Snap, State};

    #[test]
    fn legacy_bookmarks_read_only_the_saved_prefix_and_check_the_project() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().into(), "a/b".into());
        let other = Paths::at(dir.path().into(), "a-b".into());
        let mut t = Transcript::create(&paths);
        t.push(Message::user_text("old")).unwrap();
        let legacy = paths.legacy_sessions_dir();
        fs::make_dir(&legacy).unwrap();
        let file = legacy.join(t.file().file_name().unwrap());
        fs::rename(t.file(), &file).unwrap();
        let (old, _) = Transcript::open(&file).unwrap();
        let save = CheckpointAction::Save("old".into());
        save.apply(&paths, &old).unwrap();
        assert!(save.apply(&other, &old).is_err());
        let mark = bookmark(&paths, "old").unwrap();
        fs::write_json(&path(&other, "old").unwrap(), &mark, fs::Access::Private).unwrap();
        let mut bytes = fs::read_bytes(&file).unwrap();
        bytes.push(0xff);
        fs::write_atomic(&file, &bytes, fs::Access::Private).unwrap();
        let resume = CheckpointAction::Resume("old".into());
        assert!(resume.apply(&other, &old).is_err());
        let fork = resume.apply(&paths, &old).unwrap().1.unwrap();
        assert!(fork.starts_with(paths.sessions_dir()));
        assert_eq!(Transcript::open(&fork).unwrap().0.messages, old.messages);
        assert_eq!(fs::read_bytes(&file).unwrap(), bytes);
    }

    #[test]
    fn corrupt_bookmarks_do_not_hide_good_ones_or_create_forks() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().into(), "project".into());
        let mut t = Transcript::create(&paths);
        t.push(Message::user_text("first")).unwrap();
        CheckpointAction::Save("good".into())
            .apply(&paths, &t)
            .unwrap();
        let file = path(&paths, "bad").unwrap();
        fs::write_atomic(&file, b"{", fs::Access::Private).unwrap();
        assert_eq!(list(&paths).unwrap(), "- `good`");
        let resume = CheckpointAction::Resume("bad".into());
        assert_eq!(
            resume.apply(&paths, &t).unwrap_err().to_string(),
            TEXT.changed
        );
        let mut mark = bookmark(&paths, "good").unwrap();
        mark.bytes = usize::MAX;
        fs::write_json(&file, &mark, fs::Access::Private).unwrap();
        assert!(resume.apply(&paths, &t).is_err());
        assert_eq!(fs::list_dir(&paths.sessions_dir()).unwrap().len(), 1);
    }

    #[test]
    fn bookmarks_survive_rewinds_without_replaying_writes_or_inheriting_auto() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().join("home"), dir.path().to_owned());
        let mut t = Transcript::create(&paths);
        let save = CheckpointAction::Save("review".into());
        assert!(save.apply(&paths, &t).is_err());
        t.push_prompt(
            Message::user_text("first"),
            State {
                model: "m".into(),
                effort: None,
                mode: Some("auto".into()),
            },
        )
        .unwrap();
        let id = t.last_id().unwrap().to_string();
        t.snapshot(
            &id,
            Snap {
                before: "tree".into(),
                after: None,
            },
        )
        .unwrap();
        save.apply(&paths, &t).unwrap();
        assert!(save.apply(&paths, &t).is_err());
        assert!(list(&paths).unwrap().contains("review"));
        assert!(path(&paths, "../bad").is_err());
        t.rewind(0).unwrap();
        t.push(Message::user_text("second")).unwrap();
        let resume = CheckpointAction::Resume("review".into());
        let fork = resume.apply(&paths, &t).unwrap().1.unwrap();
        assert_ne!(fork, t.file());
        let (branch, state) = Transcript::open(&fork).unwrap();
        assert_eq!(state.state.unwrap().mode, None);
        assert!(branch.snapshot_at(0).is_none());
        assert_eq!(branch.messages, [Message::user_text("first")]);
        assert_eq!(
            Transcript::open(t.file()).unwrap().0.messages,
            [Message::user_text("second")]
        );
        fs::write_atomic(t.file(), b"broken", fs::Access::Private).unwrap();
        assert!(resume.apply(&paths, &t).is_err());
    }
}
