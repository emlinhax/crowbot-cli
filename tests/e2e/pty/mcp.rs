//! MCP servers in a session: what an interrupt tells them, and the question about servers
//! other apps list.

use super::harness::{CTRL_D, END_INPUT, ESC, FAKE_TOOLS, Session, in_session, in_session_with};
use crate::Sandbox;
use crate::fake_crowbot::{ENV_KEY, Fake, Reply};

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_mcp_call_is_cancelled_at_the_server() {
    let fake = Fake::start().await;
    fake.script([Reply::call("fake__slow", "{}")]);
    let sandbox = Sandbox::default();
    let server = env!("CARGO_BIN_EXE_crowbot-fake-mcp").replace('\\', "/");
    sandbox.write_home(
        "config.toml",
        &format!("[mcp.fake]\ncommand = '{server}'\nargs = ['--log', 'heard.txt']\n"),
    );
    let ended = in_session_with(&fake, sandbox, Some(ENV_KEY), &["--mode", "auto"], |s| {
        s.submit("wait for it");
        s.wait_for("fake__slow");
        s.send(ESC);
        s.wait_for("Interrupted.");
    })
    .await;
    let heard = std::fs::read_to_string(ended.sandbox.project().join("heard.txt")).unwrap();
    assert!(
        heard.ends_with("tools/call slow\nnotifications/cancelled 3\n"),
        "{heard}\n{}",
        ended.screen
    );
}

/// `{"mcpServers": {"fake": …}}` as Cursor writes it, each of `names` starting the stand-in server
/// with `args`.
fn cursor_lists(sandbox: &Sandbox, names: &[&str], args: &[&str]) {
    let command = env!("CARGO_BIN_EXE_crowbot-fake-mcp").replace('\\', "/");
    let server = serde_json::json!({"command": command, "args": args});
    let servers: serde_json::Map<_, _> = names
        .iter()
        .map(|name| ((*name).to_owned(), server.clone()))
        .collect();
    let listed = serde_json::json!({ "mcpServers": servers });
    sandbox.write_user(".cursor/mcp.json", &listed.to_string());
}

/// Starts a session, answers the question about found servers with `answer` (or waits for none
/// to come when `None`), and quits; the screen as it was.
fn start(
    sandbox: &Sandbox,
    url: &str,
    answer: Option<&str>,
    then: impl FnOnce(&mut Session),
) -> String {
    let mut s = Session::start_as(sandbox, url, Some(ENV_KEY), &[]);
    if let Some(answer) = answer {
        s.wait_for("Use fake in crowbot?");
        s.send(answer);
    }
    s.wait_bar(" · ");
    then(&mut s);
    let screen = s.contents();
    s.send(CTRL_D);
    assert!(s.wait_exit(), "{}", s.contents());
    screen
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_another_app_lists_is_asked_about_once_and_then_used() {
    let fake = Fake::start().await;
    fake.script([Reply::text("Hello.")]);
    let sandbox = Sandbox::default();
    cursor_lists(&sandbox, &["fake"], &[]);
    let url = fake.url.clone();
    let (later, sandbox) = tokio::task::spawn_blocking(move || {
        let status = |s: &mut Session| {
            s.submit("/status");
            s.wait_for(&format!("MCP: fake (Cursor), {FAKE_TOOLS}"));
        };
        start(&sandbox, &url, Some("y\r"), status);
        let later = start(&sandbox, &url, None, status);
        (later, sandbox)
    })
    .await
    .unwrap();
    assert!(!later.contains("Use fake in crowbot?"), "{later}");
    // A run that cannot ask uses what was chosen.
    sandbox
        .run(&fake.url, &["-p", "hi"], Some(ENV_KEY))
        .await
        .success();
    let tools = fake.chat_bodies().last().unwrap()["tools"].to_string();
    assert!(tools.contains("fake__echo"), "{tools}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_declined_server_is_not_asked_about_again_until_what_it_runs_changes() {
    let fake = Fake::start().await;
    let sandbox = Sandbox::default();
    cursor_lists(&sandbox, &["fake"], &[]);
    let url = fake.url.clone();
    tokio::task::spawn_blocking(move || {
        let none = |s: &mut Session| {
            s.submit("/status");
            s.wait_for("MCP: no servers");
        };
        start(&sandbox, &url, Some("n\r"), none);
        let later = start(&sandbox, &url, None, none);
        assert!(!later.contains("Use fake in crowbot?"), "{later}");
        cursor_lists(&sandbox, &["fake"], &["--log", "heard.txt"]);
        start(&sandbox, &url, Some("n\r"), |_| {});
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn found_servers_are_answered_one_by_one_and_one_left_open_is_asked_about_again() {
    let fake = Fake::start().await;
    let sandbox = Sandbox::default();
    cursor_lists(&sandbox, &["fake", "other", "third"], &[]);
    let url = fake.url.clone();
    tokio::task::spawn_blocking(move || {
        let mut s = Session::start_as(&sandbox, &url, Some(ENV_KEY), &[]);
        s.wait_for("Use fake in crowbot?");
        s.send("n\r");
        s.wait_for("Use other in crowbot?");
        s.send("y\r");
        s.wait_for("Use third in crowbot?");
        s.send(END_INPUT);
        s.wait_bar(" · ");
        s.submit("/status");
        s.wait_for(&format!("MCP: other (Cursor), {FAKE_TOOLS}"));
        s.send(CTRL_D);
        assert!(s.wait_exit(), "{}", s.contents());

        let mut s = Session::start_as(&sandbox, &url, Some(ENV_KEY), &[]);
        s.wait_for("Use third in crowbot?");
        assert!(!s.contents().contains("Use other"), "{}", s.contents());
        s.send("n\r");
        s.wait_bar(" · ");
        s.send(CTRL_D);
        assert!(s.wait_exit(), "{}", s.contents());
    })
    .await
    .unwrap();
}

/// Lists the stand-in server in crowbot's own config, started with `args`.
fn configured(args: &str) -> Sandbox {
    let sandbox = Sandbox::default();
    let server = env!("CARGO_BIN_EXE_crowbot-fake-mcp").replace('\\', "/");
    sandbox.write_home(
        "config.toml",
        &format!("[mcp.fake]\ncommand = '{server}'\nargs = [{args}]\n"),
    );
    sandbox
}

#[tokio::test(flavor = "multi_thread")]
async fn a_slow_server_starts_behind_the_session_and_the_first_prompt_waits_for_it() {
    let fake = Fake::start().await;
    fake.script([Reply::text("The first."), Reply::text("The second.")]);
    in_session(&fake, configured("'--slow', '3000'"), Some(ENV_KEY), |s| {
        s.submit("/status");
        s.wait_for("MCP: fake starting");
        s.submit("one");
        s.submit("two");
        s.wait_for("The second.");
        s.submit("/status");
        s.wait_for(&format!("MCP: fake, {FAKE_TOOLS}"));
    })
    .await;
    let first = &fake.chat_bodies()[0];
    let system = first["messages"][0]["content"].as_str().unwrap();
    assert!(system.contains("MCP servers: fake."), "{system}");
    assert!(first["tools"].to_string().contains("fake__echo"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_prompt_interrupted_while_a_server_starts_is_kept_and_never_sent_alone() {
    let fake = Fake::start().await;
    fake.script([Reply::text("Both heard.")]);
    in_session(&fake, configured("'--slow', '3000'"), Some(ENV_KEY), |s| {
        s.submit("one");
        s.send(ESC);
        s.wait_for("Interrupted.");
        s.submit("two");
        s.wait_for("Both heard.");
    })
    .await;
    let bodies = fake.chat_bodies();
    assert_eq!(bodies.len(), 1);
    let sent = bodies[0]["messages"].to_string();
    assert!(sent.contains("one") && sent.contains("two"), "{sent}");
    assert!(sent.contains("MCP servers: fake."), "{sent}");
}

#[tokio::test(flavor = "multi_thread")]
async fn each_request_repeats_the_one_before_byte_for_byte_and_adds_to_it() {
    let fake = Fake::start().await;
    fake.script([
        Reply::call("fake__look", "{}"),
        Reply::text("Looked."),
        Reply::text("Still here."),
    ]);
    in_session(&fake, configured(""), Some(ENV_KEY), |s| {
        s.submit("/mode auto");
        s.submit("look");
        s.wait_for("Looked.");
        s.submit("again");
        s.wait_for("Still here.");
    })
    .await;
    let chats = fake.chats();
    assert_eq!(chats.len(), 3);
    // Up to the end of the messages, and everything after them, the tools among it.
    let parts = |body: &str| {
        assert!(body.starts_with("{\"messages\":["), "{body}");
        let at = body.find("],\"model\":").unwrap();
        assert!(body[at..].contains("fake__look"), "{body}");
        (body[..at].to_owned(), body[at..].to_owned())
    };
    for pair in chats.windows(2) {
        let ((before, tools), (after, tools_after)) = (parts(&pair[0]), parts(&pair[1]));
        assert!(after.starts_with(&before), "{before}\n\n{after}");
        assert_eq!(tools, tools_after);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_crashes_is_one_line_and_its_traceback_a_click_away() {
    let fake = Fake::start().await;
    let sandbox = Sandbox::default();
    let path = |p: &std::path::Path| p.display().to_string().replace('\\', "/");
    let server = path(env!("CARGO_BIN_EXE_crowbot-fake-mcp").as_ref());
    let crash = path(&crate::common::tests_path("fixtures/mcp/traceback.txt"));
    sandbox.write_home(
        "config.toml",
        &format!("[mcp.ida]\ncommand = '{server}'\nargs = ['--crash', '{crash}']\n"),
    );
    in_session(&fake, sandbox, Some(ENV_KEY), |s| {
        s.wait_for("MCP server ida is not running");
        s.wait_for("\"ConnectionRefusedError: [Errno 111]");
        assert!(!s.contents().contains("Traceback"), "{}", s.contents());
        let row = s.row_of("MCP server ida");
        s.click(row);
        s.wait_for("│   |     mcp.run(transport=\"stdio\")");
        s.click(row);
        s.wait_gone("Traceback");
        s.submit("/status");
        s.wait_for("ida not running");
        assert!(!s.contents().contains("Traceback"), "{}", s.contents());
    })
    .await;
}
