//! Render Markdown into the same styled lines used by the terminal UI.

use anyhow::{Result, ensure};
use serde_json::{Value, json};

use super::{WORK, invalid, measure};
use crate::text::markdown;

pub(super) async fn run() -> Result<Value> {
    let input = WORK.markdown.repeat(WORK.render_sections);
    measure(
        "render",
        || async { Ok(markdown::render(&input, WORK.render_width)) },
        |lines| {
            let spans = lines.iter().map(|line| line.spans.len()).sum::<usize>();
            ensure!(
                lines.len() > WORK.render_sections
                    && spans > lines.len()
                    && lines.iter().all(|line| line.width() <= WORK.render_width),
                "{}",
                invalid("render")
            );
            Ok(json!({
                "input_bytes": input.len(), "width": WORK.render_width,
                "lines": lines.len(), "spans": spans,
            }))
        },
    )
    .await
}
