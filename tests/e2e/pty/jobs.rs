//! Background commands: they run on while the conversation does, and none is left after `/jobs
//! stop`, `/new`, quitting, or a headless run.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::harness::in_session_with;
use crate::fake_crowbot::{ENV_KEY, Fake, Reply};
use crate::{Sandbox, WITH_KEY};

/// Starts a command in the background that writes its process id, and its child's, to `file`.
fn serve(file: &str) -> Reply {
    let command = format!("sleep 300 & echo $$ $! > {file}; wait");
    let args = serde_json::json!({"command": command, "background": true});
    Reply::call("bash", &args.to_string())
}

/// The processes whose ids are in `file`, once both are there.
fn started(file: &Path) -> Vec<PathBuf> {
    let ids = poll(|| {
        let text = std::fs::read_to_string(file).ok()?;
        let ids: Vec<PathBuf> = text
            .split_whitespace()
            .map(|id| Path::new("/proc").join(id))
            .collect();
        (ids.len() == 2).then_some(ids)
    });
    ids.unwrap_or_else(|| panic!("{} was never written", file.display()))
}

fn assert_ended(processes: &[PathBuf]) {
    let ended = poll(|| processes.iter().all(|p| !p.exists()).then_some(()));
    assert!(ended.is_some(), "still running: {processes:?}");
}

fn poll<T>(mut ready: impl FnMut() -> Option<T>) -> Option<T> {
    let since = Instant::now();
    while since.elapsed() < Duration::from_secs(20) {
        if let Some(value) = ready() {
            return Some(value);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    None
}

#[tokio::test(flavor = "multi_thread")]
async fn a_background_command_runs_on_until_it_is_stopped_or_the_conversation_ends() {
    let fake = Fake::start().await;
    fake.script([
        serve("one.pid"),
        Reply::text("The first is up."),
        serve("two.pid"),
        Reply::text("The second is up."),
        serve("three.pid"),
        Reply::text("The third is up."),
    ]);
    let sandbox = Sandbox::default();
    let project = sandbox.project().to_path_buf();
    let ended = in_session_with(
        &fake,
        sandbox,
        Some(ENV_KEY),
        &["--mode", "auto"],
        move |s| {
            s.submit("serve it");
            s.wait_for("The first is up.");
            let first = started(&project.join("one.pid"));
            s.submit("/jobs");
            s.wait_for("running for");
            assert!(first.iter().all(|p| p.exists()));
            s.submit("/jobs stop 1");
            s.wait_for("Stopping 1");
            assert_ended(&first);

            s.submit("serve it again");
            s.wait_for("The second is up.");
            let second = started(&project.join("two.pid"));
            s.submit("/new");
            s.wait_for("Stopped 1 background command.");
            assert_ended(&second);

            s.submit("and once more");
            s.wait_for("The third is up.");
            started(&project.join("three.pid"))
        },
    )
    .await;
    assert_ended(&ended.out);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_headless_run_leaves_no_background_command_behind() {
    let fake = Fake::start().await;
    fake.script([
        serve("one.pid"),
        Reply::call(
            "bash",
            r#"{"command": "until [ -s one.pid ]; do sleep 0.02; done"}"#,
        ),
        Reply::text("Up."),
    ]);
    let sandbox = Sandbox::default();
    let run = sandbox
        .run(&fake.url, &["--mode", "auto", "-p", "serve it"], WITH_KEY)
        .await;
    assert_eq!(run.success().stdout(), "Up.\n");
    assert_ended(&started(&sandbox.project().join("one.pid")));
}
