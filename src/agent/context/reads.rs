//! Request-local bases for incremental single-file reads. Never chain deltas.

use std::collections::HashMap;
use std::sync::LazyLock;

use serde::Deserialize;

use super::Slot;
use crate::data;
use crate::text::template::fill;

static TEXT: LazyLock<Text> = data::load!("prompts/read_delta.toml");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    unchanged: String,
    changed: String,
}

#[derive(Default)]
pub(super) struct Reads<'a>(HashMap<String, Read<'a>>);

struct Read<'a> {
    id: &'a str,
    lines: Vec<&'a str>,
}

impl<'a> Reads<'a> {
    pub(super) fn delta(&mut self, slot: &Slot<'a>) -> Option<String> {
        let result = slot.result;
        if result.name != "read" || result.is_error {
            return None;
        }
        let args: serde_json::Value = serde_json::from_str(slot.arguments?).ok()?;
        let item = args.get("path")?;
        let item = match item.as_array().map(Vec::as_slice) {
            Some([one]) => one,
            Some(_) => return None,
            None => item,
        };
        let path = item.get("path").unwrap_or(item).as_str()?;
        if path.is_empty() {
            return None;
        }
        // A page, batch or directory isn't a snapshot. Check the numbered output itself,
        // not just the requested range or the tool's display metadata.
        let lines: Vec<_> = result.content.split('\n').collect();
        if let Some(details) = &result.details
            && (details["lines"][0] != 1
                || details["lines"][1] != lines.len()
                || details["total"] != lines.len())
        {
            return None;
        }
        let max = crate::config::limits::get().tools.max_line_chars.value;
        for (i, line) in lines.iter().enumerate() {
            let (number, body) = line.split_once('\t')?;
            // `read` appends a marker after the character limit on shortened lines.
            if number != format!("{:>6}", i + 1) || (body.len() > max && body.chars().count() > max)
            {
                return None;
            }
        }
        let current = Read {
            id: &result.call_id,
            lines,
        };
        if let Some(base) = self.0.get(path) {
            let delta = base.changes(&current);
            if delta.len() < result.content.len() {
                return Some(delta);
            }
        }
        self.0.insert(path.to_owned(), current);
        None
    }
}

impl Read<'_> {
    fn changes(&self, current: &Read<'_>) -> String {
        let id = serde_json::to_string(self.id).unwrap();
        let prefix = self
            .lines
            .iter()
            .zip(&current.lines)
            .take_while(|(a, b)| a == b)
            .count();
        let old = &self.lines[prefix..];
        let new = &current.lines[prefix..];
        if old.is_empty() && new.is_empty() {
            return fill(&TEXT.unchanged, &[("id", &id)]);
        }
        // Insertions and deletions shift the suffix's numbers, not its text.
        let suffix = old
            .iter()
            .rev()
            .zip(new.iter().rev())
            .take_while(|(a, b)| a.split_once('\t').unwrap().1 == b.split_once('\t').unwrap().1)
            .count();
        let changed = &new[..new.len() - suffix];
        let mut delta = fill(
            &TEXT.changed,
            &[
                ("id", &id),
                ("prefix", &prefix.to_string()),
                ("suffix", &suffix.to_string()),
                ("removed", &(old.len() - suffix).to_string()),
                ("added", &changed.len().to_string()),
            ],
        );
        for line in changed {
            delta.push('\n');
            delta.push_str(line);
        }
        delta
    }
}
