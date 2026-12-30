# Changelog

Notable changes made to crowbot in this workspace. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

See the [consolidated Crowbot 0.2.0 workspace changelog](CHANGELOG-2026-12-30.md) for all three
batches, upgrade notes, command reference, defaults, verification and benchmark results.

## 2026-12-30 — Roadmap follow-up

### Added

- Project-scoped language-server reuse with up to three processes, serialized queries per server,
  fresh document contents, connection recovery and cancellation cleanup. `rename_apply` uses an
  exact single-use preview, file lock, freshness checks, explicit diff confirmation and atomic save.
  Multi-file and versioned edits remain preview-only. `/diff` and `/review` include applied renames.
- `/archive save <id>`, `list` and `restore <id>` hide and rediscover sessions without moving
  transcripts, checkpoints or children. Active TUI sessions cannot archive themselves.
- `/agents` shows queued, running and stopping children in the TUI. `/agents stop <number>`
  cancels one child cooperatively. OS-backed claims release when the process exits.
- Optional user-only `[isolation]` launches shell commands and checks in a local Docker container
  with a filtered disposable copy, a restricted tool list and no host-shell fallback. This is not a
  sandbox around the whole CLI. See [configuration and limits](README.md#optional-docker-isolation).
- A bounded background poller checks already indexed symbol sources for content changes even
  when timestamps and sizes are unchanged. Restore work for `/undo` and `/retry` is asynchronous;
  the TUI remains responsive, waits before retrying and suppresses retry on quit.

### Changed and fixed

- Stream the Obscura fallback directly through wreq using the vendored cffetch profiles and
  detectors. Cap page bodies at 5 MiB, reject oversized forum replies at 8 MiB, and keep browser
  cookies out of forum POSTs. No vendored files changed.
- Interactive account refresh now informs preset routing and clears stale state on key changes.
  Fixed mixed-version LSP diagnostics, duplicate preview checks and truncated diff confirmation.

### Verification

- Windows: **694 library, 75 e2e and 4 fake battery tests passed; 2 ignored**. Formatting and
  strict all-target Clippy passed. The LSP lifecycle test used a local stdio fake. A Docker CLI
  stand-in verified arguments and staged input, not real container confinement. No paid tests.
- Rebuilt `target/release/crowbot.exe` offline, verified `crowbot 0.2.0` and ran all nine synthetic
  benchmark suites. SHA-256: `8b796471236706d25d375b0f40dc56f719e0832a14a79fc79b9a69ebcfe59f2f`.
  No installation or deployment.

## 2026-12-30 — Context, budgets and local workflows

### Added

- `/budget` and optional `[budget]` controls for task/session spending, model turns, tool calls,
  threshold warnings and pause/stop behavior. Enabled limits serialize billable requests within
  the run. Subagents and compaction share the counters. Failed summaries with usage are recorded;
  undo does not refund spending, including on resume. Added `budget` JSON events and the
  `budget_limit` outcome. Reported prices are estimates, not an exact billing ceiling.
- `/dashboard`, `/context`, `/review`, `/diff`, `/history`, `/export`, `/agents`, `/mcp`,
  `/permissions` and `/settings`. Reports distinguish recorded patches from live Git changes;
  export is metadata only. Permission checks show single-target decisions without echoing the
  target. `/agents` includes recent saved task IDs; `task_id` resumes a compatible child with
  exclusive access and incremental usage accounting.
- Session-only `/jobs` lists background jobs, reads a bounded output tail or stops a job.
- Native stdio `lsp` queries for trusted projects: navigation, hover/signatures, symbols,
  diagnostics, direct callers/callees, code action titles and rename previews. Twelve server
  entries cover Rust, Python, JS/TS, Go, C/C++, Java, C#, Lua, PHP, Bash, JSON and YAML. A new
  server starts per query; the client never applies edits or executes returned commands.
- `crowbot trust status|allow|revoke` for projects with or without local settings. Granting trust
  requires an interactive confirmation. `/verify` previews checks. Opt-in `verify = "auto"`
  picks the first matching trusted profile for Rust, JS/TS, Python, Go, CMake or .NET.
- `/memory` stores project-specific notes locally. Sharing is off by default, requires explicit
  review/list and enablement, and is revoked on edits. Review is tied to the ordered notes by
  digest. Common credentials are rejected heuristically; notes are not encrypted.
- `/cache` reports provider hits and local cache state. Explicit clear/prune handles recognized
  model and decompiler cache files, excluding linked entries and Zword stores. Rebuild refreshes
  the in-process symbol index. `[cache]` controls maintenance, not provider caching.
- `crowbot benchmark`, `/benchmark`, `make benchmark` and nine individual offline suite targets.

### Changed and fixed

- Context and compaction tails scale with the model's available window after reserving output
  and fixed prompt bytes. Complete same-path re-reads can use a smaller delta against a retained
  verbatim base. Normal request masking and deltas do not alter summaries or the session log.
- Presets optionally route by task or tier using economy, balanced, performance or quality
  strategies. Manual remains the default; no models outside the preset are selected.
- Proven independent neighboring calls may run concurrently. Conflicting groups are checked in
  sequence. Successful modifying calls, including child edits, can trigger configured verification
  without Git snapshots. This is based on tool effects, not an exact filesystem comparison.
- Disconnected MCP calls retry once only when unsent or still read-only. Ambiguous writes report
  the uncertain outcome rather than replaying. Structurally incompatible tool schemas are skipped.
- Child processes filter inherited Crowbot and GitHub credentials; explicit child values still
  work. Bounded capture drains both pipes, tracks totals and rejects incomplete results where
  required. Selected HTTP and external tool results are bounded; the vendored cffetch fallback
  still buffers whole bodies. These controls are not process isolation.
- Hashed project paths separate sessions and snapshots. Legacy sessions require matching headers;
  legacy undo stores are not migrated. Checkpoint restore reads and validates the saved prefix.
  Compiled search patterns and per-root symbol indexes use bounded caches.

### Verification

- Windows x64 `target/release/crowbot.exe` rebuilt offline; `--version` returned `crowbot 0.2.0`.
  SHA-256: `cc4434b29ed492d66b988c00566c99319f1b0851d15b0cccb8b3ed1a1e45d78a`.
  Checked local commands with a temporary home. The installed copy was not replaced.
- Formatting and `cargo clippy --locked --all-targets -- -D warnings` clean. Library: **665
  passed**. Real CLI against fakes: **73 e2e passed**, **4 battery tests passed, 2 ignored**.
  Included process restart with an exhausted budget, noninteractive trust refusal and memory
  review. LSP protocol tests used mocks, not installed language servers. No paid runs.
- One local release benchmark run, one warm-up and nine timed samples per row. These synthetic
  input/output byte counts are **not** comparisons with the previous build, billed tokens or cost.

| Workload | Median | Fixture / result |
|---|---:|---|
| Context | 0.6041 ms | 257 messages; tool bodies 1,315,712 → 22,812 bytes (98.27% smaller) |
| Search | 6.2478 ms | 32 files, 16,384 matches |
| Startup components | 0.8505 ms | 25 tool schemas; excludes process launch |
| MCP discovery | 0.2772 ms | 128 synthetic schemas → discovery helper; 24,997 → 685 bytes (97.26% smaller) |
| Symbols, cold / warm | 2.4889 / 0.3654 ms | 4,096 declarations; fresh vs reused index |
| Session load | 2.7115 ms | 257 messages, 1,448,779 bytes |
| Render | 2.7109 ms | 191 lines at width 80 |
| Serialize | 0.3879 ms | 83,336-byte request |
| Output cleanup and tail | 2.1951 ms | 868,360 → 51,191 bytes |

## 2026-12-30 — Earlier workspace changes

### Added

- **Session profiling.** `/stats` and `crowbot stats` report recorded tokens, estimated cost,
  approximate request sizes, omitted tool bytes and per-tool timing. `--turns` adds reply details.
  Optional metadata in session JSONL stays out of chat requests and the `--json` stream.
- **Dynamic MCP discovery.** Above 20 mode-visible MCP entries, `mcp_discover` loads up to six
  schemas per page, retaining 20 selections. Resource-only servers can skip `tools/list`.
- **Relevant context.** Older results for explicitly named paths, recent unresolved errors and
  task progress share up to 32 KiB within the 200,000-byte soft budget. Eligible identical
  results are kept only once. The newest tool turn and saved transcript stay intact.
- **`symbols`.** Incremental declaration lookup and overview for Rust, Python, JavaScript and
  TypeScript in the main and explore agents. Uses line patterns, not a language server.
- **Task continuation and conversation checkpoints.** `/tasks` and `crowbot tasks` read saved
  progress. `/tasks continue` asks the agent to resume. `/checkpoint save`, `list` and `resume`
  bookmark and fork a conversation without restoring files, replaying commands or switching
  permission mode. Bookmarks require the original session log. Open tasks carry through compaction.
- **Background shell jobs.** `bash` accepts `background: true`; the new `bash_job` tool lists,
  reads and kills jobs. Process-group/Job Object control lives in `src/io/proc/`, job state in
  `src/live/jobs.rs`, and data/tool files for `bash_job` and the new `bash_stop_ms` limit.
- **Native zword tool.** A catalog-driven `zword` tool (`src/tools/zword.rs`,
  `data/tools/zword.toml`, `data/tools/zword.md`, generated schema) covers decompilation, function lookup,
  xrefs/callers/callees, string/byte/constant/instruction search, metadata, emulation and
  inspection. It uses a crowbot-owned store (`~/.crowbot/cache/zword`). `decompile` now prefers
  `zword` when it is on `PATH` and falls back to kuna.
- **Obscura web fetching.** `webfetch` was renamed to `obscura`; when the `obscura` binary is on
  `PATH` it renders pages with it (`fetch --dump markdown`), otherwise it falls back to the
  existing cffetch path. Added `[tools.obscura_timeout_secs]` and permission/card/agent/forum
  updates. Permission rules now use `obscura`.
- **GitHub search tool.** `github_search` wraps GitHub's REST search API for repositories, code,
  issues/pull requests, commits and users. Results are rendered compactly with URLs, pagination
  and a configurable limit; `GITHUB_TOKEN`/`GH_TOKEN` enables code search and raises rate limits.
  Added the `github` permission (allowed by default and in PLAN), the explore subagent tool,
  `data/endpoints.toml` origin/endpoint, and data/tools/github_search.*.
- **`crowbot doctor` and `/doctor`.** Reports version/platform, home, project, user/project config
  and trust state, auth status, mode and rule count, shell, git, optional local tools, MCP server
  state, and update state (including the last update error).
- **`crowbot update --check`.** Fetches the newest release and reports whether this build is up to
  date or a newer release is available, without downloading or installing.
- **MCP resources and prompts.** Servers that advertise `resources` or `prompts` at handshake are
  listed (paginated) and exposed as read-only `<server>__resource_<name>` and
  `<server>__prompt_<name>` tools; prompt arguments become a JSON schema. Restarts re-list them,
  and tool/status/test paths cover them.
- **Context tool-result byte budget.** In addition to age-based masking, older large tool results
  within the recent turns are stubbed until total tool-result bytes fit
  `context.tool_results_budget_bytes`; the newest turn stays verbatim.
- **Better local search.** `grep` gains `literal` (fixed-string) and `multiline` modes (with
  escaped newlines in hits), and a native `ast_grep` tool wraps ast-grep structural patterns when
  ast-grep is on PATH; the explore subagent gets both search tools.
- **Clearer permission denials.** Denied calls now say whether a permission rule, the mode lock,
  or both refused them, while keeping the existing "Not allowed by the user's permission rules"
  message prefix.
- **Searchable `/resume` picker.** Typing filters sessions by first prompt; Backspace edits the
  filter and the picker title shows it.
- **Mode-pruned tool schemas.** Tools a mode cannot use are omitted from that mode's request
  tool list (`WireCache` per mode in `Registry`):
  - `hidden_tools` in `data/modes/*.toml`: PLAN hides `fs`, `bash_job`, `forum_post`;
    MANUAL and AUTO hide `plan_exit`.
  - Mutating MCP tools are hidden in modes whose locks deny `mcp_write` (PLAN); read-only MCP
    tools remain.
  - Compaction requests use the same filtered list as normal requests.
- **Old tool-result masking.** Results older than `context.keep_tool_turns` and larger than
  `context.mask_min_bytes` are replaced in request context with a short notice; summaries are
  built without masking.
- **Model calibration and wire cache.** `Registry::wire()`/`wire_bytes()` cache serialized tool
  definitions until tools change; token calibration uses the cached tool bytes and cheap message
  size estimates.
- **Background MCP startup.** The TUI starts MCP servers in the background while the session
  becomes usable; prompts wait for MCP readiness and notes appear when it joins. Startup failures
  are reported.
- **Stale-while-revalidate models.** A stale cached model list is returned immediately while a
  background refresh updates the cache; `models --refresh` and `crowbot models` fetch live.
- **Lazy web client.** `App` builds cffetch on first use through `io::fetch::Lazy`; the API's
  reqwest client is created at startup.
- **HTTP-date `Retry-After` parsing**, plus tests.
- **Session list index.** `~/.crowbot/...` session listing uses a `.list.json` sidecar keyed by
  file size and mtime.
- **Mixed line-ending preservation in edits.** Edited files keep CRLF/LF style.
- **MCP `tools/list_changed` support and one-time server restart/retry**, keeping MCP tools in
  sync with the registry.
- **Per-server MCP discovery questions** using `{name}` in `data/mcp_discover.toml`.
- **Release-install signature verification.** `install/install.sh` and `install/install.ps1`
  verify `SHA256SUMS.minisig` with the pinned minisign key when minisign is available; otherwise
  they warn and show the key. Tests assert the scripts contain the pinned key.
- **JSON stream start frame.** JSON output begins with `{"type":"start","v":1}`; feeds ignore it
  and goldens were updated.
- **Wayland clipboard support** using `wl-copy` when `WAYLAND_DISPLAY` is set and available.
- **Edit search budget** via `[edit.match_max_cells]` in `data/limits.toml`; similarity search
  degrades safely on huge files.
- **Compound command working-directory tracking.** `next_cwd` walks all separated/quoted commands
  and paths so `cd` behavior is correct in composed shell commands.
- **`tool_choice: "none"` for compaction requests** on the wire, with request tests.
- **Shared test fakes** under `tests/common/` and a reusable `crowbot` library target
  (`src/lib.rs`), so e2e, battery and binary code share types instead of duplicating them.
- **`make` test/golden updates** for the `--lib` test target and golden refresh flow.

### Changed

- Request preparation now decides which tool results to omit before copying their contents.
  Compaction estimates message sizes without serializing each message to JSON.
- `README.md` documents profiling, task continuation, checkpoints, symbol lookup and MCP discovery.

- **`AGENTS.md` rewritten** with the project overview, layout, exact commands and the existing
  "How code is written here" conventions.
- **Device-key pairing reuse.** Logging in again reuses a still-valid stored device key instead of
  re-pairing; covered by e2e.
- **Decompile backend abstraction** generalized so both zword and kuna use the same cache and
  error messages (`{tool} could not {action} {binary}: ...`).
- **Docs moved:** `docs/tools.md` became `data/prompts/recommended_tools.md`; empty `docs/`
  removed.
- **Tool schema and prompt data updated** for `obscura`, `zword`, `bash_job`, mode-hidden tools
  and system/recommended-tools guidance.
- **zword description trimmed:** the duplicated flag-prose section was removed; flag descriptions
  remain in the JSON schema properties.
- **Test setup:** battery tests use the library's record type directly; shared fake streams and
  fake Mobiquo servers are included by `#[path]` where needed.
- **Line endings:** repository source files kept LF; CRLF edit fixtures retained as CRLF.

### Fixed

- `/resume` now accepts individual keystrokes as well as pasted filter text. Enter on an empty
  result list keeps the picker open.

- Edited files now preserve mixed line endings instead of normalizing the whole file.
- MCP lifecycle edge cases: list-changed events, server death mid-call, restart-once retry,
  duplicate notes, and read-only vs mutating permission handling.
- Retry handling now understands HTTP-date `Retry-After` values.
- Mode-sensitive tool lists no longer show tools the mode always refuses (for example
  `plan_exit` outside PLAN and mutating MCP tools in PLAN).
- Limits/data tests are LF-safe, and missing `Default` implementations were added for test
  project fixtures.
- Release-install tests cover the pinned minisign key in both install scripts.

### Verification

- Rebuilt `target/release/crowbot.exe` (Windows x64, version 0.2.0). Verified `--version`,
  `stats --turns` and `tasks` with an empty session directory. The installed copy was not replaced.
- `cargo test --locked --lib`: **586 passed**
- `cargo test --locked --test e2e`: **71 passed**
- `cargo clippy --locked --all-targets -- -D warnings`: clean
- `cargo fmt -- --check`: clean
- `cargo test --locked --test battery`: **4 passed, 2 ignored**.

### Notes

- The `obscura` CLI was not installed in this workspace while implementing the tool, so its real
  binary path is covered conditionally; the cffetch fallback is what ran locally.
- Local tests exercised the installed `zword` 0.2.1 for zword integration tests.
- No live API smoke/battery calls were made beyond the local test suites.
