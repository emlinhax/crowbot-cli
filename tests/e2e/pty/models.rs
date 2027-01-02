//! The model list a session starts on.

use std::path::Path;
use std::sync::Arc;

use jiff::{Timestamp, ToSpan};
use serde_json::{Value, json};

use super::harness::{ESC, WAIT, in_session};
use crate::Sandbox;
use crate::fake_crowbot::{ENV_KEY, Fake, Reply};

const DEFAULT_MODEL: &str = "deepseek-v4.1-flash";

fn remembered(home: &Path) -> Option<String> {
    let file = std::fs::read_to_string(home.join("prefs.json")).unwrap();
    let prefs: Value = serde_json::from_str(&file).unwrap();
    prefs["model"].as_str().map(str::to_owned)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_remembered_model_that_is_gone_is_said_once_and_forgotten() {
    let fake = Fake::start().await;
    fake.retire("crow-2");
    let sandbox = with_old_list(&fake, |_| true).await;
    sandbox.write_home("prefs.json", r#"{"model": "crow-2", "effort": "high"}"#);
    let home = sandbox.home().to_owned();
    let sandbox = in_session(&fake, sandbox, Some(ENV_KEY), |s| {
        s.wait_for("crowbot no longer has crow-2.");
        assert!(s.bottom_row().contains(DEFAULT_MODEL), "{}", s.contents());
    })
    .await
    .sandbox;
    assert_eq!(remembered(&home), None);
    in_session(&fake, sandbox, Some(ENV_KEY), |s| {
        assert!(!s.contents().contains("no longer has"), "{}", s.contents());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_that_goes_mid_session_gives_way_after_one_refusal() {
    let fake = Arc::new(Fake::start().await);
    fake.script([Reply::text("Back again.")]);
    let sandbox = Sandbox::default();
    sandbox.write_home("prefs.json", r#"{"model": "crow-2"}"#);
    let (crowbot, home) = (fake.clone(), sandbox.home().to_owned());
    let _ended = in_session(&fake, sandbox, Some(ENV_KEY), move |s| {
        assert!(s.bottom_row().contains("crow-2"), "{}", s.contents());
        crowbot.retire("crow-2");
        s.submit("hi");
        s.wait_for("crowbot no longer has crow-2.");
        s.wait_bar(DEFAULT_MODEL);
        s.submit("again");
        s.wait_for("Back again.");
    })
    .await;
    assert_eq!(remembered(&home), None);
    let sent: Vec<Value> = (fake.chat_bodies().iter())
        .map(|b| b["model"].clone())
        .collect();
    assert_eq!(sent.last().unwrap(), DEFAULT_MODEL, "{sent:?}");
}

/// A sandbox whose model list is two hours old and holds the models `keep` keeps.
async fn with_old_list(fake: &Fake, keep: fn(&str) -> bool) -> Sandbox {
    let sandbox = Sandbox::default();
    sandbox.run(&fake.url, &["models"], None).await.success();
    let mut cache = cached(sandbox.home());
    cache["fetched_at"] = json!(Timestamp::now() - 2.hours());
    let models = cache["data"].as_array_mut().unwrap();
    models.retain(|m| keep(m["id"].as_str().unwrap()));
    sandbox.write_home("cache/models.json", &cache.to_string());
    sandbox
}

fn cached(home: &Path) -> Value {
    let file = home.join("cache/models.json");
    serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_starts_on_an_old_list_and_fetches_the_live_one_behind_it() {
    let fake = Arc::new(Fake::start().await);
    let sandbox = with_old_list(&fake, |id| id == DEFAULT_MODEL).await;
    fake.hold_models(true);
    let (held, home) = (fake.clone(), sandbox.home().to_owned());
    in_session(&fake, sandbox, Some(ENV_KEY), move |s| {
        assert!(s.bottom_row().contains(DEFAULT_MODEL), "{}", s.contents());
        held.hold_models(false);
        s.poll(WAIT, "the live list was never kept", |_| {
            (cached(&home)["data"].as_array().unwrap().len() > 1).then_some(())
        });
        s.submit("/models");
        s.wait_for("fake-coder");
        s.send(ESC);
        // Read in one go with the Ctrl+D that quits, it would be another key.
        s.wait_gone("fake-coder");
    })
    .await;
    assert_eq!(fake.hits("/v1/models"), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_old_list_without_the_wanted_model_is_not_started_on() {
    let fake = Fake::start().await;
    let sandbox = with_old_list(&fake, |id| id != DEFAULT_MODEL).await;
    in_session(&fake, sandbox, Some(ENV_KEY), |s| {
        assert!(s.bottom_row().contains(DEFAULT_MODEL), "{}", s.contents());
    })
    .await;
    assert_eq!(fake.hits("/v1/models"), 2);
}
