//! Summarising earlier turns so the conversation keeps within the model's window: everything but a
//! recent tail (`compaction.keep_tokens`) becomes a summary the model writes itself
//! (data/prompts/compact.md), sent ahead of the tail from then on.

use crate::agent::{RunCtx, context, model_text};
use crate::api::chat::Turn;
use crate::config::limits;
use tokio_util::sync::CancellationToken;

use crate::api::error::headline;
use crate::conversation::error::ErrorInfo;
use crate::conversation::message::{Message, Part, Usage};
use crate::data;
use crate::live::event::{AgentEvent, Ended, Outcome};
use crate::live::state::Shared;
use crate::session::entry::Summary;
use crate::session::transcript::Transcript;
use crate::text::template::fill;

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
    shared
        .budget
        .begin(transcript.spent_micros(), &cx.app.settings.budget);
    let cancel = shared.begin_run();
    let outcome = match compact(cx, transcript, shared, &cancel, focus, why).await {
        Ok(_) => Outcome::Done,
        Err(_) if shared.budget.blocked() => Outcome::BudgetLimit,
        Err(_) => Outcome::Failed,
    };
    let ended = Ended {
        outcome,
        turns: shared.budget.counts().turns as u32,
    };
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
    let ratio = shared
        .bytes_per_token()
        .unwrap_or(limits::get().compaction.bytes_per_token.value as f64);
    let next = cx.picked(transcript, shared);
    let fixed = cx.system.len() + cx.tools.wire_bytes_for(shared.mode());
    let (_, tail) = context::budgets(next.model, fixed, ratio);
    let cx = cx.route(transcript, shared, true);
    let Some(cut) = cut(&transcript.messages, from, ratio, tail) else {
        (cx.emit)(AgentEvent::CompactionEnd {
            summarised: 0,
            kept: transcript.messages.len() - from,
            usage: None,
            error: None,
        });
        return Ok(false);
    };
    let (done, usage) = summarise(
        &cx,
        transcript,
        shared,
        cancel,
        &transcript.messages[from..cut],
        focus,
    )
    .await;
    let error = match done {
        Ok(text) => {
            let summary = Summary {
                summary: text,
                auto: why.auto,
                overflow: why.overflow,
                model: cx.model.id.clone(),
                usage,
            };
            if let Err(unsaved) = transcript.compact(cut, summary) {
                (cx.emit)(AgentEvent::Unsaved {
                    path: unsaved.path.display().to_string(),
                    error: unsaved.error,
                });
            }
            // The mode's instructions may be among what was summarised.
            shared.forget_reminded();
            None
        }
        Err(error) => {
            if let Some(usage) = usage
                && let Err(unsaved) = transcript.failed_summary(usage)
            {
                (cx.emit)(AgentEvent::Unsaved {
                    path: unsaved.path.display().to_string(),
                    error: unsaved.error,
                });
            }
            Some(error)
        }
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
) -> (Result<String, String>, Option<Usage>) {
    let (previous, _) = transcript.context();
    let mut messages = context::build_for_summary(previous, older);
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
    let tools = cx.tools.wire_for(shared.mode());
    let turn = Turn {
        model: cx.model,
        effort: cx.effort,
        system: cx.system,
        messages: &messages,
        tools: tools.as_slice(),
        tool_choice: Some("none"),
    };
    let Some(reply) = cx.request(shared, &turn, cancel).await else {
        return (Err(crate::live::budget::refused().to_owned()), None);
    };
    if let Some(error) = &reply.error {
        return (Err(headline(error)), reply.usage);
    }
    let text = Part::text_of(&reply.parts);
    if text.trim().is_empty() {
        let empty = ErrorInfo::local("summary_empty", "the reply held no text");
        return (Err(headline(&empty)), reply.usage);
    }
    (Ok(text), reply.usage)
}

/// Where the word-for-word tail starts: the latest prompt or reply from which the messages to
/// the end reach `compaction.keep_tokens`, so a call is never kept without its result. `None`
/// when everything since `from` fits. `bytes_per_token` is the limit's, or what the last reply's
/// usage measured.
fn cut(messages: &[Message], from: usize, bytes_per_token: f64, tail: usize) -> Option<usize> {
    let budget = (tail as f64 * bytes_per_token) as usize;
    let mut bytes = 0;
    for i in (from..messages.len()).rev() {
        bytes += super::run::message_bytes(&messages[i]);
        if bytes >= budget && !matches!(messages[i], Message::Tool(_)) {
            return (i > from).then_some(i);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::message::{Assistant, Finish, ToolResult};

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

    #[test]
    fn the_tail_starts_at_a_prompt_or_reply_once_it_holds_enough() {
        let small = Message::user_text("hi");
        let ratio = limits::get().compaction.bytes_per_token.value as f64;
        let tail = limits::get().compaction.keep_tokens.value;
        // Everything fits: nothing to summarise.
        assert_eq!(cut(&[small.clone(), small.clone()], 0, ratio, tail), None);
        // The last two are a reply and its big tool result: the tail starts at the reply.
        let messages = [big("user"), big("assistant"), big("assistant"), big("tool")];
        assert_eq!(cut(&messages, 0, ratio, tail), Some(2));
        // Not before what an earlier summary already covers.
        assert_eq!(cut(&messages, 2, ratio, tail), None);
        // A calibrated ratio moves where the tail starts.
        let last_two = crate::agent::run::message_bytes(&messages[3])
            + crate::agent::run::message_bytes(&messages[2]);
        let mid = (last_two + 1) as f64 / limits::get().compaction.keep_tokens.value as f64;
        assert_eq!(cut(&messages, 0, mid, tail), Some(1));
    }
}
