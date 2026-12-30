use std::sync::LazyLock;

use futures_util::future::BoxFuture;
use serde::Deserialize;

use super::{Command, Ctx, Outcome, Spec};
use crate::config::settings::OnLimit;
use crate::data;
use crate::text::{template::fill, units::usd_micros};

static SPEC: LazyLock<Spec> = super::spec!("budget");
static TEXT: LazyLock<Text> = data::load!("commands/budget.toml", "text");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    body: String,
    task: String,
    no_task: String,
    on: String,
    off: String,
    pause: String,
    stop: String,
}

pub struct Budget;

impl Command for Budget {
    fn spec(&self) -> &Spec {
        &SPEC
    }

    fn run<'a>(
        &'a self,
        cx: &'a Ctx<'a>,
        args: &'a [String],
    ) -> BoxFuture<'a, anyhow::Result<Outcome>> {
        Box::pin(async move {
            cx.no_args(&SPEC, args)?;
            let b = &cx.app.settings.budget;
            let (spent, task) = match &cx.session {
                Some(s) => {
                    let c = s.budget;
                    (
                        c.session,
                        fill(
                            &TEXT.task,
                            &[
                                ("spent", &usd_micros(c.task)),
                                ("left", &usd_micros(b.task_micros.saturating_sub(c.task))),
                                ("turns", &c.turns.to_string()),
                                ("tools", &c.tools.to_string()),
                            ],
                        ),
                    )
                }
                None => (
                    cx.saved_session()?.map_or(0, |t| t.spent_micros()),
                    TEXT.no_task.clone(),
                ),
            };
            let action = match b.on_limit {
                OnLimit::Pause => &TEXT.pause,
                OnLimit::Stop => &TEXT.stop,
            };
            Ok(fill(
                &TEXT.body,
                &[
                    ("enabled", if b.enabled { &TEXT.on } else { &TEXT.off }),
                    ("action", action),
                    ("percent", &b.warning_percent.to_string()),
                    ("spent", &usd_micros(spent)),
                    ("cap", &usd_micros(b.session_micros)),
                    ("left", &usd_micros(b.session_micros.saturating_sub(spent))),
                    ("task_cap", &usd_micros(b.task_micros)),
                    ("turn_cap", &b.max_turns_per_task.to_string()),
                    ("tool_cap", &b.max_tool_calls_per_task.to_string()),
                    ("task", &task),
                ],
            )
            .into())
        })
    }
}
