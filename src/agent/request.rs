//! The one way a request goes to a model: within the budget, timed and charged for.

use std::sync::LazyLock;
use std::time::Duration;

use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use crate::agent::RunCtx;
use crate::api::chat::{self, Event, Turn};
use crate::conversation::message::Assistant;
use crate::live::budget::{Span, Standing};
use crate::live::event::{AgentEvent, Outcome};
use crate::live::prompt::{self, Offer, Prompt, Question, Reply};
use crate::live::state::Shared;
use crate::text::template::fill;
use crate::text::units::usd_micros;
use crate::{data, io};

static TEXT: LazyLock<Text> = data::load!("budget.toml");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    header: String,
    question: String,
    more: String,
    stop: String,
    near: String,
    stopped: String,
    what: What,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct What {
    task: String,
    session: String,
}

/// The reply and how long it took, or how the run ends when the request may not go out.
pub async fn send(
    cx: &RunCtx<'_>,
    shared: &Shared,
    turn: &Turn<'_>,
    cancel: &CancellationToken,
    on: &mut (dyn FnMut(Event<'_>) + Send),
) -> Result<(Assistant, Duration), Outcome> {
    within_budget(cx, shared, cancel).await?;
    let asked = io::clock::instant();
    let reply = chat::stream(&cx.app.api, turn, cancel, on).await;
    let cost = reply.usage.map_or(0, |usage| usage.cost_micros);
    shared.budget.charge(cost);
    Ok((reply, asked.elapsed()))
}

/// Waits until no cap is reached, asking the user to go on past one that is.
async fn within_budget(
    cx: &RunCtx<'_>,
    shared: &Shared,
    cancel: &CancellationToken,
) -> Result<(), Outcome> {
    let budget = &shared.budget;
    while budget.reached().is_some() {
        let _asking = tokio::select! {
            asking = budget.asking.lock() => asking,
            () = cancel.cancelled() => return Err(Outcome::Aborted),
        };
        if budget.refused() {
            return Err(Outcome::Budget);
        }
        // Another run may have asked and been told to go on while this one waited.
        let Some(cap) = budget.reached() else {
            continue;
        };
        // No call waits on this prompt, so it names none.
        match prompt::ask(&shared.prompts, cx.emit, "", question(&cap), cancel).await {
            None => return Err(Outcome::Aborted),
            Some(Reply::Answers(answers)) if answers.iter().any(|a| a.picked == [0]) => {
                budget.allow_more(cap.span);
            }
            Some(_) => {
                budget.refuse();
                let note = say(&TEXT.stopped, &cap);
                (cx.emit)(AgentEvent::Budget { note });
                return Err(Outcome::Budget);
            }
        }
    }
    for cap in budget.nearly() {
        let note = say(&TEXT.near, &cap);
        (cx.emit)(AgentEvent::Budget { note });
    }
    Ok(())
}

fn question(cap: &Standing) -> Prompt {
    let offer = |label| Offer {
        label,
        description: None,
    };
    Prompt::Question {
        questions: vec![Question {
            question: say(&TEXT.question, cap),
            header: Some(TEXT.header.clone()),
            options: vec![offer(say(&TEXT.more, cap)), offer(TEXT.stop.clone())],
            multiple: false,
        }],
    }
}

fn say(text: &str, cap: &Standing) -> String {
    let what = match cap.span {
        Span::Task => &TEXT.what.task,
        Span::Session => &TEXT.what.session,
    };
    let vars = [
        ("what", what.as_str()),
        ("spent", &usd_micros(cap.spent)),
        ("allowed", &usd_micros(cap.allowed)),
        ("limit", &usd_micros(cap.limit)),
    ];
    fill(text, &vars)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use serde_json::{Value, json};

    use super::*;
    use crate::agent::testing::{Harness, reply, reply_sized, results, text};
    use crate::live::budget::Meter;
    use crate::live::prompt::Answer;
    use crate::mode;

    /// A scripted reply costs 80 millionths of a dollar.
    fn capped(task_usd: f64) -> Shared {
        let budget = toml::from_str(&format!("task_usd = {task_usd}\nwarn_pct = 50")).unwrap();
        Shared::new(mode::get("auto").unwrap(), Meter::new(&budget))
    }

    fn pick(option: usize) -> Reply {
        Reply::Answers(vec![Answer {
            picked: vec![option],
            text: None,
        }])
    }

    fn notes(events: &[Value]) -> Vec<&str> {
        let notes = events.iter().filter(|e| e["type"] == "budget");
        notes.map(|e| e["note"].as_str().unwrap()).collect()
    }

    fn asked(events: &[Value]) -> usize {
        let inner = |e: &Value| match e["type"] == "child" {
            true => e["event"]["type"] == "prompt",
            false => e["type"] == "prompt",
        };
        events.iter().filter(|e| inner(e)).count()
    }

    #[tokio::test]
    async fn at_a_cap_a_yes_allows_as_much_again_and_a_no_ends_the_run() {
        let read = || reply("", &[("c", "glob", json!({"pattern": "*"}))], "tool_calls");
        let h = Harness::new((0..9).map(|_| read()).collect()).await;
        let answers = std::sync::Mutex::new(vec![pick(1), pick(0)]);
        let (ended, _, events) = h
            .run(&capped(0.0001), |event, shared| {
                if let AgentEvent::Prompt { id, .. } = event {
                    let answer = answers.lock().unwrap().pop().unwrap();
                    shared.prompts.answer(*id, answer);
                }
            })
            .await;
        assert_eq!(ended.outcome, Outcome::Budget);
        assert_eq!((h.requests().len(), asked(&events)), (4, 2));
        assert_eq!(
            notes(&events),
            [
                "This prompt has cost $0.00008; its cap is $0.0001.",
                "This prompt has cost $0.00024; its cap is $0.00026.",
                "This prompt has cost $0.00032, and its cap is $0.00026, so crowbot stopped here.",
            ]
        );
    }

    #[tokio::test]
    async fn where_nobody_can_answer_the_run_stops_at_its_cap() {
        let call = reply("", &[("c", "glob", json!({"pattern": "*"}))], "tool_calls");
        let h = Harness::new(vec![call]).await;
        let (ended, transcript, _) = h
            .run(&capped(0.00005), |event, shared| {
                if let AgentEvent::Prompt { id, .. } = event {
                    shared.prompts.answer(*id, Reply::Unavailable);
                }
            })
            .await;
        assert_eq!((ended.outcome, h.requests().len()), (Outcome::Budget, 1));
        assert_eq!(results(&transcript).len(), 1);
    }

    #[tokio::test]
    async fn subagents_at_a_cap_together_ask_one_question() {
        let task = |id| {
            let args = json!({"description": "d", "prompt": "p", "subagent_type": "explore"});
            (id, "task", args)
        };
        for (option, outcome, requests) in [(0, Outcome::Done, 6), (1, Outcome::Budget, 3)] {
            let look = || reply("", &[("c", "glob", json!({"pattern": "*"}))], "tool_calls");
            // The parent's reply costs 6020; either subagent's first one reaches the cap.
            let replies = vec![
                reply_sized("", &[task("a"), task("b")], "tool_calls", 1000),
                look(),
                look(),
                text("one"),
                text("two"),
                text("done"),
            ];
            let h = Harness::answering(replies, Duration::from_millis(20)).await;
            let (ended, transcript, events) = h
                .run(&capped(0.0061), |event, shared| {
                    if let AgentEvent::Prompt { id, .. } = event.innermost() {
                        // Late enough for the other subagent to be at the cap as well.
                        let (id, prompts) = (*id, Arc::clone(&shared.prompts));
                        tokio::spawn(async move {
                            io::clock::sleep(Duration::from_millis(200)).await;
                            prompts.answer(id, pick(option));
                        });
                    }
                })
                .await;
            assert_eq!(asked(&events), 1, "option {option}");
            assert_eq!((ended.outcome, h.requests().len()), (outcome, requests));
            let stopped = results(&transcript)
                .iter()
                .filter(|r| r.content.contains("the budget is used up"))
                .count();
            assert_eq!(stopped, if option == 0 { 0 } else { 2 });
        }
    }
}
