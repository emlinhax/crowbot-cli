//! Hide project sessions from discovery without moving transcripts or their children.

use std::path::Path;
use std::sync::LazyLock;

use futures_util::future::BoxFuture;
use serde::Deserialize;

use super::{Command, Ctx, Outcome, Spec};
use crate::data;
use crate::session::list;
use crate::text::template::fill;

static SPEC: LazyLock<Spec> = super::spec!("archive");
static TEXT: LazyLock<Text> = data::load!("commands/archive.toml", "text");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    empty: String,
    row: String,
    active: String,
    unavailable: String,
    saved: String,
    restored: String,
}

pub struct Archive;

impl Command for Archive {
    fn spec(&self) -> &Spec {
        &SPEC
    }

    fn run<'a>(
        &'a self,
        cx: &'a Ctx<'a>,
        args: &'a [String],
    ) -> BoxFuture<'a, anyhow::Result<Outcome>> {
        Box::pin(async move {
            let paths = &cx.app.paths;
            let history = cx.scope.invoke("history");
            if args.is_empty() || args == ["list"] {
                let ids = list::archived(paths);
                let text = if ids.is_empty() {
                    fill(&TEXT.empty, &[("history", &history)])
                } else {
                    ids.iter()
                        .map(|id| fill(&TEXT.row, &[("id", id)]))
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                return Ok(text.into());
            }
            let (id, save) = match args {
                [verb, id] if verb == "save" => (id, true),
                [verb, id] if verb == "restore" => (id, false),
                _ => return Err(cx.usage(&SPEC)),
            };
            if save
                && let Some(session) = &cx.session
                && let Some(stem) = Path::new(&session.file)
                    .file_stem()
                    .and_then(|s| s.to_str())
                && stem.eq_ignore_ascii_case(id)
            {
                anyhow::bail!("{}", TEXT.active);
            }
            if !list::set_archived(paths, id, save)? {
                anyhow::bail!(fill(
                    &TEXT.unavailable,
                    &[
                        ("history", &history),
                        ("list", &cx.scope.invoke("archive list"))
                    ],
                ));
            }
            let text = if save {
                let restore = cx.scope.invoke(&format!("archive restore {id}"));
                fill(&TEXT.saved, &[("id", id), ("restore", &restore)])
            } else {
                fill(&TEXT.restored, &[("id", id)])
            };
            Ok(text.into())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;
    use crate::commands::{Scope, Session};
    use crate::conversation::message::Message;
    use crate::io::fs;
    use crate::session::{entry::Parent, transcript::Transcript};

    #[tokio::test]
    async fn archive_round_trip_preserves_the_branch_and_child_logs() {
        let root = tempfile::tempdir().unwrap();
        let app = App::for_tests(root.path());
        let paths = &app.paths;
        let cx = Ctx {
            app: &app,
            scope: Scope::Cli,
            session: None,
        };
        let mut session = Transcript::create(paths);
        session.push(Message::user_text("private prompt")).unwrap();
        session.push(Message::user_text("discarded")).unwrap();
        session.rewind(1).unwrap();
        let id = session.id();
        let mut child = Transcript::child(
            paths,
            Parent {
                session: id.into(),
                call: "call".into(),
                agent: "explore".into(),
            },
        );
        child.push(Message::user_text("child")).unwrap();
        let before = [session.file(), child.file()].map(|path| fs::read_bytes(path).unwrap());
        assert_eq!(list::list(paths).len(), 1);
        let save = ["save".into(), id.into()];
        let restore = ["restore".into(), id.into()];
        assert!(Archive.run(&cx, &restore).await.is_err());
        let out = Archive.run(&cx, &save).await.unwrap();
        assert!(out.text.contains(&format!("crowbot archive restore {id}")));
        assert!(Archive.run(&cx, &save).await.is_err());
        assert_eq!(list::latest(paths), None);
        assert!(list::list(paths).is_empty());
        assert_eq!(list::history_files(paths).count(), 0);
        let out = Archive.run(&cx, &["list".into()]).await.unwrap();
        assert_eq!(out.text, format!("- `{id}`"));
        Archive.run(&cx, &restore).await.unwrap();
        assert_eq!(list::latest(paths).as_deref(), session.path());
        assert_eq!(list::list(paths)[0].prompts, 1);
        assert_eq!(list::history_files(paths).count(), 1);
        assert_eq!(
            [session.file(), child.file()].map(|path| fs::read_bytes(path).unwrap()),
            before
        );
        let empty = Archive.run(&cx, &[]).await.unwrap();
        assert!(empty.text.contains("crowbot history"));
    }

    #[tokio::test]
    async fn archive_refuses_the_active_session_and_malformed_arguments() {
        let root = tempfile::tempdir().unwrap();
        let app = App::for_tests(root.path());
        let mut session = Transcript::create(&app.paths);
        session.push(Message::user_text("active")).unwrap();
        let cx = Ctx {
            app: &app,
            scope: Scope::Session,
            session: Some(Session {
                jobs: Default::default(),
                agents: Default::default(),
                budget: Default::default(),
                model: String::new(),
                preset: None,
                effort: None,
                mode: String::new(),
                context_pct: None,
                cost_micros: 0,
                file: session.file().display().to_string(),
                snapshots_off: None,
                mcp: Vec::new(),
            }),
        };
        let save = ["save".into(), session.id().into()];
        let err = Archive.run(&cx, &save).await.unwrap_err();
        assert_eq!(err.to_string(), TEXT.active);
        for args in ["save", "restore", "list id", "save id extra", "remove id"] {
            let args: Vec<_> = args.split_whitespace().map(str::to_owned).collect();
            let err = Archive.run(&cx, &args).await.unwrap_err();
            assert_eq!(err.to_string(), cx.usage(&SPEC).to_string());
        }
        assert_eq!(list::latest(&app.paths).as_deref(), session.path());
    }
}
