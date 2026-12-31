//! Cold means a fresh declaration index, not a cold OS page cache.

use std::path::PathBuf;

use anyhow::{Result, ensure};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{Scratch, WORK, invalid, measure};
use crate::io::search::symbols;

struct Index(PathBuf);

impl Drop for Index {
    fn drop(&mut self) {
        symbols::clear(&self.0);
    }
}

pub(super) async fn run(scratch: &mut Scratch<'_>) -> Result<[Value; 2]> {
    let mut body = String::from("pub fn parse_more() {}\n");
    for i in 2..WORK.declarations {
        body.push_str(&format!("pub fn item_{i}() {{}}\n"));
    }
    body.push_str("pub fn parse() {}\n");
    let index = Index(scratch.write("rs", body.as_bytes())?);
    let lookup = || async {
        symbols::search(index.0.clone(), "PARSE".into(), CancellationToken::new())
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .ok_or_else(|| anyhow::anyhow!("{}", invalid("symbols")))
    };
    let counts = |found: &symbols::Results| {
        let cached = symbols::counts(&index.0);
        ensure!(
            cached == (1, WORK.declarations)
                && !found.partial
                && found.skipped == 0
                && found.files == 1
                && found.matches == 2
                && matches!(found.hits.as_slice(), [(_, exact), (_, prefix)]
                    if exact.name == "parse" && exact.line == WORK.declarations
                        && prefix.name == "parse_more" && prefix.line == 1),
            "{}",
            invalid("symbols")
        );
        Ok(json!({
            "files": found.files, "input_bytes": body.len(),
            "declarations": cached.1, "matches": found.matches,
        }))
    };
    // Evict only this file, after timing each cold lookup (including the warm-up).
    let cold = measure("symbols_cold", lookup, |found| {
        let result = counts(found);
        symbols::clear(&index.0);
        result
    })
    .await?;
    let warm = measure("symbols_warm", lookup, counts).await?;
    Ok([cold, warm])
}
