//! Summarising earlier turns so the conversation keeps within the model's window: everything but a
//! recent tail (`compaction.keep_tokens`, `keep_pct`) becomes a summary the model writes itself
//! (data/prompts/compact.md), sent ahead of the tail from then on.

use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::agent::{RunCtx, context, model_text, request};
use crate::api::chat::Turn;
use crate::api::error::headline;
use crate::api::models::Model;
use crate::api::wire::{Replay, WireMessage};
use crate::config::limits;
use crate::conversation::error::ErrorInfo;
use crate::conversation::message::{Finish, Message, Part, Usage};
use crate::data;
use crate::live::event::{AgentEvent, Ended, Outcome};
use crate::live::state::Shared;
use crate::session::entry::Summary;
use crate::session::transcript::Transcript;
use crate::text::template::fill;
use crate::tools::todowrite;

/// Why a summary was made, as the file and the frontends record it.
#[derive(Clone, Copy)]
pub struct Why {
    pub auto: bool,
    pub overflow: bool,
}

/// `/compact`: summarise now, keeping `focus` in mind, as a run of its own.
pub async fn run(
    cx: &RunCtx<'_>,
    transcript: &mut Transcript,
    shared: &Shared,
    focus: Option<&str>,
) -> Ended {
    let why = Why {
        auto: false,
        overflow: false,
    };
    let cancel = shared.interrupted();
    let cx = cx.picked(transcript, shared);
    let outcome = match cx.refresh_tools(&cancel).await {
        true => match compact(&cx, transcript, shared, &cancel, focus, why).await {
            Ok(_) => Outcome::Done,
            Err(_) => Outcome::Failed,
        },
        false => Outcome::Aborted,
    };
    let ended = Ended { outcome, turns: 1 };
    (cx.emit)(AgentEvent::RunEnd(ended));
    ended
}

/// Summarises what precedes the recent tail; `Ok(false)` when it all fits in the tail already.
/// The frontends hear it start and end; `cancel` is the run's interrupt.
pub async fn compact(
    cx: &RunCtx<'_>,
    transcript: &mut Transcript,
    shared: &Shared,
    cancel: &CancellationToken,
    focus: Option<&str>,
    why: Why,
) -> Result<bool, String> {
    (cx.emit)(AgentEvent::CompactionStart {
        auto: why.auto,
        overflow: why.overflow,
    });
    let from = transcript.summarised();
    let Some(cut) = cut(&transcript.messages, from, cx.model) else {
        (cx.emit)(AgentEvent::CompactionEnd {
            summarised: 0,
            kept: transcript.messages.len() - from,
            usage: None,
            error: None,
        });
        return Ok(false);
    };
    let done = summarise(
        cx,
        transcript,
        shared,
        cancel,
        &transcript.messages[from..cut],
        focus,
    )
    .await;
    let (usage, error) = match done {
        Ok((text, usage, took)) => {
            let summary = Summary {
                summary: with_todos(text, &transcript.messages, cut),
                auto: why.auto,
                overflow: why.overflow,
                model: cx.model.id.clone(),
                usage,
                took_ms: Some(took.as_millis() as u64),
            };
            if let Err(unsaved) = transcript.compact(cut, summary) {
                (cx.emit)(AgentEvent::Unsaved {
                    path: unsaved.path.display().to_string(),
                    error: unsaved.error,
                });
            }
            // The mode's instructions may be among what was summarised.
            shared.forget_reminded();
            (usage, None)
        }
        Err(error) => (None, Some(error)),
    };
    (cx.emit)(AgentEvent::CompactionEnd {
        summarised: if error.is_none() { cut - from } else { 0 },
        kept: transcript.messages.len() - cut,
        usage,
        error: error.clone(),
    });
    error.map_or(Ok(true), Err)
}

/// Asks the request's model, with the session's system prompt and tools so the request's prefix
/// is the one it has cached, to summarise `older` after the summary already in force.
async fn summarise(
    cx: &RunCtx<'_>,
    transcript: &Transcript,
    shared: &Shared,
    cancel: &CancellationToken,
    older: &[Message],
    focus: Option<&str>,
) -> Result<(String, Option<Usage>, Duration), String> {
    let (previous, _) = transcript.context();
    let mut messages = context::build(previous, older);
    let focus = focus.map_or_else(String::new, |f| {
        fill(&model_text::get().compact_focus, &[("focus", f)])
    });
    let ask = fill(
        data::raw!("prompts/compact.md").trim_end(),
        &[("focus", &focus)],
    );
    messages.push(Message::User {
        parts: vec![Part::Text { text: ask }],
    });
    let tools = cx.tools.now().wire();
    let (mut spent, mut took) = (None::<Usage>, Duration::ZERO);
    // Some vendors read nothing from their cache once calls are forbidden, so the first request
    // only asks for words; one answered with a call is sent again with calls forbidden.
    for words_only in [false, true] {
        let turn = Turn {
            model: cx.model,
            effort: cx.effort,
            system: cx.system,
            messages: &messages,
            tools: &tools,
            words_only,
        };
        let sent = request::send(cx, shared, &turn, cancel, &mut |_| {}).await;
        let (reply, time) = sent.map_err(|_| {
            let unsent = ErrorInfo::local("summary_unsent", "the request was not sent");
            headline(&unsent)
        })?;
        took += time;
        if let Some(usage) = reply.usage {
            *spent.get_or_insert_default() += usage;
        }
        if let Some(error) = &reply.error {
            return Err(headline(error));
        }
        let text = Part::text_of(&reply.parts);
        let called = reply.finish == Finish::ToolCalls && !words_only;
        if !called && !text.trim().is_empty() {
            return Ok((text, spent, took));
        }
    }
    let empty = ErrorInfo::local("summary_empty", "the reply held no text");
    Err(headline(&empty))
}

/// `summary` with the open todos after it, when the messages kept from `kept` on do not hold the
/// list themselves: the model reads its list nowhere else.
fn with_todos(summary: String, messages: &[Message], kept: usize) -> String {
    let list = messages
        .iter()
        .enumerate()
        .rev()
        .find_map(|(i, m)| match m {
            Message::Tool(r) if r.name == todowrite::NAME => Some((i, r.details.as_ref()?)),
            _ => None,
        });
    match list
        .filter(|(i, _)| *i < kept)
        .map(|(_, d)| todowrite::open(d))
    {
        Some(Some(todos)) => fill(
            &model_text::get().summary_todos,
            &[("summary", summary.trim_end()), ("todos", &todos)],
        ),
        _ => summary,
    }
}

/// Where the word-for-word tail starts: the latest prompt or reply from which the messages to
/// the end, as `model` is sent them, reach `compaction.keep_tokens` or `keep_pct` of its window,
/// so a call is never kept without its result. `None` when everything since `from` fits.
// CEILING: tokens are estimated as bytes / `compaction.bytes_per_token`, with no tokenizer.
fn cut(messages: &[Message], from: usize, model: &Model) -> Option<usize> {
    let limits = &limits::get().compaction;
    let share = model.context_window as usize * limits.keep_pct.value / 100;
    let budget = limits.keep_tokens.value.min(share) * limits.bytes_per_token.value;
    let replay = Replay::to(model);
    let mut bytes = 0;
    for i in (from..messages.len()).rev() {
        let sent = WireMessage::from_message(&messages[i], &replay);
        bytes += serde_json::to_string(&sent).map_or(0, |s| s.len());
        if bytes >= budget && !matches!(messages[i], Message::Tool(_)) {
            return (i > from).then_some(i);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::message::{Assistant, ToolResult};

    fn big(role: &str) -> Message {
        let text = "x".repeat(limits::get().compaction.keep_tokens.value * 2);
        match role {
            "user" => Message::user_text(text),
            "tool" => Message::Tool(ToolResult {
                call_id: "c".into(),
                name: "read".into(),
                content: text,
                is_error: false,
                details: None,
                asks: Vec::new(),
                refused: None,
                usage: None,
            }),
            _ => Message::Assistant(Assistant::stub(Finish::Done, vec![Part::Text { text }])),
        }
    }

    fn windowed(context_window: u64) -> Model {
        Model {
            context_window,
            ..crate::testing::model(false)
        }
    }

    #[test]
    fn the_tail_starts_at_a_prompt_or_reply_once_it_holds_enough() {
        let model = windowed(1_000_000);
        let cut = |messages: &[Message], from| cut(messages, from, &model);
        let small = Message::user_text("hi");
        // Everything fits: nothing to summarise.
        assert_eq!(cut(&[small.clone(), small.clone()], 0), None);
        // The last two are a reply and its big tool result: the tail starts at the reply.
        let messages = [big("user"), big("assistant"), big("assistant"), big("tool")];
        assert_eq!(cut(&messages, 0), Some(2));
        // Not before what an earlier summary already covers.
        assert_eq!(cut(&messages, 2), None);
    }

    #[test]
    fn a_small_window_keeps_a_shorter_tail() {
        let messages = [big("user"), big("assistant"), big("user"), big("assistant")];
        assert_eq!(cut(&messages, 0, &windowed(1_000_000)), Some(2));
        assert_eq!(cut(&messages, 0, &windowed(32_000)), Some(3));
    }

    fn todos(details: serde_json::Value) -> Message {
        let Message::Tool(result) = big("tool") else {
            unreachable!()
        };
        Message::Tool(ToolResult {
            name: todowrite::NAME.into(),
            content: "short".into(),
            details: Some(details),
            ..result
        })
    }

    #[test]
    fn what_a_result_holds_beside_its_words_does_not_fill_the_tail() {
        let noted = todos(serde_json::json!({"x": "x".repeat(1_000_000)}));
        let messages = [big("user"), Message::user_text("hi"), noted];
        assert_eq!(cut(&messages, 0, &windowed(1_000_000)), None);
    }

    #[test]
    fn a_summary_carries_the_open_todos_unless_the_tail_has_the_list() {
        let list = |status: &str| {
            todos(serde_json::json!({"todos": [
                {"content": "parse it", "status": "completed"},
                {"content": "test it", "status": status},
            ]}))
        };
        let hi = Message::user_text("hi");
        let messages = [list("pending"), hi.clone(), list("in_progress"), hi];
        let carried = with_todos("SUMMARY".into(), &messages, 3);
        assert!(carried.starts_with("SUMMARY\n"), "{carried}");
        assert!(carried.ends_with("\n[>] test it"), "{carried}");
        assert_eq!(with_todos("SUMMARY".into(), &messages, 2), "SUMMARY");
        let done = [list("completed"), Message::user_text("hi")];
        assert_eq!(with_todos("SUMMARY".into(), &done, 1), "SUMMARY");
    }
}
