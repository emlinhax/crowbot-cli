//! Load a real JSONL transcript without writing anything to the session list.

use anyhow::{Result, ensure};
use jiff::Timestamp;
use serde_json::{Value, json};

use super::{Scratch, invalid, measure, transcript};
use crate::session::entry::{Entry, FORMAT_VERSION};
use crate::session::transcript::Transcript;

pub(super) async fn run(scratch: &mut Scratch<'_>) -> Result<Value> {
    let messages = transcript();
    let ts = Timestamp::UNIX_EPOCH;
    let mut bytes = serde_json::to_vec(&Entry::Session {
        v: FORMAT_VERSION,
        id: "offline".into(),
        created: ts,
        cwd: ".".into(),
        crowbot: crate::release::package().into(),
        parent: None,
    })?;
    bytes.push(b'\n');
    let mut parent = None;
    for (i, message) in messages.iter().enumerate() {
        let id = format!("{i:016x}");
        serde_json::to_writer(
            &mut bytes,
            &Entry::Message {
                id: id.clone(),
                parent,
                ts,
                message: message.clone(),
                state: None,
                profile: None,
            },
        )?;
        bytes.push(b'\n');
        parent = Some(id);
    }
    let path = scratch.write("jsonl", &bytes)?;
    measure(
        "session",
        || async { Transcript::open(&path) },
        |(loaded, resumed)| {
            ensure!(
                loaded.messages == messages
                    && loaded.last_id() == parent.as_deref()
                    && resumed
                        .state
                        .as_ref()
                        .is_some_and(|state| state.model == "offline"),
                "{}",
                invalid("session")
            );
            Ok(json!({"messages": loaded.messages.len(), "input_bytes": bytes.len()}))
        },
    )
    .await
}
