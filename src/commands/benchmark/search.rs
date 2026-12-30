//! Search only the files we created; never walk the project or a shared temporary directory.

use anyhow::{Result, ensure};
use serde_json::{Value, json};

use super::{Scratch, WORK, invalid, measure};
use crate::io::search::{self, Grep, Report};

pub(super) async fn run(scratch: &mut Scratch<'_>) -> Result<Value> {
    let body =
        "pub fn search_item() {\n    let value = 42;\n    consume(value);\n}\n".repeat(WORK.blocks);
    let roots = (0..WORK.files)
        .map(|_| scratch.write("rs", body.as_bytes()))
        .collect::<Result<Vec<_>>>()?;
    let bytes = body.len() * roots.len();
    measure(
        "search",
        || async {
            search::grep(Grep {
                roots: roots.clone(),
                pattern: r"\bfn search_\w+\(".into(),
                glob: None,
                ignore_case: false,
                literal: false,
                multiline: false,
                report: Report::Counts,
                max: WORK.files + 1,
            })
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))
        },
        |(hits, truncated)| {
            ensure!(
                !truncated
                    && hits.len() == WORK.files
                    && hits.iter().all(|h| h.matched == WORK.blocks),
                "{}",
                invalid("search")
            );
            Ok(json!({
                "files": hits.len(), "input_bytes": bytes,
                "matches": hits.iter().map(|h| h.matched).sum::<usize>(),
            }))
        },
    )
    .await
}
