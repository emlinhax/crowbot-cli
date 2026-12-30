use std::sync::LazyLock;

use futures_util::future::BoxFuture;

use super::{Command, Ctx, Outcome, Spec};
use crate::release::update;

static SPEC: LazyLock<Spec> = super::spec!("update");

pub struct Update;

impl Command for Update {
    fn spec(&self) -> &Spec {
        &SPEC
    }

    fn run<'a>(
        &'a self,
        cx: &'a Ctx<'a>,
        args: &'a [String],
    ) -> BoxFuture<'a, anyhow::Result<Outcome>> {
        Box::pin(async move {
            let text = match args {
                [] => update::now(&cx.app.http, &cx.app.paths, update::Tell::Here)
                    .await?
                    .say(),
                [flag] if flag == "--check" => update::check(&cx.app.http).await?,
                _ => return Err(cx.usage(&SPEC)),
            };
            Ok(text.into())
        })
    }
}
