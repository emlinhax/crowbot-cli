//! What a session used, by model and by tool, read from its file: tries taken back, summaries and
//! subagents included.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::conversation::message::{Finish, Message, ToolResult, Usage};
use crate::io;
use crate::session::entry::Entry;

/// Requests by model and calls by tool. A subagent whose file is gone is under the model `""`.
#[derive(Default)]
pub struct Stats {
    pub models: BTreeMap<String, Used>,
    pub tools: BTreeMap<String, Used>,
}

#[derive(Clone, Copy, Default)]
pub struct Used {
    pub times: usize,
    pub failed: usize,
    pub usage: Usage,
    /// `None` where no line says how long it took, as in older files.
    pub took: Option<Duration>,
}

impl Used {
    fn add(&mut self, failed: bool, usage: Option<Usage>, took_ms: Option<u64>) {
        self.times += 1;
        self.failed += usize::from(failed);
        self.usage += usage.unwrap_or_default();
        if let Some(ms) = took_ms {
            *self.took.get_or_insert_default() += Duration::from_millis(ms);
        }
    }
}

/// The figures of the session in `file` and of its subagents; `None` when it has no file yet.
pub fn read(file: &Path) -> std::io::Result<Option<Stats>> {
    let Some(text) = io::fs::read_string(file)? else {
        return Ok(None);
    };
    let mut stats = Stats::default();
    // A subagent that was gone on with is named by each of its calls.
    let mut seen = HashSet::from([file.to_path_buf()]);
    let mut texts = vec![text];
    while let Some(text) = texts.pop() {
        let entries = text.lines().filter_map(|l| serde_json::from_str(l).ok());
        for entry in entries {
            match entry {
                Entry::Message {
                    message: Message::Assistant(reply),
                    took_ms,
                    ..
                } => {
                    let failed = reply.finish == Finish::Error;
                    let model = stats.models.entry(reply.model).or_default();
                    model.add(failed, reply.usage, took_ms);
                }
                Entry::Message {
                    message: Message::Tool(result),
                    took_ms,
                    ..
                } => {
                    if let Some(child) = subagent(&result).filter(|c| !seen.contains(c)) {
                        match io::fs::read_string(&child) {
                            Ok(Some(text)) => {
                                seen.insert(child);
                                texts.push(text);
                            }
                            _ => {
                                let gone = stats.models.entry(String::new()).or_default();
                                gone.add(false, result.usage, None);
                            }
                        }
                    }
                    let tool = stats.tools.entry(result.name).or_default();
                    tool.add(result.is_error, None, took_ms);
                }
                Entry::Compaction { summary, .. } => {
                    let model = stats.models.entry(summary.model).or_default();
                    model.add(false, summary.usage, summary.took_ms);
                }
                _ => {}
            }
        }
    }
    Ok(Some(stats))
}

/// The session file of the subagent that `result` came from.
fn subagent(result: &ToolResult) -> Option<PathBuf> {
    result.usage?;
    let file = result.details.as_ref()?.get("session")?.as_str()?;
    Some(file.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::fs::Access;

    const V1: &str = include_str!("../../tests/fixtures/session/v1.jsonl");

    fn reply(model: &str, cost: u64) -> String {
        format!(
            r#"{{"type":"message","id":"r","ts":"2026-10-16T10:00:00Z","took_ms":1500,"message":{{"role":"assistant","parts":[],"model":"{model}","finish":"done","usage":{{"input":10,"output":1,"cost_micros":{cost}}}}}}}"#
        )
    }

    fn task(session: &Path, cost: u64) -> String {
        let session = serde_json::to_string(session).unwrap();
        format!(
            r#"{{"type":"message","id":"t","ts":"2026-10-16T10:00:00Z","message":{{"role":"tool","call_id":"c","name":"task","content":"","details":{{"session":{session}}},"usage":{{"input":1,"output":1,"cost_micros":{cost}}}}}}}"#
        )
    }

    #[test]
    fn it_counts_what_was_taken_back_summaries_and_each_subagent_once() {
        let dir = tempfile::tempdir().unwrap();
        let (file, child) = (dir.path().join("a.jsonl"), dir.path().join("b.jsonl"));
        assert!(read(&file).unwrap().is_none());

        let rewind = r#"{"type":"rewind","ts":"2026-10-16T10:00:00Z","to":null,"from":"r"}"#;
        let summary = r#"{"type":"compaction","ts":"2026-10-16T10:00:00Z","head":"r","kept":"r","summary":"s","model":"big","usage":{"input":5,"output":1,"cost_micros":7},"took_ms":500}"#;
        let gone = task(&dir.path().join("gone.jsonl"), 40);
        let lines = [
            reply("big", 100),
            rewind.into(),
            reply("big", 100),
            summary.into(),
            task(&child, 3),
            task(&child, 3),
            gone,
            "from a newer build".into(),
        ];
        let write = |path: &Path, text: &str| {
            io::fs::write_atomic(path, text.as_bytes(), Access::Private).unwrap();
        };
        write(&file, &lines.join("\n"));
        write(&child, &[reply("small", 3), reply("small", 3)].join("\n"));

        let stats = read(&file).unwrap().unwrap();
        let big = stats.models["big"];
        assert_eq!((big.times, big.usage.cost_micros), (3, 207));
        assert_eq!(big.took, Some(Duration::from_millis(3500)));
        let small = stats.models["small"];
        assert_eq!((small.times, small.usage.cost_micros), (2, 6));
        assert_eq!(stats.models[""].usage.cost_micros, 40);
        assert_eq!(stats.tools["task"].times, 3);
        assert!(stats.tools["task"].took.is_none());
    }

    #[test]
    fn an_older_file_has_figures_without_times() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("v1.jsonl");
        io::fs::write_atomic(&file, V1.as_bytes(), Access::Private).unwrap();
        let stats = read(&file).unwrap().unwrap();
        let model = stats.models["crow-2"];
        assert_eq!(model.usage.cost_micros, 4840);
        assert_eq!((model.times, model.failed), (2, 1));
        assert!(model.took.is_none());
    }
}
