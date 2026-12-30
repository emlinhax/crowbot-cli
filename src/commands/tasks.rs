use std::sync::LazyLock;

use futures_util::future::BoxFuture;
use serde::Deserialize;

use super::{Command, Ctx, Effect, Outcome, Scope, Spec};
use crate::data;

static SPEC: LazyLock<Spec> = super::spec!("tasks");
static TEXT: LazyLock<Text> = data::load!("commands/tasks.toml", "text");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    empty: String,
    finished: String,
    resume: String,
}

pub struct Tasks;

impl Command for Tasks {
    fn spec(&self) -> &Spec {
        &SPEC
    }

    fn run<'a>(
        &'a self,
        cx: &'a Ctx<'a>,
        args: &'a [String],
    ) -> BoxFuture<'a, anyhow::Result<Outcome>> {
        Box::pin(async move {
            match args {
                [] => {
                    let saved = cx.saved_session()?;
                    let text = saved
                        .as_ref()
                        .and_then(|t| t.tasks())
                        .map_or(&TEXT.empty, |result| &result.content);
                    Ok(text.clone().into())
                }
                [action] if action == "continue" && cx.scope == Scope::Session => {
                    Ok(Effect::ContinueTasks.into())
                }
                _ => Err(cx.usage(&SPEC)),
            }
        })
    }
}

pub(crate) fn continuation(
    t: &crate::session::transcript::Transcript,
) -> Result<String, &'static str> {
    if t.open_tasks().is_none() {
        return Err(&TEXT.finished);
    }
    Ok(TEXT.resume.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::testing::{Harness, reply, shared, text};
    use crate::session::{entry::Summary, transcript::Transcript};
    use serde_json::json;

    #[tokio::test]
    async fn tasks_survive_compaction_and_reopen_until_completed_or_rewound() {
        let tasks = |status| {
            reply(
                "",
                &[(
                    "t",
                    "todowrite",
                    json!({"todos":[{"content":"Verify saved work", "status":status}]}),
                )],
                "tool_calls",
            )
        };
        let h = Harness::new(vec![
            tasks("pending"),
            text("paused"),
            tasks("completed"),
            text("done"),
        ])
        .await;
        let (_, mut t, _) = h.run(&shared("manual"), |_, _| {}).await;
        t.compact(
            3,
            Summary {
                summary: "short".into(),
                auto: false,
                overflow: false,
                model: "m".into(),
                usage: None,
            },
        )
        .unwrap();
        let (t, _) = Transcript::open(t.file()).unwrap();
        assert!(continuation(&t).is_ok());
        let (_, mut t, _) = h.run_in(t, &shared("manual"), |_, _| {}).await;
        let requests = h.requests();
        assert!(
            requests[2]["messages"]
                .to_string()
                .contains("[ ] Verify saved work")
        );
        assert!(
            !requests[3]["messages"]
                .to_string()
                .contains("[ ] Verify saved work")
        );
        assert!(continuation(&t).is_err());
        t.rewind(4).unwrap();
        assert!(continuation(&t).is_ok());
        t.rewind(1).unwrap();
        assert!(continuation(&t).is_err());
    }
}
