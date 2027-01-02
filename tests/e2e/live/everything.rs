//! The official example MCP server, refusing every version before 2026-07-28, over both transports.

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

use serde_json::json;

use super::answers;
use crate::Sandbox;

/// Serves over HTTP until it is dropped.
struct Served(Child);

impl Drop for Served {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
#[ignore = "needs mcp-server-everything; run with `make live`"]
async fn a_server_without_a_handshake_answers_over_both_transports() {
    let launcher = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/e2e/live/everything.mjs");
    let path = std::env::var_os("PATH").unwrap();
    let program: PathBuf = std::env::split_paths(&path)
        .map(|dir| dir.join("mcp-server-everything"))
        .find(|program| program.exists())
        .expect("mcp-server-everything is on PATH");
    let mut served = Command::new("node")
        .arg(launcher)
        .args([program.as_os_str(), "http".as_ref()])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let out = served.stdout.take().unwrap();
    let _served = Served(served);
    let port = BufReader::new(out).lines().next().unwrap().unwrap();

    let sandbox = Sandbox::default();
    sandbox.write_home(
        "config.toml",
        &format!(
            "[mcp.std]\ncommand = 'node'\nargs = ['{launcher}', '{}', 'stdio']\n\
             [mcp.web]\nurl = 'http://127.0.0.1:{port}/'\n",
            program.display()
        ),
    );
    // The header names the region as it was sent: in base64, as a header holds no umlaut.
    let header = "=?base64?ZsO8cnRo?=";
    let known = [
        (
            "std__echo",
            json!({"message": "no hands shaken"}),
            "no hands shaken",
        ),
        (
            "web__echo",
            json!({"message": "nor over http"}),
            "nor over http",
        ),
        (
            "web__get-header-params",
            json!({"region": "eu-west"}),
            r#""regionHeader":"eu-west""#,
        ),
        ("web__get-header-params", json!({"region": "fürth"}), header),
        ("web__get-sum", json!({"a": "two"}), "expected number"),
    ];
    let calls = known.iter().map(|(name, args, _)| (*name, args.clone()));
    let said = answers(&sandbox, calls).await;
    assert_eq!(said.len(), known.len());
    for ((name, args, want), said) in known.iter().zip(&said) {
        assert!(said.contains(want), "{name} {args}\nlacks {want}: {said}");
    }
}
