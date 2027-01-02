//! Chatting, switching mode, thinking blocks and the context share.

use super::harness::{CTRL_C, CTRL_T, DOWN, ENTER, SHIFT_TAB, in_session, in_session_with};
use crate::Sandbox;
use crate::fake_crowbot::{ENV_KEY, Fake, Reply};

#[tokio::test(flavor = "multi_thread")]
async fn a_session_welcomes_chats_switches_mode_and_quits() {
    let fake = Fake::start().await;
    fake.script([Reply::sse("hello.sse")]);
    let ended = in_session(&fake, Sandbox::default(), Some(ENV_KEY), |s| {
        // The message bar and the rule under it, with the model, sit at the bottom from the start.
        assert!(
            s.bottom_row().contains("deepseek-v4.1-flash"),
            "{}",
            s.contents()
        );
        s.submit("hi");
        s.wait_for("Hello there!");
        s.send(SHIFT_TAB);
        s.wait_bar("PLAN");
    })
    .await;
    assert!(ended.exited.contains("Session saved"), "{}", ended.exited);
    assert_eq!(fake.hits("/v1/chat/completions"), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_doubled_slash_sends_a_message_that_starts_with_a_slash() {
    let fake = Fake::start().await;
    fake.script([Reply::sse("hello.sse")]);
    in_session(&fake, Sandbox::default(), Some(ENV_KEY), |s| {
        s.submit("//etc/hosts is odd");
        s.wait_for("Hello there!");
    })
    .await;
    let bodies = fake.chat_bodies();
    // The first user message is prefixed with the opening orientation reminder.
    let first_user = bodies[0]["messages"][1]["content"].as_str().unwrap();
    assert!(first_user.ends_with("/etc/hosts is odd"), "{first_user}");
}

#[tokio::test(flavor = "multi_thread")]
async fn thinking_collapses_opens_on_click_and_ctrl_t_toggles_it_all() {
    let fake = Fake::start().await;
    fake.script([Reply::sse("hello.sse")]);
    in_session(&fake, Sandbox::default(), Some(ENV_KEY), |s| {
        s.submit("hi");
        s.wait_for("Hello there!");
        s.wait_for("▸ Thought for");
        assert!(!s.contents().contains("The user greets me."));
        s.send(CTRL_T);
        s.wait_for("The user greets me.");
        s.send(CTRL_T);
        s.wait_gone("The user greets me.");
        let row = s.row_of("▸ Thought for");
        s.click(row);
        s.wait_for("The user greets me.");
        s.click(row);
        s.wait_gone("The user greets me.");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_context_share_follows_a_switch_of_model_at_once() {
    let fake = Fake::start().await;
    fake.script([Reply::sse("pty/long_context.sse")]);
    in_session(&fake, Sandbox::default(), Some(ENV_KEY), |s| {
        s.submit("hi");
        s.wait_for("Read it all.");
        // 100k tokens: a tenth of the default's million, three quarters of fake-coder's 131k.
        s.wait_bar("ctx 10%");
        s.submit("/models");
        s.wait_for("╭ Models");
        s.send(DOWN);
        s.send(ENTER);
        s.wait_for("Model: fake-coder for this session.");
        s.wait_bar("ctx 76%");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn continue_reopens_the_last_conversation_with_its_mode() {
    let fake = Fake::start().await;
    // Each PLAN run ends without a plan, so each is sent back once for one.
    fake.script([
        Reply::sse("hello.sse"),
        Reply::text("Still no plan."),
        Reply::text("The second answer."),
        Reply::text("Still none."),
    ]);
    let first = in_session(&fake, Sandbox::default(), Some(ENV_KEY), |s| {
        s.send(SHIFT_TAB);
        s.wait_bar("PLAN");
        s.submit("the first question");
        s.wait_for("Hello there!");
        s.wait_for("Still no plan.");
    })
    .await;
    let ended = in_session_with(&fake, first.sandbox, Some(ENV_KEY), &["--continue"], |s| {
        s.wait_for("the first question");
        s.wait_for("Going on with");
        s.wait_bar("PLAN");
        s.submit("the second question");
        s.wait_for("The second answer.");
        s.wait_for("Still none.");
    })
    .await;
    let second = fake.chat_bodies()[2]["messages"].to_string();
    assert!(second.contains("the first question"), "{second}");
    assert_eq!(ended.sandbox.sessions().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn undo_takes_back_the_last_prompt_for_good() {
    let fake = Fake::start().await;
    fake.script([
        Reply::text("The first answer."),
        Reply::text("An answer to take back."),
        Reply::text("The answer after."),
    ]);
    let first = in_session(&fake, Sandbox::default(), Some(ENV_KEY), |s| {
        s.submit("/undo");
        s.wait_for("Nothing to take back");
        s.submit("first");
        s.wait_for("The first answer.");
        s.submit("second");
        s.wait_done("An answer to take back.");
        s.submit("/undo");
        s.wait_for("Took back the last prompt");
        assert!(
            !s.contents().contains("An answer to take back."),
            "{}",
            s.contents()
        );
        // The prompt is back in the editor; quit with it unsent.
        s.wait_for("second");
        s.send(CTRL_C);
    })
    .await;
    in_session_with(&fake, first.sandbox, Some(ENV_KEY), &["--continue"], |s| {
        s.wait_for("The first answer.");
        assert!(!s.contents().contains("take back"), "{}", s.contents());
        s.submit("third");
        s.wait_for("The answer after.");
    })
    .await;
    let third = fake.chat_bodies()[2]["messages"].to_string();
    assert!(
        third.contains("first") && third.contains("third"),
        "{third}"
    );
    assert!(!third.contains("second"), "{third}");
}

#[tokio::test(flavor = "multi_thread")]
async fn undo_puts_back_the_files_the_prompt_changed() {
    let fake = Fake::start().await;
    fake.script([
        Reply::Calls(vec![
            crate::fake_crowbot::Call {
                name: "bash".into(),
                arguments: r#"{"command": "printf two > a.txt"}"#.into(),
            },
            crate::fake_crowbot::Call {
                name: "write".into(),
                arguments: r#"{"path": "b.txt", "content": "new"}"#.into(),
            },
        ]),
        Reply::text("Changed them."),
    ]);
    let sandbox = Sandbox::default();
    sandbox.write_home("config.toml", "mode = \"auto\"\n");
    sandbox.write_project("a.txt", "one");
    let git = std::process::Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(sandbox.project())
        .status();
    if !git.is_ok_and(|s| s.success()) {
        return;
    }
    let ended = in_session(&fake, sandbox, Some(ENV_KEY), |s| {
        s.submit("/diff");
        s.wait_for("Nothing in this conversation has changed files yet.");
        s.submit("change things");
        s.wait_done("Changed them.");
        s.submit("/diff");
        s.wait_for("+two");
        s.wait_for("+new");
        assert!(s.contents().contains("-one"), "{}", s.contents());
        s.submit("/undo");
        s.wait_for("2 files it changed are back as they were.");
        // The prompt is back in the editor; clear it to quit.
        s.send(CTRL_C);
    })
    .await;
    let project = ended.sandbox.project();
    assert_eq!(
        std::fs::read_to_string(project.join("a.txt")).unwrap(),
        "one"
    );
    assert!(!project.join("b.txt").exists());
    let session = std::fs::read_to_string(&ended.sandbox.sessions()[0]).unwrap();
    assert_eq!(
        session.matches(r#""type":"snapshot""#).count(),
        2,
        "{session}"
    );
}

/// A `git` in front of the real one, whose checkouts wait until `go` exists.
#[cfg(unix)]
fn hold_checkouts(sandbox: &mut Sandbox, go: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;

    let path = std::env::var("PATH").unwrap();
    let real = std::env::split_paths(&path)
        .map(|dir| dir.join("git"))
        .find(|git| git.exists())
        .unwrap();
    let bin = sandbox.user().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let script = format!(
        "#!/bin/sh\ncase \" $* \" in *' checkout '*) while [ ! -e '{}' ]; do sleep 0.05; done;; esac\nexec '{}' \"$@\"\n",
        go.display(),
        real.display()
    );
    std::fs::write(bin.join("git"), script).unwrap();
    std::fs::set_permissions(bin.join("git"), std::fs::Permissions::from_mode(0o755)).unwrap();
    sandbox.set_env("PATH", &format!("{}:{path}", bin.display()));
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn files_are_put_back_beside_input_and_before_the_session_ends() {
    for quit in [false, true] {
        let fake = Fake::start().await;
        fake.script([
            Reply::call("bash", r#"{"command": "printf two > a.txt"}"#),
            Reply::text("Changed it."),
        ]);
        let mut sandbox = Sandbox::default();
        sandbox.write_home("config.toml", "mode = \"auto\"\n");
        sandbox.write_project("a.txt", "one");
        let git = std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(sandbox.project())
            .status();
        if !git.is_ok_and(|s| s.success()) {
            return;
        }
        let go = sandbox.user().join("go");
        hold_checkouts(&mut sandbox, &go);
        let ended = in_session(&fake, sandbox, Some(ENV_KEY), move |s| {
            s.submit("change it");
            s.wait_done("Changed it.");
            s.submit("/undo");
            s.wait_gone("Changed it.");
            if quit {
                s.submit("/quit");
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(300));
                    std::fs::write(go, "").unwrap();
                });
                return;
            }
            s.submit("and more");
            s.wait_for("Still putting files back");
            std::fs::write(go, "").unwrap();
            s.wait_for("1 file it changed is back as it was.");
            // What was typed meanwhile is still there, after the prompt taken back.
            s.wait_for("› change it");
            s.wait_for("and more");
            s.send(CTRL_C);
        })
        .await;
        let file = ended.sandbox.project().join("a.txt");
        assert_eq!(
            std::fs::read_to_string(file).unwrap(),
            "one",
            "quit: {quit}"
        );
        assert_eq!(fake.hits("/v1/chat/completions"), 2);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn retry_sends_the_last_prompt_again_without_its_first_reply() {
    let fake = Fake::start().await;
    fake.script([Reply::text("A first try."), Reply::text("A second try.")]);
    let ended = in_session(&fake, Sandbox::default(), Some(ENV_KEY), |s| {
        s.submit("try this");
        s.wait_done("A first try.");
        s.submit("/retry");
        s.wait_for("A second try.");
        assert!(!s.contents().contains("A first try."), "{}", s.contents());
    })
    .await;
    let bodies = fake.chat_bodies();
    assert_eq!(bodies.len(), 2);
    let second = bodies[1]["messages"].to_string();
    assert_eq!(second.matches("try this").count(), 1, "{second}");
    assert!(!second.contains("A first try."), "{second}");
    // Both tries stay in the file, the first off the current branch.
    let session = std::fs::read_to_string(&ended.sandbox.sessions()[0]).unwrap();
    assert!(session.contains("A first try.") && session.contains(r#""type":"rewind""#));
}

#[tokio::test(flavor = "multi_thread")]
async fn undo_puts_back_what_a_subagent_changed() {
    let fake = Fake::start().await;
    fake.script([
        Reply::call(
            "task",
            r#"{"description": "make it", "prompt": "write b.txt", "subagent_type": "general"}"#,
        ),
        Reply::call("write", r#"{"path": "b.txt", "content": "new"}"#),
        Reply::text("wrote b.txt"),
        Reply::text("The subagent made it."),
    ]);
    let sandbox = Sandbox::default();
    sandbox.write_home("config.toml", "mode = \"auto\"\n");
    let git = std::process::Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(sandbox.project())
        .status();
    if !git.is_ok_and(|s| s.success()) {
        return;
    }
    let ended = in_session(&fake, sandbox, Some(ENV_KEY), |s| {
        s.submit("make b");
        s.wait_done("The subagent made it.");
        // The subagent's own calls and requests are in the figures.
        s.submit("/stats");
        s.wait_for("│ write │     1 │      0 │");
        s.submit("/undo");
        s.wait_for("1 file it changed is back as it was.");
        s.send(CTRL_C);
    })
    .await;
    assert!(!ended.sandbox.project().join("b.txt").exists());
}
