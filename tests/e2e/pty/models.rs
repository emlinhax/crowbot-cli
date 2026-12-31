//! The model list a session starts on.

use std::path::Path;
use std::sync::Arc;

use jiff::{Timestamp, ToSpan};
use serde_json::{Value, json};

use super::harness::{ESC, WAIT, in_session};
use crate::Sandbox;
use crate::fake_crowbot::{ENV_KEY, Fake};

const DEFAULT_MODEL: &str = "deepseek-v4.1-flash";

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
