# crowbot

crowbot is a Rust terminal coding agent for [crowbot.sh](https://crowbot.sh). One binary serves
interactive sessions and headless `-p` / `--json` runs, with subagents and MCP support.

## Build, run and test

Rust 1.98.1 is pinned in `rust-toolchain.toml`. Building BoringSSL needs CMake and libclang
(set `LIBCLANG_PATH` to LLVM's `bin` if needed), plus NASM on Windows. Run GNU make from Git
Bash on Windows, or use the Cargo equivalents below from the project root.

| Task | Make | Cargo |
|---|---|---|
| Run locally | — | `cargo run --locked` (TUI) or `cargo run --locked -- doctor` (diagnostics) |
| Release binary | `make build` | `cargo build --locked --release --bin crowbot` |
| Lint | `make lint` | `cargo fmt -- --check` then `cargo clippy --locked --all-targets -- -D warnings` |
| Library tests | `make test` | `cargo test --locked --lib` |
| Integration tests | `make e2e` | `cargo test --locked --test e2e --test battery` |
| Offline benchmarks | `make benchmark` | `cargo run --locked --offline --release --bin crowbot -- benchmark` |

- The TUI needs both stdin and stdout attached to a terminal. `cargo run --locked -- -p "explain this repo"`
  sends a live prompt. With `-p` or `--json`, even a command name like `doctor` becomes prompt text.
- Work on `main`, not feature branches. `prod` deploys; merge only with explicit approval.
- Verify large changes in steps. Run `make lint test` before pushing. `make check` also runs e2e;
  run e2e locally only once per batch for critical changes (auth, billing, APIs or user flows).
- **`make smoke` and `make battery` spend real money** using `CROWBOT_SMOKE_KEY`. Get approval
  first. `make battery-setup` clones and runs third-party code from the `bench/` corpus.

## Where to change things

- `src/main.rs` calls `crowbot::cli::run()`; `src/lib.rs` exposes the modules. `src/frontend/`
  splits `print.rs` and `tui/`. Both use `src/agent/` for the loop, tool batches and compaction.
  `context.rs` masks older results only for requests. Route model calls through `RunCtx::request`
  so `src/live/budget.rs` counts subagents and compaction once, including across undo.
- `src/api/` handles streaming and retries. `src/mcp/` handles servers; `src/tools/mcp/` exposes
  their tools, resources and prompts. `src/session/` stores JSONL; `src/snapshot/` restores files.
- Start with `data/` for prompts, UI text, modes and catalogs. `src/data.rs` embeds them at build
  time. Use `#[serde(deny_unknown_fields)]` for config structs. Add limits with a `reason` in
  `data/limits.toml` and a matching field in `src/config/limits.rs`.
- Register tools in `Registry::with_shell` (`src/tools/mod.rs`) and commands in `COMMANDS`
  (`src/commands/mod.rs`). Put specs in `data/tools/` or `data/commands/`. Check `data/agents/`,
  `data/modes/` and `data/tool_cards.toml` when renaming tools. `Registry::configured` restricts
  isolated runs to `data/isolation.toml`; never fall back to host execution when isolation fails.
- `hidden_tools` only filters schemas. Declare permissions in `Tool::check`; `src/agent/batch.rs`
  applies the gate. Permission rules append, last match wins. Untrusted project config may set
  only `model`, `effort` and deny rules. Saved model/effort preferences override config, not flags.

## Guardrails

- Route files, processes, HTTP, terminal, clipboard, clock and environment through `src/io/`.
  `clippy.toml` bans direct calls elsewhere in product code. Re-sync vendored `crates/cffetch/`
  from upstream rather than editing it. Treat local `reference/` as read-only.
- Keep one concern per file. Share implementations, use lists and optional fields for extensible
  formats, and avoid speculative abstractions. Comments explain why; tag known limits and their
  upgrade paths with `CEILING:`.
- `autotests = false`: new test targets need `[[test]]` in `Cargo.toml`. Filter library tests with
  `cargo test --locked --lib <filter>`. `tests/e2e/` drives the real binary against a fake API;
  use `tests/e2e/pty/` for TUI flows. Reuse `tests/common/` for headless runs: an inherited
  stdin pipe can block forever, so use null stdin unless testing piped input.
- Keep source and data LF. Preserve `tests/golden/**` and `tests/fixtures/projects/crackme/vault*`
  byte-for-byte. Run `make golden` only for intentional output changes; review the diff.
