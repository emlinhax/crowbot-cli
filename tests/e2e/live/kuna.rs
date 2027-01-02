//! kuna on a crackme, whose source is in bench/benchmarks/.

use serde_json::json;

use super::answers;
use crate::Sandbox;

#[tokio::test]
#[ignore = "needs kuna; run with `make live`"]
async fn it_lists_functions_and_decompiles_one_by_name_or_address() {
    let sandbox = Sandbox::default();
    sandbox.copy_project("crackme");
    let known = [
        (json!({"binary": "vault"}), "0x1297\tmain"),
        (
            json!({"binary": "vault", "function": "main"}),
            "Access granted",
        ),
        // The passcode's length, which is all this one checks.
        (
            json!({"binary": "vault", "function": "0x1189"}),
            "strlen(a0) == 0xc",
        ),
        (
            json!({"binary": "vault", "function": "nosuch"}),
            "no function \"nosuch\"",
        ),
        (
            json!({"binary": "README.md"}),
            "kuna could not list the functions of README.md",
        ),
    ];
    let calls = known.iter().map(|(args, _)| ("decompile", args.clone()));
    let said = answers(&sandbox, calls).await;
    assert_eq!(said.len(), known.len());
    for ((args, want), said) in known.iter().zip(&said) {
        assert!(said.contains(want), "{args}\nlacks {want}: {said}");
    }
}
