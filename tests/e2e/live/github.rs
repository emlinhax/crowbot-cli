//! `github_search` against GitHub itself, each kind of thing once.

use serde_json::json;

use super::answers;
use crate::Sandbox;

#[tokio::test]
#[ignore = "needs GITHUB_TOKEN; run with `make live`"]
async fn every_kind_finds_what_is_there() {
    let token = std::env::var("GITHUB_TOKEN").expect("set GITHUB_TOKEN; code needs one");
    let mut sandbox = Sandbox::default();
    sandbox.set_env("GITHUB_TOKEN", &token);
    sandbox.set_env("CROWBOT_GITHUB_URL", "https://api.github.com");
    // Each line's fields that a hit always has, in the order data/tools/github_search.toml has.
    let known: [(&str, &str, &[&str]); 5] = [
        (
            "repositories",
            "repo:rust-lang/rust",
            &[
                "rust-lang/rust",
                "stars",
                "Rust",
                "pushed 20",
                "https://github.com/rust-lang/rust",
            ],
        ),
        (
            "code",
            "repo:rust-lang/cargo filename:Cargo.toml resolver",
            &[
                "rust-lang/cargo",
                "Cargo.toml",
                "resolver",
                "https://github.com/rust-lang/cargo/blob/",
            ],
        ),
        (
            "issues",
            "repo:rust-lang/rust is:issue is:closed async in:title",
            &[
                "sync",
                "closed",
                "by ",
                "comments",
                "https://github.com/rust-lang/rust/issues/",
            ],
        ),
        (
            "commits",
            "repo:rust-lang/cargo workspace",
            &[
                "rust-lang/cargo",
                "orkspace",
                "by ",
                "https://github.com/rust-lang/cargo/commit/",
            ],
        ),
        (
            "users",
            "rust-lang type:org",
            &["rust-lang", "Organization", "https://github.com/rust-lang"],
        ),
    ];
    let calls =
        known.map(|(kind, query, _)| ("github_search", json!({"kind": kind, "query": query})));
    let said = answers(&sandbox, calls).await;
    assert_eq!(said.len(), known.len());
    for ((kind, _, wants), said) in known.iter().zip(&said) {
        let first = said.lines().next().unwrap_or_default();
        for want in *wants {
            assert!(said.contains(want), "{kind} lacks {want:?}: {first}");
        }
    }
}
