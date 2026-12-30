//! What the model is sent: a summary of earlier turns, if there is one, then the transcript, with
//! interrupted turns repaired so the request is one crowbot's vendors accept (every tool call
//! answered, no half-written calls).

mod reads;

use std::collections::HashSet;

use crate::agent::model_text;
use crate::api::models::Model;
use crate::config::limits;
use crate::conversation::message::{Assistant, Finish, Message, Part, ToolCall, ToolResult};
use crate::text::template::fill;

/// Tool bytes and tail tokens share the window left after reserving the reply and request prefix.
pub(crate) fn budgets(model: &Model, fixed_bytes: usize, ratio: f64) -> (usize, usize) {
    let limits = limits::get();
    let context = &limits.context;
    let ratio = if ratio.is_finite() && ratio > 0.0 {
        ratio
    } else {
        limits.compaction.bytes_per_token.value as f64
    };
    let input = model.context_window.saturating_sub(model.max_output_tokens);
    let available = (input as f64 - fixed_bytes as f64 / ratio).max(0.0);
    let tools = (available * ratio * context.tool_window_pct.value as f64 / 100.0) as usize;
    let tail = (available * context.tail_window_pct.value as f64 / 100.0) as usize;
    (
        tools.min(context.tool_results_budget_bytes.value),
        tail.min(limits.compaction.keep_tokens.value),
    )
}

/// A summary or a tight byte budget can hide the last task list. Never replay its tool call.
pub(super) fn for_request(
    transcript: &crate::session::transcript::Transcript,
    model: &Model,
    fixed_bytes: usize,
    ratio: f64,
) -> Vec<Message> {
    let (summary, tail) = transcript.context();
    let (tool_bytes, _) = budgets(model, fixed_bytes, ratio);
    let mut messages = build_with(summary, tail, Some(tool_bytes));
    if let Some(tasks) = transcript.open_tasks()
        && !messages.iter().rev().any(|m| matches!(m, Message::Tool(r) if r.name == "todowrite" && !r.is_error && r.content == tasks))
        && let Some(Message::User { parts }) = messages.iter_mut().find(|m| matches!(m, Message::User { .. }))
    {
        let tasks = crate::text::shorten::bytes(tasks, limits::get().context.relevant_bytes.value);
        let text = fill(&model_text::get().saved_tasks, &[("tasks", &tasks)]);
        parts.insert(usize::from(summary.is_some()), Part::Reminder { text });
    }
    messages
}

pub fn build(summary: Option<&str>, messages: &[Message]) -> Vec<Message> {
    build_with(
        summary,
        messages,
        Some(limits::get().context.tool_results_budget_bytes.value),
    )
}

/// For the summariser: the older turns being condensed need their tool results whole, not stubbed.
pub fn build_for_summary(summary: Option<&str>, messages: &[Message]) -> Vec<Message> {
    build_with(summary, messages, None)
}

fn build_with(
    summary: Option<&str>,
    messages: &[Message],
    tool_bytes: Option<usize>,
) -> Vec<Message> {
    let mut out = repaired(messages, tool_bytes);
    if let Some(summary) = summary {
        lead_with(&mut out, summary);
    }
    out
}

/// Repair fixes positions and call associations first. Borrow bodies until both budgets have
/// been applied; display details (often another copy of the output) never go on the wire.
struct Slot<'a> {
    index: usize,
    turn: usize,
    result: &'a ToolResult,
    arguments: Option<&'a str>,
}

fn fill_tools(out: &mut [Message], slots: &[Slot<'_>], last_turn: usize, budget: usize) {
    let limits = &limits::get().context;
    let keep = limits.keep_tool_turns.value;
    let min_bytes = limits.mask_min_bytes.value;
    let mut extra = limits.relevant_bytes.value;
    let prompt = out
        .iter()
        .rev()
        .find_map(|message| {
            let Message::User { parts } = message else {
                return None;
            };
            let text = Part::text_of(parts);
            (!text.trim().is_empty()).then(|| text.replace('\\', "/"))
        })
        .unwrap_or_default();
    // Only synthetic replies already have content.
    let mut total: usize = out
        .iter()
        .filter_map(|m| match m {
            Message::Tool(r) => Some(r.content.len()),
            _ => None,
        })
        .sum();
    let mut attempts = HashSet::new();
    let mut outputs = HashSet::new();
    let mut have_todos = false;
    let mut full = Vec::new();
    for slot in slots.iter().rev() {
        let r = slot.result;
        let age = last_turn - slot.turn;
        let len = r.content.len();
        let recent = age == 0 || age < keep;
        // A short success also supersedes an earlier failure or task list. Errors get just
        // one extra recent window, and only the latest attempt at the same operation counts.
        let operation = slot.arguments.map(|args| (r.name.as_str(), args));
        let latest =
            age < keep.saturating_mul(2) && operation.is_some_and(|op| attempts.insert(op));
        let todos = !r.is_error && r.name == "todowrite" && !have_todos;
        have_todos |= todos;
        let needs_extra = !recent && len > min_bytes;
        let relevant = needs_extra
            && len <= extra
            && match (r.is_error, slot.arguments) {
                (true, _) => latest,
                (false, _) if todos => true,
                (false, Some(args)) if !prompt.is_empty() => mentions_path(&prompt, args),
                _ => false,
            };
        // A protected repeat stays, but can stand in for older copies. Compare both
        // operation and output in full, not just the file or a digest.
        let duplicate = (recent || relevant)
            && !r.is_error
            && len > min_bytes
            && len <= extra
            && operation.is_some_and(|op| !outputs.insert((op, r.content.as_str())));
        if needs_extra && (!relevant || duplicate) {
            total += stub(out, slot);
            continue;
        }
        if needs_extra {
            extra -= len;
        }
        total += len;
        full.push(slot);
    }
    // Relevance cannot displace recent evidence. Count the actual stub sizes, and only
    // exceed the budget if there is nothing left but short results, stubs and the newest turn.
    let mut reads = reads::Reads::default();
    for slot in full.into_iter().rev() {
        let len = slot.result.content.len();
        if total > budget && slot.turn != last_turn && len > min_bytes {
            total = total - len + stub(out, slot);
        } else if let Message::Tool(r) = &mut out[slot.index] {
            // Only retained, verbatim reads can be bases; no subsequent pass can evict one.
            r.content = reads
                .delta(slot)
                .unwrap_or_else(|| slot.result.content.clone());
            total -= len - r.content.len();
        }
    }
}

fn mentions_path(prompt: &str, arguments: &str) -> bool {
    let Ok(args) = serde_json::from_str::<serde_json::Value>(arguments) else {
        return false;
    };
    let Some(path) = args.get("path") else {
        return false;
    };
    let paths = path
        .as_array()
        .map_or(std::slice::from_ref(path), Vec::as_slice);
    paths.iter().any(|item| {
        let Some(path) = item.get("path").unwrap_or(item).as_str() else {
            return false;
        };
        let path = path.replace('\\', "/");
        let path = path.strip_prefix("./").unwrap_or(&path);
        if path.is_empty() || matches!(path, "." | ".." | "/") {
            return false;
        }
        let boundary = |c: char| !c.is_alphanumeric() && !matches!(c, '_' | '-' | '.' | '/');
        prompt.match_indices(path).any(|(i, _)| {
            let before = prompt[..i].strip_suffix("./").unwrap_or(&prompt[..i]);
            let after = &prompt[i + path.len()..];
            before.chars().next_back().is_none_or(boundary)
                && (after.chars().next().is_none_or(boundary)
                    || after
                        .strip_prefix('.')
                        .is_some_and(|rest| rest.chars().next().is_none_or(char::is_whitespace)))
        })
    })
}

fn stub(out: &mut [Message], slot: &Slot<'_>) -> usize {
    let Message::Tool(result) = &mut out[slot.index] else {
        unreachable!()
    };
    let lines = slot.result.content.lines().count();
    let bytes = slot.result.content.len();
    result.content = fill(
        &model_text::get().tool_result_masked,
        &[
            ("name", &result.name),
            ("lines", &lines.to_string()),
            ("bytes", &bytes.to_string()),
        ],
    );
    result.content.len()
}

/// The summary goes first, as context crowbot adds, so the system prompt never changes: in front
/// of the first prompt, or as a message of its own when the kept turns open with a reply.
fn lead_with(out: &mut Vec<Message>, summary: &str) {
    let text = fill(&model_text::get().compacted, &[("summary", summary.trim())]);
    let reminder = Part::Reminder { text };
    match out.first_mut() {
        Some(Message::User { parts }) => parts.insert(0, reminder),
        _ => out.insert(
            0,
            Message::User {
                parts: vec![reminder],
            },
        ),
    }
}

fn repaired(messages: &[Message], tool_bytes: Option<usize>) -> Vec<Message> {
    let mut out = Vec::with_capacity(messages.len());
    let mut slots = Vec::new();
    let mut turn = 0;
    // Calls from the latest assistant turn still waiting for a result.
    let mut open: Vec<&ToolCall> = Vec::new();
    // Calls from cut-off turns: dropped, so their results must go too.
    let mut dropped = HashSet::new();

    for message in messages {
        match message {
            Message::Assistant(a) if matches!(a.finish, Finish::Error | Finish::Aborted) => {
                answer_open(&mut out, &mut open);
                dropped.extend(a.tool_calls().map(|c| c.id.as_str()));
                if let Some(kept) = completed_text(a) {
                    out.push(Message::Assistant(kept));
                }
            }
            Message::Assistant(a) => {
                answer_open(&mut out, &mut open);
                open.extend(a.tool_calls());
                if !open.is_empty() {
                    turn += 1;
                }
                out.push(Message::Assistant(whole_arguments(a)));
            }
            Message::Tool(result) => {
                if dropped.contains(result.call_id.as_str()) {
                    continue;
                }
                let call = open
                    .iter()
                    .position(|c| c.id == result.call_id)
                    .map(|i| open.remove(i));
                if tool_bytes.is_none() {
                    out.push(message.clone());
                    continue;
                }
                slots.push(Slot {
                    index: out.len(),
                    turn,
                    result,
                    arguments: call
                        .filter(|c| c.name == result.name)
                        .map(|c| c.arguments.as_str()),
                });
                out.push(Message::Tool(ToolResult {
                    call_id: result.call_id.clone(),
                    name: result.name.clone(),
                    content: String::new(),
                    is_error: result.is_error,
                    details: None,
                    asks: Vec::new(),
                    refused: None,
                    usage: None,
                }));
            }
            Message::User { .. } => {
                answer_open(&mut out, &mut open);
                out.push(message.clone());
            }
        }
    }
    answer_open(&mut out, &mut open);
    if let Some(budget) = tool_bytes
        && !slots.is_empty()
    {
        fill_tools(&mut out, &slots, turn, budget);
    }
    out
}

fn answer_open(out: &mut Vec<Message>, open: &mut Vec<&ToolCall>) {
    for call in open.drain(..) {
        out.push(Message::Tool(ToolResult {
            call_id: call.id.clone(),
            name: call.name.clone(),
            content: model_text::get().no_result.clone(),
            is_error: true,
            details: None,
            asks: Vec::new(),
            refused: None,
            usage: None,
        }));
    }
}

/// A reply cut at the output limit may end in half-written JSON. That call never ran (its result
/// says so); it is replayed as `{}` so vendors accept the history.
fn whole_arguments(a: &Assistant) -> Assistant {
    let mut a = a.clone();
    for part in &mut a.parts {
        if let Part::ToolCall(call) = part
            && serde_json::from_str::<serde_json::Value>(&call.arguments).is_err()
        {
            call.arguments = "{}".into();
        }
    }
    a
}

/// A cut-off turn keeps only its finished prose; a partial call or trace is not worth replaying.
fn completed_text(a: &Assistant) -> Option<Assistant> {
    let parts: Vec<Part> = a
        .parts
        .iter()
        .filter(|p| matches!(p, Part::Text { text } if !text.trim().is_empty()))
        .cloned()
        .collect();
    (!parts.is_empty()).then(|| Assistant {
        parts,
        finish: Finish::Done,
        ..a.clone()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assistant(finish: Finish, parts: Vec<Part>) -> Message {
        Message::Assistant(Assistant::stub(finish, parts))
    }

    fn call(id: &str) -> Part {
        Part::ToolCall(ToolCall {
            id: id.into(),
            name: "read".into(),
            arguments: "{}".into(),
        })
    }

    fn result(id: &str) -> Message {
        result_text(id, "ok")
    }

    fn roles(messages: &[Message]) -> Vec<String> {
        messages
            .iter()
            .map(|m| match m {
                Message::User { .. } => "user".into(),
                Message::Assistant(_) => "assistant".into(),
                Message::Tool(r) => format!("tool:{}:{}", r.call_id, r.content),
            })
            .collect()
    }

    #[test]
    fn a_call_cut_off_mid_json_is_replayed_with_empty_arguments() {
        let cut = Part::ToolCall(ToolCall {
            id: "a".into(),
            name: "write".into(),
            arguments: r#"{"path": "x.txt", "content": "half"#.into(),
        });
        let out = build(
            None,
            &[
                Message::user_text("go"),
                assistant(Finish::Length, vec![call("b"), cut]),
            ],
        );
        let Message::Assistant(a) = &out[1] else {
            panic!("{out:?}");
        };
        let args: Vec<&str> = a.tool_calls().map(|c| c.arguments.as_str()).collect();
        assert_eq!(args, ["{}", "{}"]);
    }

    #[test]
    fn unanswered_calls_get_a_synthetic_result_before_the_next_turn() {
        let out = build(
            None,
            &[
                Message::user_text("go"),
                assistant(Finish::ToolCalls, vec![call("a"), call("b")]),
                result("a"),
                Message::user_text("next"),
            ],
        );
        let no_result = &model_text::get().no_result;
        assert_eq!(
            roles(&out),
            vec![
                "user".to_owned(),
                "assistant".into(),
                "tool:a:ok".into(),
                format!("tool:b:{no_result}"),
                "user".into(),
            ]
        );
    }

    #[test]
    fn cut_off_turns_keep_only_their_text() {
        let out = build(
            None,
            &[
                Message::user_text("go"),
                assistant(
                    Finish::Aborted,
                    vec![
                        Part::Reasoning { text: "hm".into() },
                        Part::Text {
                            text: "partial".into(),
                        },
                        call("x"),
                    ],
                ),
                result("x"),
                assistant(Finish::Error, vec![]),
            ],
        );
        assert_eq!(roles(&out), vec!["user", "assistant"]);
        let Message::Assistant(kept) = &out[1] else {
            unreachable!()
        };
        assert_eq!(
            kept.parts,
            vec![Part::Text {
                text: "partial".into()
            }]
        );
    }

    #[test]
    fn a_summary_leads_the_first_prompt_or_comes_on_its_own() {
        let prompt = Message::User {
            parts: vec![Part::Text {
                text: "next".into(),
            }],
        };
        let out = build(Some("they fixed the parser"), std::slice::from_ref(&prompt));
        let Message::User { parts } = &out[0] else {
            panic!("a prompt first");
        };
        assert!(
            matches!(&parts[0], Part::Reminder { text } if text.contains("they fixed the parser"))
        );
        assert_eq!(out.len(), 1);

        let reply = assistant(Finish::Done, vec![Part::Text { text: "ok".into() }]);
        let out = build(Some("earlier"), &[reply, prompt]);
        assert_eq!(out.len(), 3);
        assert!(
            matches!(&out[0], Message::User { parts } if matches!(&parts[0], Part::Reminder { .. }))
        );
    }

    fn result_text(id: &str, content: &str) -> Message {
        Message::Tool(ToolResult {
            call_id: id.into(),
            name: "read".into(),
            content: content.into(),
            is_error: false,
            details: None,
            asks: Vec::new(),
            refused: None,
            usage: None,
        })
    }

    fn turn(id: &str, name: &str, args: &str, content: &str, is_error: bool) -> [Message; 2] {
        let call = Part::ToolCall(ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: args.into(),
        });
        let Message::Tool(mut r) = result_text(id, content) else {
            unreachable!()
        };
        r.name = name.into();
        r.is_error = is_error;
        [assistant(Finish::ToolCalls, vec![call]), Message::Tool(r)]
    }

    fn tool<'a>(messages: &'a [Message], id: &str) -> &'a ToolResult {
        messages
            .iter()
            .find_map(|m| match m {
                Message::Tool(r) if r.call_id == id => Some(r),
                _ => None,
            })
            .unwrap()
    }

    #[test]
    fn budgets_reserve_output_and_fixed_input_and_cap_large_windows() {
        let mut model = crate::testing::model(false);
        model.context_window = 12_000;
        model.max_output_tokens = 2_000;
        assert_eq!(budgets(&model, 4_000, 4.0), (9_000, 1_800));
        assert_eq!(budgets(&model, 4_000, 2.0), (4_000, 1_600));
        assert_eq!(budgets(&model, 40_001, 4.0), (0, 0));
        model.context_window = 1_000;
        assert_eq!(budgets(&model, 0, 4.0), (0, 0));
        model.context_window = 1_000_000;
        let limits = limits::get();
        assert_eq!(
            budgets(&model, 4_000, 4.0),
            (
                limits.context.tool_results_budget_bytes.value,
                limits.compaction.keep_tokens.value,
            )
        );
    }

    #[test]
    fn a_tight_request_restores_open_tasks_without_replaying_the_call() {
        let root = tempfile::tempdir().unwrap();
        let paths = crate::config::paths::Paths::at(root.path().join("home"), root.path().into());
        let mut transcript = crate::session::transcript::Transcript::create(&paths);
        let tasks = "pending task ".repeat(80);
        let mut todo = turn("a", "todowrite", "{}", &tasks, false);
        let Message::Tool(r) = &mut todo[1] else {
            unreachable!()
        };
        r.details = Some(serde_json::json!({"todos":[{"status":"pending"}]}));
        let newest = "x".repeat(1_000);
        transcript.messages.push(Message::user_text("go"));
        transcript.messages.extend(todo);
        transcript
            .messages
            .extend(turn("b", "bash", "{}", &newest, false));
        let model = crate::testing::model(false);
        let out = for_request(&transcript, &model, 400_000, 4.0);
        assert_eq!(out.len(), transcript.messages.len());
        assert!(tool(&out, "a").content.contains("omitted"));
        assert!(
            matches!(&out[0], Message::User { parts } if matches!(&parts[0], Part::Reminder { text } if text.contains(&tasks)))
        );
        assert_eq!(tool(&out, "b").content, newest);
        let roomy = for_request(&transcript, &model, 0, 4.0);
        assert_eq!(tool(&roomy, "a").content, tasks);
        assert_eq!(roomy[0], transcript.messages[0]);
    }

    fn numbered(lines: &[&str]) -> String {
        lines
            .iter()
            .enumerate()
            .map(|(i, line)| format!("{:>6}\t{line}", i + 1))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn changes_and_repeats_refer_to_the_retained_full_read_not_a_delta() {
        let args = r#"{"path":"a.rs"}"#;
        let suffix = "stable 🐦".repeat(60);
        let first = numbered(&["alpha", "old", &suffix]);
        let changed = numbered(&["alpha", "new\t{removed}", "", &suffix]);
        let deleted = numbered(&["alpha", &suffix]);
        let mut messages = vec![Message::user_text("compare a.rs")];
        messages.extend(turn("base", "read", args, &first, false));
        messages.extend(turn("two", "read", args, &changed, false));
        messages.extend(turn("three", "read", args, &deleted, false));
        let Message::Tool(r) = &mut messages[2] else {
            unreachable!()
        };
        r.details = Some(serde_json::json!({"lines":[1,3],"total":3}));
        let out = build(None, &messages);
        assert_eq!(tool(&out, "base").content, first);
        let delta = &tool(&out, "two").content;
        assert!(delta.len() < changed.len() && delta.contains("call \"base\""));
        assert!(delta.contains("first 1 and last 1"));
        assert!(delta.ends_with("\n     2\tnew\t{removed}\n     3\t"));
        let delta = &tool(&out, "three").content;
        assert!(delta.contains("call \"base\"") && delta.contains("removed: 1, added below: 0"));
        assert_eq!(build_for_summary(None, &messages), messages);
        let same = [
            turn("a", "read", args, &first, false),
            turn("b", "read", args, &first, false),
        ]
        .concat();
        let out = build(None, &same);
        assert_eq!(tool(&out, "a").content, first);
        assert!(tool(&out, "b").content.contains("unchanged"));
    }

    #[test]
    fn stubs_other_paths_batches_errors_and_partial_reads_are_not_bases() {
        let args = r#"{"path":"a.rs"}"#;
        let body = numbered(&[&"z".repeat(900), "tail"]);
        let latest = turn("b", "read", args, &body, false);
        let mut partial = turn("a", "read", args, &body, false);
        let Message::Tool(r) = &mut partial[1] else {
            unreachable!()
        };
        r.details = Some(serde_json::json!({"lines":[1,2],"total":3}));
        for prior in [
            partial,
            turn("a", "read", r#"{"path":"A.rs"}"#, &body, false),
            turn("a", "read", r#"{"path":["a.rs","b.rs"]}"#, &body, false),
            turn("a", "read", args, &body, true),
            turn("a", "bash", args, &body, false),
        ] {
            let out = build(None, &[prior, latest.clone()].concat());
            assert_eq!(tool(&out, "b").content, body);
        }
        let messages = [turn("a", "read", args, &body, false), latest].concat();
        let out = build_with(None, &messages, Some(body.len()));
        assert!(tool(&out, "a").content.contains("omitted"));
        assert_eq!(tool(&out, "b").content, body);
        let out = build(Some("a.rs was read"), &messages[2..]);
        assert_eq!(tool(&out, "b").content, body);
    }

    #[test]
    fn only_paths_in_the_latest_user_text_revive_old_reads() {
        let big = "x".repeat(limits::get().context.mask_min_bytes.value + 1);
        let mut messages = vec![Message::user_text("read main.rs")];
        messages.extend(turn("a", "read", r#"{"path":"main.rs"}"#, &big, false));
        messages.extend(turn(
            "b",
            "read",
            r#"{"path":["x",{"path":"src/main.rs","offset":2}]}"#,
            &big,
            false,
        ));
        messages.extend(turn("c", "read", r#"{"path":"src/lib.rs"}"#, &big, false));
        messages.extend(turn("d", "read", "{}", "ok", false));
        messages.extend(turn("e", "read", "{}", "ok", false));
        messages.push(Message::user_text(
            r"compare `./src\main.rs` to src/lib.rs.bak",
        ));
        messages.push(Message::User {
            parts: vec![Part::Reminder {
                text: "main.rs".into(),
            }],
        });
        let out = build(Some("src/lib.rs"), &messages);
        assert!(tool(&out, "a").content.contains("omitted"));
        assert_eq!(tool(&out, "b").content, big);
        assert!(tool(&out, "c").content.contains("omitted"));
    }

    #[test]
    fn only_the_latest_successful_todo_list_survives() {
        let big = "x".repeat(limits::get().context.mask_min_bytes.value + 1);
        let mut messages = Vec::new();
        messages.extend(turn("a", "todowrite", "{}", &big, false));
        messages.extend(turn("b", "todowrite", "{}", &format!("{big}!"), false));
        messages.extend(turn("c", "todowrite", "{}", "failed", true));
        messages.extend(turn("d", "read", "{}", "ok", false));
        let out = build(None, &messages);
        assert!(tool(&out, "a").content.contains("omitted"));
        assert_eq!(tool(&out, "b").content, format!("{big}!"));
        messages.extend(turn("e", "todowrite", "{}", "done", false));
        assert!(
            tool(&build(None, &messages), "b")
                .content
                .contains("omitted")
        );
    }

    #[test]
    fn errors_expire_or_are_superseded_even_by_a_short_retry() {
        let big = "x".repeat(limits::get().context.mask_min_bytes.value + 1);
        let args = r#"{"command":"check"}"#;
        let mut messages = Vec::new();
        messages.extend(turn("a", "bash", r#"{"command":"old"}"#, &big, true));
        messages.extend(turn("b", "bash", args, &big, true));
        messages.extend(turn("c", "bash", r#"{"command":"test"}"#, &big, true));
        messages.extend(turn("d", "bash", args, "ok", false));
        messages.extend(turn("e", "read", "{}", "ok", false));
        let out = build(None, &messages);
        assert!(tool(&out, "a").content.contains("omitted"));
        assert!(tool(&out, "b").content.contains("omitted"));
        assert!(tool(&out, "c").is_error);
        assert_eq!(tool(&out, "c").content, big);
    }

    #[test]
    fn repeated_successes_need_identical_arguments_and_body_and_never_change_the_summary() {
        let big = "x".repeat(limits::get().context.mask_min_bytes.value + 1);
        let args = r#"{"path":"a.rs"}"#;
        let mut messages = vec![Message::user_text("compare a.rs and b.rs.")];
        messages.extend(turn("a", "read", args, &big, false));
        messages.extend(turn("b", "read", r#"{"path":"b.rs"}"#, &big, false));
        messages.extend(turn("c", "read", args, &format!("{big}!"), false));
        messages.extend(turn("d", "read", args, &big, false));
        messages.extend(turn("e", "read", "{}", "ok", false));
        messages.extend(turn("f", "read", "{}", "ok", false));
        let Message::Tool(first) = &mut messages[2] else {
            unreachable!()
        };
        first.details = Some(serde_json::json!({"diff": big}));
        let original = messages.clone();
        let out = build(None, &messages);
        assert_eq!(out.len(), messages.len());
        assert!(tool(&out, "a").content.contains("omitted"));
        assert!(tool(&out, "a").details.is_none());
        assert_eq!(tool(&out, "b").content, big);
        assert_eq!(tool(&out, "c").content, format!("{big}!"));
        assert_eq!(tool(&out, "d").content, big);
        assert_eq!(messages, original);
        assert_eq!(build_for_summary(None, &messages), original);
    }

    #[test]
    fn relevant_bytes_are_newest_first_and_do_not_extend_the_overall_budget() {
        let limits = &limits::get().context;
        let big = "x".repeat(limits.relevant_bytes.value / 2 + 1);
        let mut messages = vec![Message::user_text("compare a.rs and b.rs")];
        messages.extend(turn("a", "read", r#"{"path":"a.rs"}"#, &big, false));
        messages.extend(turn("b", "read", r#"{"path":"b.rs"}"#, &big, false));
        messages.extend(turn("c", "read", "{}", "ok", false));
        messages.extend(turn("d", "read", "{}", "ok", false));
        let out = build(None, &messages);
        assert!(tool(&out, "a").content.contains("omitted"));
        assert_eq!(tool(&out, "b").content, big);
        let newest = "z".repeat(limits.tool_results_budget_bytes.value + 1);
        messages.extend(turn("e", "read", "{}", &newest, false));
        let out = build(None, &messages);
        assert!(tool(&out, "b").content.contains("omitted"));
        assert_eq!(tool(&out, "c").content, "ok");
        assert_eq!(tool(&out, "e").content, newest);
        assert_eq!(build_for_summary(None, &messages), messages);
    }

    #[test]
    fn large_tool_results_older_than_the_recent_turns_are_stubbed() {
        let min = limits::get().context.mask_min_bytes.value;
        let big = "x
"
        .repeat(min / 2 + 10);
        let messages = vec![
            Message::user_text("go"),
            assistant(Finish::ToolCalls, vec![call("a")]),
            result_text("a", &big),
            assistant(Finish::ToolCalls, vec![call("s")]),
            result_text("s", "ok"),
            assistant(Finish::ToolCalls, vec![call("b")]),
            result_text("b", &big),
            assistant(Finish::ToolCalls, vec![call("c")]),
            result_text("c", &big),
        ];
        let out = build(None, &messages);
        let content = |id: &str| tool(&out, id).content.as_str();
        // The last two turns' results stay; the older large one becomes a short stub, and the
        // small one is left alone.
        assert_eq!(content("c"), big);
        assert_eq!(content("b"), big);
        assert_eq!(content("s"), "ok");
        let masked = content("a");
        assert!(
            masked.contains("omitted") && masked.len() < big.len(),
            "{masked}"
        );
        // The transcript itself is never changed by building a request.
        let Message::Tool(original) = &messages[2] else {
            panic!("tool result expected");
        };
        assert_eq!(original.content, big);
    }

    #[test]
    fn a_budget_stubs_older_large_results_within_the_recent_turns() {
        let budget = limits::get().context.tool_results_budget_bytes.value;
        let big = "x".repeat(budget / 2 + 1000);
        let messages = vec![
            Message::user_text("go"),
            assistant(Finish::ToolCalls, vec![call("b1"), call("b2")]),
            result_text("b1", &big),
            result_text("b2", &big),
            assistant(Finish::ToolCalls, vec![call("c1"), call("c2")]),
            result_text("c1", "latest one"),
            result_text("c2", "latest two"),
        ];
        let out = build(None, &messages);
        let content = |id: &str| tool(&out, id).content.as_str();
        assert!(content("b1").contains("omitted"), "{}", content("b1"));
        assert_eq!(content("b2"), big);
        assert_eq!(content("c1"), "latest one");
        assert_eq!(content("c2"), "latest two");
    }
}
