//! crowbot's tools against the real programs and servers they talk to, with a scripted model.
//! `make live` runs them; CI does not, as what they reach is not ours.

mod everything;
mod github;
mod kuna;
#[cfg(target_os = "linux")]
mod mcp;
mod obscura;
mod zword;

use serde_json::Value;

use crate::fake_crowbot::{Call, Fake, Reply};
use crate::{Sandbox, WITH_KEY};

/// Has a scripted model make `calls` in one AUTO run, each after the answer to the one before;
/// what it was told back, in order.
async fn answers(sandbox: &Sandbox, calls: impl IntoIterator<Item = (&str, Value)>) -> Vec<String> {
    let fake = Fake::start().await;
    let turn = |(name, arguments): (&str, Value)| {
        Reply::Calls(vec![Call {
            name: name.to_owned(),
            arguments: arguments.to_string(),
        }])
    };
    fake.script(calls.into_iter().map(turn));
    fake.script([Reply::text("Done.")]);
    let run = sandbox
        .run(&fake.url, &["--mode", "auto", "-p", "go"], WITH_KEY)
        .await;
    run.success();
    let last = fake.chat_bodies().pop().unwrap();
    let messages = last["messages"].as_array().unwrap().iter();
    messages
        .filter(|m| m["role"] == "tool")
        .map(|m| m["content"].as_str().unwrap_or_default().to_owned())
        .collect()
}
