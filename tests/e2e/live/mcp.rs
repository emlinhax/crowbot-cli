//! Two public MCP servers behind a session, one of them killed in the middle of it.

use std::path::{Path, PathBuf};

use serde_json::json;

use crate::Sandbox;
use crate::fake_crowbot::{ENV_KEY, Fake, Reply};
use crate::pty::harness::in_session_with;

/// The processes working in `project` whose command line names `program`.
fn running(project: &Path, program: &str) -> Vec<PathBuf> {
    let processes = std::fs::read_dir("/proc").unwrap().flatten();
    processes
        .map(|p| p.path())
        .filter(|p| std::fs::read_link(p.join("cwd")).is_ok_and(|cwd| cwd == project))
        .filter(|p| {
            std::fs::read(p.join("cmdline"))
                .is_ok_and(|line| String::from_utf8_lossy(&line).contains(program))
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs mcp-server-time and mcp-server-git; run with `make live`"]
async fn public_servers_answer_and_a_killed_one_comes_back() {
    let sandbox = Sandbox::default();
    sandbox.write_home(
        "config.toml",
        "[mcp.time]\ncommand = 'mcp-server-time'\n[mcp.git]\ncommand = 'mcp-server-git'\n",
    );
    let project = sandbox.project().canonicalize().unwrap();
    let made = std::process::Command::new("git")
        .arg("init")
        .arg("-q")
        .arg(&project)
        .status();
    assert!(made.unwrap().success());
    let now = json!({"timezone": "Asia/Tokyo"}).to_string();
    let fake = Fake::start().await;
    fake.script([
        Reply::call("time__get_current_time", &now),
        Reply::call(
            "git__git_status",
            &json!({"repo_path": project}).to_string(),
        ),
        Reply::text("Both answered."),
        Reply::call("time__get_current_time", &now),
        Reply::text("And again."),
    ]);
    let place = project.clone();
    in_session_with(
        &fake,
        sandbox,
        Some(ENV_KEY),
        &["--mode", "auto"],
        move |s| {
            s.submit("ask both");
            s.wait_done("Both answered.");
            let server = running(&place, "mcp-server-time");
            assert_eq!(server.len(), 1, "{server:?}");
            let id = server[0].file_name().unwrap();
            let killed = std::process::Command::new("kill")
                .arg("-9")
                .arg(id)
                .status();
            assert!(killed.unwrap().success());
            s.submit("ask once more");
            s.wait_done("And again.");
            assert_ne!(running(&place, "mcp-server-time"), server);
        },
    )
    .await;
    let last = fake.chat_bodies().pop().unwrap();
    let said: Vec<&str> = (last["messages"].as_array().unwrap().iter())
        .filter(|m| m["role"] == "tool")
        .filter_map(|m| m["content"].as_str())
        .collect();
    assert_eq!(said.len(), 3, "{said:?}");
    assert!(said[0].contains("+09:00"), "{}", said[0]);
    assert!(said[1].contains("No commits yet"), "{}", said[1]);
    assert!(
        said[2].contains("+09:00") && said[2].contains("started again"),
        "{}",
        said[2]
    );
    assert!(running(&project, "mcp-server").is_empty());
}
