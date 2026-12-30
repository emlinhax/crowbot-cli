# Crowbot 0.2.0 — Workspace changelog, 2026-12-30

This consolidates three development batches in this Windows checkout. It describes the rebuilt
`target/release/crowbot.exe`, not a new published version. The version number stayed at `0.2.0`.
The installed CLI was not replaced. See [CHANGELOG.md](CHANGELOG.md) for the individual batches in reverse chronological order.

**What changes by default:** Crowbot sends less repeated tool output, avoids replaying uncertain
MCP writes, filters selected credentials from child processes, and records more useful session
metrics. **Spending limits, project-memory sharing and automatic verification remain off.**
Model routing stays manual unless a preset opts in.

## Upgrade notes

- **Web tool rename:** change `webfetch` references in tool lists, permissions and prompts to
  `obscura`. The external renderer is optional; the fallback streams via wreq using cffetch profiles.
- **Project storage:** new session and shadow-snapshot directories use `p_` plus a SHA-256 digest
  of the project path. Crowbot still lists older sessions whose header identifies this directory.
  Existing files were not moved. Old shadow Git stores are not migrated, so earlier file undo
  history may be unavailable.
- **Automation:** JSON streams start with `{"type":"start","v":1}`. Budget enforcement adds
  `budget` events and a `budget_limit` run outcome. A blocked headless run exits unsuccessfully.
  Optional session profiling fields stay out of the model request and JSON event stream.
- **Child credentials:** launchers strip inherited `CROWBOT_API_KEY`, `CROWBOT_SMOKE_KEY`,
  `GITHUB_TOKEN` and `GH_TOKEN`. An explicit per-child environment assignment can supply a value.
  Review any shell or MCP workflow that previously relied on inheriting one of these variables.

## New and expanded commands

Commands below also work as `crowbot <name>` unless the scope says otherwise. Reports that need
conversation data use the current saved branch in the TUI or the latest project session on the CLI.

| Command | What it does |
|---|---|
| `/dashboard` | Shows session activity, usage, tool calls and errors. |
| `/context` | Shows retained and summarized messages, compaction threshold, last input, live window use when available, and approximate system, schema, message, tool and omitted bytes. |
| `/stats [--turns]` | Reports branch usage, estimated cost, request sizes and tool timing. `--turns` adds reply details. Older logs may lack profiles. |
| `/budget` | Shows spending, remaining allowances, thresholds and live task counters. Unlike branch stats, session spending includes recorded work taken back by undo. |
| `/tasks` | Lists saved task progress. `/tasks continue` sends a new prompt from the TUI for unfinished work. |
| `/checkpoint save <name>`, `list`, `resume <name>` | TUI only. Bookmark a conversation or fork it at the saved point without restoring files, replaying commands or switching modes. |
| `/jobs [list]`, `/jobs output <id>`, `/jobs kill <id>` | TUI only. Inspect background shell jobs, read recent output or stop a job without asking the model. |
| `/agents`, `/agents stop <number>` | Lists agent kinds and recent saved task IDs, outcomes and counters. TUI also shows queued, running and stopping agents and can cancel an individual live ID. |
| `/archive list`, `/archive save <id>`, `/archive restore <id>` | Hide or restore project sessions in history, resume and `--continue` without moving or deleting the logs. Use `/history` to find IDs. |
| `/history [query]` | Searches recent project session IDs and first prompts. |
| `/review`, `/diff` | Lists recorded successful file operations or shows stored patches. Neither is a live Git diff. |
| `/export` | Prints usage and counts as JSON without transcript text or paths. |
| `/mcp` | Shows configured servers on the CLI and live server status in the TUI. |
| `/permissions [<permission> <target...>]` | Shows rule counts or checks one raw target against the active rules, mode locks and final policy. The report does not echo the target. A whole call may need additional permissions. |
| `/settings` | Displays a redacted settings summary, including withheld project settings. |
| `/cache [status]`, `/cache clear`, `/cache prune`, `/cache rebuild` | Inspects cache activity, maintains recognized local files or rebuilds the current process's project symbol index. |
| `/memory` | Reviews and manages local project notes. See the consent steps below. |
| `/verify` | Previews configured and suggested checks without running them. |
| `crowbot trust status`, `allow`, `revoke` | CLI only. Inspect or change trust for the current folder, even without a project config. Granting trust requires interactive confirmation. |
| `/doctor` | Checks the build, paths, configuration, trust, auth status, mode, shell, Git, optional tools, MCP and update state. |
| `crowbot update --check` | CLI only. Checks release availability without installing an update. |
| `/benchmark [suite]` | Runs synthetic local benchmarks without starting a model request. |

## Context, performance and model selection

- **Adaptive context.** Reserve the model's output allowance and fixed system/schema prefix first.
  The tool-result budget uses 25% of the remaining window, capped at 200,000 bytes. The recent
  compaction tail uses 20%, capped at 20,000 tokens. Reported input usage calibrates the
  bytes-per-token estimate. These are soft targets, not provider token counts.
- **Older results.** Prefer two recent tool turns, protect the newest turn from masking, and
  replace eligible older large results with short notices. Preserve up to 32 KiB of relevant
  older evidence within the budget for named paths, errors and task progress. Deduplicate
  eligible results and decide what to omit before copying large bodies.
- **Incremental reads.** For complete, numbered, single-file reads of the same path, send an
  unchanged notice or the changed range when shorter. A delta must refer to a verbatim read
  still present in that request. Partial, truncated and multi-file reads do not become bases.
  Deltas never chain. The session log and summary input keep the original content.
- **Compaction.** Summaries request `tool_choice: "none"` and use mode-filtered schemas.
  Open task reminders survive compaction. Size estimation avoids serializing every message.
- **Schema caching.** Cache serialized tool definitions per mode and take schemas and byte counts
  together. PLAN omits `fs`, `bash_job`, `forum_post`, `lsp` and mutating MCP calls. MANUAL and
  AUTO omit `plan_exit`. Hiding a schema does not replace permission checks.
- **Optional preset routing.** `routing` supports `manual`, `economy`, `balanced`, `performance`
  and `quality`. Rules can match `when.task` or `when.tier`. Classification considers compaction,
  agent kind and whole words in the latest user prompt. Unrecognized tasks skip those rules.
  Only preset-listed models are eligible. The summary model can differ from the model whose
  window determines the retained tail. Tiers are not price guarantees.
- **Startup.** The TUI connects MCP servers in the background and waits for readiness before
  sending queued prompts. A stale model catalog can be used while it refreshes. The cffetch
  client initializes on first use rather than at application startup.

## Spending and session accounting

The following are the shipped defaults in `data/defaults.toml`. To enable enforcement, copy the
`[budget]` section into `~/.crowbot/config.toml` and change `enabled` to `true`.

```toml
[budget]
enabled = false
max_cost_per_task_usd = 0.50
max_cost_per_session_usd = 5.00
max_turns_per_task = 100
max_tool_calls_per_task = 250
warning_percent = 80
on_limit = "pause"

[cache]
enabled = true
max_size_mb = 1024
retention_days = 14
```

- A task is one top-level run, including queued follow-ups, child runs and automatic summaries.
  Manual `/compact` starts its own task. Enabled limits serialize model requests within a run so
  one reply's usage is counted before the next request starts. Independent non-model work can
  still run concurrently.
- Crowbot warns at the configured threshold, checks spending before requests and tool work, and
  refuses an oversized tool batch as a whole. Each refused call still gets a matching result.
  Undelivered TUI messages return to the editor when the budget blocks a run.
- `pause` ends the current run. Send a new prompt to begin another task. `stop` blocks further
  work in that open conversation until it is reopened. Neither resets recorded session spending.
- The transcript tracks cumulative cost as entries are recorded and restores it across all
  branches on reopen. Failed summaries with reported usage are recorded without replacing the
  active summary. Resuming a child charges only its new work. Do not add child message costs to
  the parent task's reported usage a second time.
- Limits use reported usage at listed prices, not invoices. A request can exceed the remaining
  amount. Unsaved or unreported usage and concurrent independent processes can escape the totals.
  Untrusted project settings cannot disable a user's controls.

## Project trust, memory and verification

- **Trust:** `crowbot trust allow` defaults to no and requires a terminal. Trust covers future
  project settings and tools that may run project code. `crowbot trust revoke` removes the grant;
  restart open sessions to reload settings. Untrusted folders may supply model, effort and deny
  rules, not looser permissions, servers, automatic checks, cache policy or budgets.
- **Memory:** `/memory add Use LF` saves a local note. Run `/memory review` or `/memory list`,
  then `/memory on` to share that exact ordered set with the model. A bare `/memory` does not
  count as review. `/memory remove 1`, adding a note or `/memory off` revokes approval.
  `/memory clear` deletes the store. A changed digest or legacy enable flag fails closed on load.
- **Privacy:** notes are stored atomically under `~/.crowbot/memory/<project-hash>.json`, with
  an 8 KiB formatted limit. They enter interactive and headless prompts as untrusted data, not new
  permissions. TUI echo/history redact note additions and permission inspection targets. Common
  credential patterns are rejected, but notes are plain text and the detector is not exhaustive.
- **Verification:** top-level `verify = "auto"` in config selects the first matching profile only
  in a trusted project. Profiles cover Cargo, npm/pnpm/Yarn/Bun, pytest, Go, CMake and .NET.
  Explicit commands such as `verify = "make test"` remain available. A failed check can return a
  bounded output tail to the model for a limited repair loop, including after `finish`.
- **No Git dependency for checks:** successful modifying operations, including child edits, trigger
  configured verification independently of undo snapshots. Read-only calls, rejected operations
  and failed commands do not count. This uses tool effects, so a failed command that partially
  changed files may be missed.

## Tools, search and language servers

- **`lsp`:** added a native stdio JSON-RPC client with project-boundary, trust, read and shell
  checks. Up to three reusable servers are keyed by project and server configuration. Each query
  opens current contents, closes the document, uses a 30-second timeout and caps messages at 8 MiB.
  Interrupted or broken exchanges discard the process; a lost reused connection can restart once. Positions are 1-based UTF-16 columns. It is not available in PLAN or to explore agents.
- **Semantic operations:** `definition`, `references`, `hover`, `signature`, `implementation`,
  `type_definition`, `document_symbols`, `workspace_symbols`, `diagnostics`, `incoming_calls`,
  `outgoing_calls`, `code_actions` and `rename_preview`. Hierarchy results are one hop from the
  first prepared symbol. Actions show titles only; rename previews show proposed text edits to
  existing project files. `rename_apply` accepts a single-use ID for an eligible single-file
  rename, requires a prior read and explicit confirmation of a scrollable diff, and rechecks the
  exact source under a file lock before atomic save. Applied diffs appear in `/review` and `/diff`.
  Crowbot does not run commands returned by the language server.
- **Server catalog:** Rust (`rust-analyzer`), Python (`pyright-langserver`), JS/TS
  (`typescript-language-server`), Go (`gopls`), C/C++ (`clangd`), Java (`jdtls`), C# (`csharp-ls`),
  Lua (`lua-language-server`), PHP (`intelephense`), Bash (`bash-language-server`), JSON
  (`vscode-json-language-server`) and YAML (`yaml-language-server`). Servers must already be on
  `PATH`. Availability and supported operations vary; cold indexing can be incomplete.
- **Local search:** `grep` gained literal and multiline modes. `ast_grep` wraps structural search
  when ast-grep is installed. `symbols` provides heuristic Rust, Python, JS and TS declarations
  without LSP. Main and explore agents can use these searches.
- **Index reuse:** bounded caches retain up to 32 compiled matchers per pattern table and eight
  recent symbol-index roots. Project/subtree indexes use independent locks. Rebuild bypasses
  metadata stamps. A lazy background poller checks up to 1 MiB per indexed root every two seconds,
  rotating through files to invalidate even same-size changes with preserved timestamps.
- **`github_search`:** added compact, paginated REST searches for repositories, code, issues and
  pull requests, commits and users. Code search needs `GITHUB_TOKEN` or `GH_TOKEN`. Added the
  `github` permission, endpoint override and explore/PLAN support.
- **`obscura`:** uses the renderer's Markdown output when installed, otherwise streaming HTTP. Updated
  forum guidance, permissions, tool cards, prompts and agent lists for the new tool name.
- **`zword` and `decompile`:** added a catalog-driven Zword tool with generated schema for
  inspection, decompilation, functions, cross-references, search, metadata and emulation. Removed
  duplicated option prose. `decompile` prefers Zword, falls back to Kuna and shares cache/error
  handling. Crowbot's Zword store lives under `~/.crowbot/cache/zword`.

## MCP, shell jobs and tool execution

- **MCP discovery:** ask separately about servers found in other applications. With more than 20
  visible entries, `mcp_discover` pages through six schemas at a time and retains 20 recent
  selections. Resources and prompts are paginated and exposed as read-only tools. A resource-only
  server can skip `tools/list`. Catalog changes refresh the registry after `tools/list_changed`.
- **MCP reliability:** distinguish definitely unsent requests from disconnected calls with unknown
  outcomes. Retry once only when unsent or still verified read-only. Recheck hints after reconnect,
  report uncertain writes without replaying them, and avoid duplicate failure notices. Skip
  structurally incompatible schemas with a notice; this is not full JSON Schema validation.
- **Parallelism:** run proven independent neighboring calls together. Serialize conflicts and
  recheck later groups after earlier changes, so permissions and edit previews see current state.
  Independent child tasks can overlap. `task_id` accepts a compatible child session stem or prior
  call ID. Resume checks the parent, project, kind and path and takes an OS file lock. The
  sidecar persists but the lock releases on exit. Live numeric cancellation IDs are distinct
  from saved resume IDs. Stopping a child does not cancel its parent or siblings.
- **Background processes:** `bash` accepts `background: true`; `bash_job` and `/jobs` share list,
  output and kill operations. Jobs are shared with child agents. Shell process groups and Windows
  Job Objects support cleanup. Job output reads a bounded tail rather than loading an entire log.
- **Output bounds:** process capture drains stdout and stderr, counts total bytes and reports
  truncation. Complete-output callers reject partial captures. The default capture limit is 8 MiB.
  The fallback streams via wreq with cffetch profiles and detectors, without editing vendored code.
  Page bodies stop at 5 MiB with partial-output notices. Forum bodies over 8 MiB are rejected
  before parsing. Forum POSTs use explicit cookies, separate from the browser GET cookie jar.
- **Opt-in isolation:** user-only `[isolation]` runs shell and verification in disposable non-root
  Docker containers with networking disabled. Only a read-only staged copy is mounted (up to
  20,000 files and 128 MiB). There is no host-shell fallback. See the [setup guide](README.md#optional-docker-isolation).
- **Undo:** snapshot restoration runs off the input loop. Draft editing continues, new operations
  wait and quitting joins the worker without sending `/retry`. Account-based preset routing now
  receives interactive account refreshes and forgets stale state on rejection or key changes.
- **Cache maintenance:** `clear` and `prune` act on recognized catalog and decompiler files, skip
  linked entries and leave Zword stores, sessions and credentials alone. Pruning uses age and
  combined size, oldest first. Both drop current-project symbol indexes. `rebuild` checks search
  permission and creates an in-memory index. No automatic pruning or provider-cache deletion.

## Fixes, compatibility and developer tooling

- Fixed ordinary keystrokes and empty results in the searchable `/resume` picker. Updated command
  palette tests for the additional `/ex` and `/m` prefix matches.
- Indexed session summaries by size and modification time with a private `.list.json` sidecar.
  Checkpoints validate the source header and digest of the saved byte prefix, without reading a
  later append. The original log is still required.
- Preserved mixed CRLF/LF file endings during edits. Bounded fuzzy matching on large files and
  fixed shell working-directory tracking across compound commands and quoted paths.
- Permission denials distinguish a rule, a mode lock or both. HTTP retry handling now understands
  date-form `Retry-After` headers. Added Wayland clipboard support through `wl-copy`.
- Reused valid device keys during login. Updated both installation scripts to check the pinned
  minisign signature when available and warn when verification is unavailable.
- Shared the Rust library and fake chat/forum servers across tests and the battery runner.
  Updated Make test/golden flows, JSON stream fixtures, schema, permission and data tests, and
  regression coverage for MCP failures, memory review, budget exhaustion and process restart.
- Updated [README.md](README.md) and [AGENTS.md](AGENTS.md), moved recommended tool guidance to
  `data/prompts/recommended_tools.md`, and kept prompts, limits, profiles and catalogs data-backed.
- Prepared the local Windows build environment with GNU Make 4.4.1, NASM, libclang and a temporary
  Cargo wrapper for the tool paths. Used a separate integration target directory to avoid replacing
  a running debug executable, then removed that temporary directory. No installed CLI, account
  credentials or project trust settings were changed for the user.

## Verification and build artifact

| Check | First batch | Second batch | Roadmap follow-up |
|---|---:|---:|---:|
| Library tests passed | 586 | 665 | 694 |
| Real-CLI e2e tests against fakes passed | 71 | 73 | 75 |
| Fake battery-runner tests passed | 4 | 4 | 4 |
| Ignored battery tests | 2 | 2 | 2 |
| Formatting and Clippy with warnings denied | Clean | Clean | Clean |

The latest run passed **773 tests** across the three suites. The columns are successive runs,
not separate totals to add together. No paid smoke or live battery tests ran. LSP used mocked
protocol responses, not installed servers. Earlier checks exercised Zword 0.2.1; the standalone
Obscura renderer was unavailable, so the fallback was exercised instead.

- Build: `cargo build --locked --offline --release --bin crowbot` on Windows x64, Rust 1.98.1.
- Artifact: `target/release/crowbot.exe` · version output: `crowbot 0.2.0`.
- SHA-256: `8b796471236706d25d375b0f40dc56f719e0832a14a79fc79b9a69ebcfe59f2f`.
- Checked the release with a temporary `CROWBOT_HOME`: `help`, `budget`, `verify`, `memory review`,
  `context`, `archive list`, `history`, `agents`, `settings`, `permissions edit src/lib.rs`,
  `cache status`, `trust status`, `benchmark`
  and the expected CLI rejection of session-only `jobs`.

## Offline benchmark results

Run `crowbot benchmark` or `make benchmark`. Select a suite with `crowbot benchmark <suite>` or
`make benchmark-<suite>`. The nine suites produced ten measurements because `symbols` measures
both a fresh and a reused index. Each row is the median of nine samples after one warm-up on the
local Windows release build.

| Measurement | Median | Synthetic workload and observed result |
|---|---:|---|
| Context | 0.5950 ms | 257 messages; tool bodies 1,315,712 → 22,812 bytes, 98.27% smaller |
| Search | 5.7181 ms | 1,064,960 bytes in 32 files; 16,384 matches |
| Startup components | 0.7739 ms | 9 models, 3 modes, 176 rules, 25 tool schemas; no process launch |
| MCP discovery | 0.2290 ms | 128 schemas → one discovery helper; 24,997 → 685 bytes, 97.26% smaller |
| Symbols, fresh index | 2.3173 ms | 4,096 declarations; two matches |
| Symbols, reused index | 0.3462 ms | Same file and matches; 6.69× as fast in this fixture |
| Session load | 2.5095 ms | 1,448,779 bytes; 257 messages |
| Rendering | 2.5218 ms | 191 lines at 80 columns |
| Request serialization | 0.3801 ms | 258 messages, 25 tools; 84,012 bytes |
| Output cleanup and tail | 2.2934 ms | 868,360 → 51,191 bytes; retained 1,552 of 16,385 lines |

The byte comparisons are input versus output **within each synthetic workload**. They are not
before/after release comparisons, token savings, real API latency or billing reductions.

## Scope and remaining verification

- Docker was unavailable here. A stand-in verified CLI arguments, credential filtering and staged
  input, not actual container confinement. Isolation covers shell and verification processes, not
  native file tools, the model API or the entire CLI. It is disabled by default.
- The Windows language-server lifecycle test used a real subprocess with a fake protocol server.
  Multi-file, annotated and versioned renames remain preview-only. Code actions list titles only.
- Symbol watching is bounded polling, not immediate OS event delivery. Archive markers hide logs
  from discovery, not from direct filesystem access. No release was published or installed.
