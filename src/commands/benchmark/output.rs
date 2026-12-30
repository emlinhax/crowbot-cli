//! Exercise the terminal redraw and tail-budget steps of command output reporting in memory.

use anyhow::{Result, ensure};
use serde_json::{Value, json};

use super::{WORK, invalid, measure};
use crate::config::limits;
use crate::text::{
    controls,
    truncate::{self, Keep},
};

pub(super) async fn run() -> Result<Value> {
    let limits = &limits::get().tools;
    let mut input =
        "running…\r\x1b[32mpassed\x1b[0m: parser handles UTF-8 ✓\n".repeat(WORK.output_lines);
    input.push_str("complete");
    measure(
        "output",
        || async {
            let text = controls::as_printed(&input);
            Ok(truncate::cut(
                &text,
                Keep::Tail,
                limits.max_lines.value,
                limits.max_bytes.value,
            ))
        },
        |cut| {
            ensure!(
                cut.truncated()
                    && cut.total_lines == WORK.output_lines + 1
                    && cut.kept_lines <= limits.max_lines.value
                    && cut.text.len() <= limits.max_bytes.value
                    && cut.text.starts_with("passed:")
                    && cut.text.ends_with("\ncomplete")
                    && !cut.text.contains(['\r', '\x1b']),
                "{}",
                invalid("output")
            );
            Ok(json!({
                "input_bytes": input.len(), "input_lines": cut.total_lines,
                "output_bytes": cut.text.len(), "output_lines": cut.kept_lines,
            }))
        },
    )
    .await
}
