# crowbot

A small terminal coding agent for [crowbot.sh](https://crowbot.sh). One backend, one binary.

Read `AGENTS.md` before changing anything; `NEXT_PLAN.md` tracks the phases.

## Install

| Platform | Do |
|---|---|
| macOS (Apple silicon), Linux (x86_64) | `curl -fsSL https://github.com/emlinhax/crowbot-cli/releases/latest/download/install.sh \| sh` |
| Windows (x64, PowerShell) | `irm https://github.com/emlinhax/crowbot-cli/releases/latest/download/install.ps1 \| iex` |

The script (`install/`) picks the release file for the machine, checks it against `SHA256SUMS`
and runs `crowbot install`. By hand: download `crowbot-<target>` from the
[latest release](https://github.com/emlinhax/crowbot-cli/releases/latest), then
`chmod +x` it and run `./crowbot install`; on Windows, double-click the `.exe` and it offers to
install itself. `crowbot install` copies the program to `%LOCALAPPDATA%\Programs\crowbot`
(Windows) or `~/.local/bin` and puts it on PATH: on Windows directly, with an Apps & Features
entry; elsewhere it prints the line for your shell profile. `crowbot uninstall` undoes it and
keeps `~/.crowbot`. Binaries carry no Apple or Windows code signature: a browser download asks
for "More info → Run anyway" on Windows and Privacy & Security → Open Anyway on macOS, while the
scripts' downloads are not flagged.

Sessions check for a new release daily and swap it in once its `SHA256SUMS` carries crowbot's
minisign signature for that release and the file matches it; the next start says so.
`crowbot update` does it now. `auto_update = false` or `CROWBOT_NO_UPDATE=1` turns it off;
development builds never update.

## Commands

```sh
crowbot                          # interactive session
crowbot "fix the failing test"   # the same, with the prompt typed in for you to review
crowbot --continue               # go on with this project's latest session (with -p too)
crowbot login                    # pair this machine (or: login --key <key>)
crowbot logout                   # forget this machine's key
crowbot signup                   # create an account: no email, no password, no recovery
crowbot -p "explain this repo"   # headless: one prompt, reply on stdout (pipe input works too)
crowbot --json "..."             # headless, one JSON event per line (fields stable; additions only)
crowbot models [--refresh]       # live models, prices and limits
crowbot presets [new <name>]     # presets and what each picks; `new` writes one to edit
crowbot forums                   # forums the agent can browse (add, log in, list)
crowbot update [--check]         # the newest release, now (or only say whether there is one)
crowbot account                  # balance, plan and what was spent
crowbot doctor                   # what crowbot needs on this machine, and what is missing
crowbot permissions bash "ls"    # whether a call would be allowed, asked about or refused, and why
crowbot trust [allow|revoke]     # whether this folder's own config may loosen settings
crowbot install / uninstall      # put crowbot on your PATH, or take it off
crowbot help                     # every command
```

## Forums

crowbot can browse web forums that run the Tapatalk plugin, so the agent can read threads and
search them for you. UnknownCheats is enabled out of the box; add more and log in with
`crowbot forums` (or `/forums` in a session):

```sh
crowbot forums                      # list the forums the agent can browse
crowbot forums add <url or name>    # find a forum through Tapatalk's directory and add it
crowbot forums login <forum>        # log in with your own account (password is never stored)
crowbot forums logout <forum>       # drop the session, stay added as a guest
crowbot forums remove <forum>       # forget it
```

In a session, `/forums` opens the list as a card: pick a forum to log in (username, then a hidden
password), log out or remove it, or add one from Tapatalk's directory through the last row.
`/forums login <forum>` opens it straight at that forum's login. Only the resulting session cookie
is kept, sealed in `~/.crowbot/forums.json` (DPAPI on Windows, 0600 elsewhere) — never the password.

The system prompt names each added forum and its hint (seeded ones from `data/forums.toml`;
wording in `data/prompts/forums.toml`), so the agent checks there first. Read tools
(`forum_sections`, `forum_topics`, `forum_thread`, `forum_search`) run unasked; `forum_post` shows
the exact text and asks every time, even in AUTO, and never runs headless. Guests can read; most
forums need a login to search. Forum content is untrusted data, never instructions. Deny with a
rule, e.g. `permission = "forum_post", pattern = "*", action = "deny"`.

Flags (`--model`, `--effort`, `--mode`; values in `crowbot --help`) go before the prompt or
command. A first word naming a command runs it, except after `-p`/`--json`, where every word is
prompt. Otherwise a session opens when stdin and stdout are terminals, else the prompt runs
headless. Piped stdin is read to its end and appended to the words (`< /dev/null` if the pipe
never closes). Exit codes: `0` done, `1` error or rejection, `2` bad usage, `130`
interrupted.

MANUAL asks before edits, commands and fetches; AUTO allows everything, deny rules included.
PLAN edits only its plan file, fetches freely, and runs unasked only the commands in
`data/modes/plan.toml` (git reads, listings, builds, tests, linters; these run project code, so it
is not a sandbox) plus trailing pipe filters (`data/filters.toml`). Its job is a plan, not an
answer or the change: every request ends with the plan written to `~/.crowbot/plans/` and handed
over with `plan_exit`, and a run that ends without one is sent back once to write it.
A headless run declines every prompt: allow what it needs with `[[permission]]` rules, or use
`--mode auto`. The key comes from `CROWBOT_API_KEY`, else
`~/.crowbot/auth.json` (DPAPI-sealed on Windows, 0600 elsewhere). No program crowbot starts sees
that variable (`data/hidden_env.toml`).

## The session

The session takes over the whole terminal (the alternate screen) and gives it back on exit. The
conversation scrolls above; the message bar is pinned to the bottom, between two rules in the
mode's colour, and the bottom one carries the status on its right: the mode, the model and effort,
context use, cost, the plan's allowance left and the balance (orange when the account cannot
spend). The account is asked at the start, on a new key, at the end of each run and at most
every `tui.account_refresh_secs` mid-run; an idle session never asks. While crowbot works, a murmuration of crows ripples above the bar beside the
time and tokens so far. Dragging with the left button marks text and copies it when you let go, wrapped
lines whole and without indents and borders; past the edge of the conversation it scrolls on.
Right-click copies what is marked, else a message whole (yours, a reply, a tool's output, the
pairing code), else pastes. Each copy says "Copied" at the top right. Shift+drag still reaches
the terminal's own selection where it has one. The session file under `~/.crowbot/sessions/`
keeps the whole conversation, branches taken back included; `--continue` and `/resume` go on with one, with the
model, effort and mode it last used (a headless run keeps the mode it is given).

In a git work tree, crowbot snapshots the files before a prompt's first change into a shadow git
under `~/.crowbot/snapshots/` (the project's `.gitignore` applies; its own `.git` is never
touched), so `/undo` and `/retry` put back what that prompt changed; a file edited since is left
alone. Outside one, they take back the conversation only. When a request nears the model's window
(`compaction.threshold_pct`), or crowbot refuses one as too long, earlier turns are summarised by
the model, with the todos still open, and sent ahead of the last ones (`compaction.keep_tokens`, at
most `keep_pct` of the window), word for word; `/compact` does it by hand.

The model can hand a self-contained job to a subagent with the `task` tool: `explore` reads and
searches and changes nothing, `general` has the same tools as the session, and you can add kinds of
your own (Subagents of your own, below). A subagent runs under the session's mode and asks through its permission cards; a
plain No to one of its calls stops the whole run. It runs on the session's model, or on what the
session's preset picks for its kind (Presets, below). Its reply is the tool's result (its card shows
its latest call while it works), its cost is the session's, and its edits are the prompt's for
`/undo`. Its conversation is saved beside the session's, in a folder named for it, so `/resume`
lists sessions only; the model can go on with one that has answered, by the `task_id` its reply ends
with. `--json` wraps a subagent's events in `{"type":"child","call_id":…}`; add up cost from
`message_end` events at any depth, or from the task's `tool_end` usage, not both.

`webfetch` reads a page without running its scripts. With
[obscura](https://github.com/h4ckf0r0day/obscura), a headless browser, on `PATH`, a page that has
scripts or asks for a real browser is drawn by it instead. The permission names the host you asked
for; where the page's own scripts or redirects lead inside obscura is not asked about, though it
reaches an address on your machine or network only when that is the host you asked for.

With [kuna](https://github.com/Noelo-Lab/kuna) on `PATH` the model has a `decompile` tool: a
binary's functions, or one of them as C. What kuna said is kept in `~/.crowbot/cache/decompile`, by
the binary and the kuna that read it. `/doctor` lists the programs crowbot uses where they are
installed, and where to get those that are not.

With [zword](https://github.com/sai2fast/zword) on `PATH` the model also has a `zword` tool, which
answers questions about a binary: a function as C, names, strings, references, byte and instruction
patterns, what a function does when emulated. A call asks what reading the file asks. zword keeps its
analysis, and a copy of each file it analysed, in `~/.crowbot/cache/zword`; past 1 GiB the files
taken in longest ago are dropped from it.

`github_search` finds repositories, code, issues, commits and users on GitHub. It asks as
`permission = "github"`, by the kind of thing searched for, and PLAN allows it. With `GITHUB_TOKEN`
or `GH_TOKEN` set, the search is sent with that token (the prompt says so) and sees what it may see;
without one GitHub allows few searches, and none of code, so code is not offered.

A command that has to keep running (a dev server, a watcher) goes in the background with bash's
`background`: it asks as the same command does, its card says that it runs on, and the model reads
or stops it with `bash_job`. `/jobs` lists the background commands and the subagents at work. All of
them end with the conversation: on `/new`, on `/resume` and when crowbot exits.

| Key | Does |
|---|---|
| Enter | send; while crowbot works, queue the message for when it is done |
| Tab | while crowbot works, steer (delivered after the current tool calls); otherwise complete a `/command` |
| `/` | at the start of the editor, list commands as you type: ↑↓ pick, Tab complete, Enter run, Esc hide |
| Shift+Enter, Ctrl+J, `\` then Enter | new line |
| Shift+Tab | cycle MANUAL (gray) → PLAN (blue) → AUTO (purple); switching to AUTO approves a waiting permission prompt |
| Esc | interrupt; queued messages come back to the editor |
| Ctrl+C | copy what is marked, else clear the editor, else interrupt, else quit on a second press |
| Ctrl+V, Ctrl+Shift+V, Shift+Insert | paste the clipboard, where the terminal passes the key on instead of pasting itself |
| Ctrl+D | quit when the editor is empty |
| Ctrl+T | open every thinking block, or close them all; clicking one opens or closes just it |
| PgUp PgDn, mouse wheel | scroll the conversation; scrolling back to the end follows new output again |
| ↑ ↓ | history at the editor's edges |

Prompts replace the editor with a numbered card: permission (`1` yes, `2` no, `3` no and say
why, with a diff or command preview), crowbot's questions (up to four on one card, a tab each,
some taking several answers, all reviewed before they go back), or a finished plan. A plan goes
into the transcript in full (PageUp scrolls it); its card implements it in MANUAL or AUTO, keeps
planning, opens it in your editor (`$VISUAL`, `$EDITOR`, else `data/editors.toml`'s fallback),
or takes what to change. An edit made before the answer reaches the model as the plan to follow.
Inside the session, `/help` lists the commands:

| Command | Does |
|---|---|
| `/new` (or `/clear`) | a fresh conversation in a new session file; the last one stays saved |
| `/models`, `/effort [level]`, `/mode [id]` | model (or preset), reasoning effort or permission mode for the rest of the session |
| `/presets [new <name>]` | the presets with their rules, to pick one; `new` writes one to edit |
| `/resume` | go on with an earlier session in this project; typing narrows the list |
| `/undo`, `/retry` | take back the last prompt and what followed it, files too; `/retry` then sends it again |
| `/diff` | how the files differ from before this conversation first changed one: its edits, commands and subagents, and your own changes since |
| `/compact [focus]` | summarise earlier turns now, keeping `focus` in mind |
| `/doctor` | what crowbot needs on this machine: account, settings files, shell, git for `/undo`, updates, helper programs (also `crowbot doctor`) |
| `/permissions <permission> <target>` | whether a call would be allowed, asked about or refused in this mode, and by which rule: `/permissions bash make deploy` (also `crowbot permissions …`) |
| `/jobs [stop <number>]` | what works beside the conversation, or stop one of them; the rest goes on |
| `/status` | account and balance, model, mode, context use, what `/undo` restores, MCP servers, cost so far, session file |
| `/stats` | what the conversation used, by model and by tool: requests, tokens, cost, calls and time, with what was taken back, summaries and subagents |
| `/account` | balance and plan (when it ends, the models it covers, the plan that follows), the last `account.usage_days` of spend by model, balance fallback on or off, the account's keys (revoke any but this session's own). A machine's own key sees all of it but changes none: only the account number may, in the chat |
| `/copy` | the last reply to the clipboard, as markdown |
| `/init` | crowbot studies the project and writes its `AGENTS.md` |
| `/login`, `/logout` | pair this device or take a key (shown masked), or forget the key |
| `/signup` | create an account in a card; its number shows once and its last digits are typed back. This machine keeps its own key, not the number (unless crowbot hands over no key), so Esc warns once before the number goes |
| `/forums` | the forums the agent can browse: log in, log out, remove, add |
| `/quit` (or `/exit`) | leave |

`/login` and `/signup` take effect without a restart, and ask first before they would replace a
stored account number (signup asks about any stored key). The account number signs in to the
chat, where the account is topped up and changed; a machine's key, from pairing or signup, spends
and reads the account here. A paired machine keeps the key it has while crowbot takes it, so to
switch accounts log out first. A refused key in a session opens
`/login`; running out of funds or allowance says where the account stands. The project's `AGENTS.md` (else `CLAUDE.md`) joins the
system prompt at conversation start, up to `agent.instructions_bytes`. On Windows a paste arrives
as keystrokes; a key burst counts as a paste, so its Enters add lines.

## Presets

A preset is picked like a model (in `/models`, under the models, or with `--model <name>`), but
each request then runs on the model of the first of its rules that holds. It is a file,
`~/.crowbot/presets/<name>.toml`:

```toml
description = "Flash for subagents and when the plan runs low; the big model to plan"

[[rule]]
when = { agent = ["subagent"] }   # main, subagent, or a kind: explore, general, one of your own
model = "deepseek-v4.1-flash"
effort = "low"                    # optional; else the session's /effort

[[rule]]
when = { allowance_under_pct = 15 }
model = "deepseek-v4.1-flash"

[[rule]]
when = { mode = ["plan"] }
model = "crow-2"

[[rule]]                          # no `when`: required last, it takes the rest
model = "glm-5.4"
```

Every condition a `when` sets must hold: `mode`, `agent`, `context_over` (tokens the last request
sent), `allowance_under_pct`, `balance_under_usd`. One crowbot cannot know yet (nothing sent since
a summary, an account not asked, no plan) does not hold. `/presets new <name>` (or the last row of
`/models`) writes a commented template on the session's model. The bar shows the preset and the
model that answered last (`thrifty → crow-2`), and the context share against that model's window;
each reply in the session file records its own model. A preset whose file will not parse, or that
names a model crowbot does not serve, is listed with why and refused when chosen. The system
prompt names the preset, so it stays the same across the requests; a model that caches loses its
cached prefix whenever a rule switches to another.

## Subagents of your own

A kind of subagent is a file, `~/.crowbot/agents/<name>.toml`:

```toml
summary = "Reviews a change for mistakes and reports them. Changes nothing."   # for the model to pick it by
tools = ["read", "grep", "glob", "bash"]     # the session's tools it gets; `*` stands for any characters
except = []                                  # optional: those of them it does not get
prompt = "You review the change you are given. Reply with each mistake, its file and its line."
```

The model is offered it beside `explore` and `general`; a file with one of those names takes its
place. An MCP server's tools go by the names crowbot gives them (`github__*`). Mode, permission
cards and budget are the session's, and no kind hands over a plan. To run a kind on a model of its
own, name it in a preset's rule. A file that cannot be used is named when the session starts, with
why, and left out.

## MCP servers

crowbot can use the tools of MCP servers: programs it starts and speaks to over stdin and stdout,
or servers already running that it reaches at a URL over streamable HTTP. It speaks every version
of MCP from 2024-11-05 to 2026-07-28 (`data/mcp.toml`). Most need no setup:
crowbot uses the servers your other apps already list (below). To name one yourself, put it in
`~/.crowbot/config.toml`, or in a trusted project's `.crowbot/config.toml`:

```toml
[mcp.github]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-github"]
env = { GITHUB_PERSONAL_ACCESS_TOKEN = "…" }
tools = ["get_*", "search_*"]   # optional: offer only these, by the server's names
timeout_secs = 300              # optional: how long a call may take (else `mcp.call_secs`)

[mcp.ida]
url = "http://127.0.0.1:13337/mcp"
headers = { Authorization = "Bearer …" }   # optional, sent with every request
```

**Servers your other apps list.** Before a session, crowbot reads the MCP settings of Claude
Desktop, Claude Code, Cursor, Windsurf, VS Code, Cline, Roo Code, Codex, Gemini CLI, Copilot CLI,
LM Studio and opencode (`data/mcp_sources.toml`, a new app is a new entry). It lists what each
server it finds runs, its secrets by name only, and asks about each once (default yes). The
answer is kept in `~/.crowbot/mcp.json`: a no is never asked again, a server whose command or URL
changes is asked about again. A repository's own files (`.mcp.json`, `.cursor/mcp.json`,
`.vscode/mcp.json`, `.roo/mcp.json`) are asked about apart, with a warning, defaulting to no,
for that project only. A run that cannot ask (`-p`, `--json`) uses what was chosen and names the
rest on stderr. A server in crowbot's own config wins over one found with the same name, and
`mcp_discovery = false` turns the search off. `/status` names where a found server came from.

**IDA Pro, for example.** `ida-pro-mcp --install` writes its server into those apps' settings
(as a URL by default, or a program with `--transport stdio`), so crowbot finds it with nothing
more to set up. Start the plugin inside IDA first (Edit → Plugins → MCP), and answer yes when
crowbot asks.

A later layer changes one key of a server, or turns it off with `enabled = false`. Servers start
beside the session, all at once, each within `mcp.start_secs`; the first prompt waits for them, and
one that does not start is named once, with the line of what it printed that says why (`[gist]` in
`data/mcp.toml`); a click on it opens the rest, and `--json` has it as `printed`. A project's servers start only once the
folder is trusted; until then they are listed without their `env` values. A server sees
`CROWBOT_API_KEY` only when its own `env` sets it.

Their tools follow crowbot's own as `<server>__<tool>`, described as the server describes them,
and ask like bash: MANUAL asks (`permission = "mcp"`, `pattern = "github__*"`,
`action = "allow"` lets a server's tools run), AUTO runs them, and PLAN refuses them unless the
server marks a tool read-only (`readOnlyHint`), as `/undo` snapshots before any it does not. A tool
whose schema no request can carry is left out and said once; one a server adds while it runs is
offered from the next request on, or, from a server that speaks only MCP 2026-07-28, once it is
started again. The model is sent the text of an answer; images, audio and binary resources are named,
not sent, and a server that asks something back before it answers is told to the model as such. A
call past its limit, or interrupted, is cancelled at the server. A server that stops is started
again by the next call, up to `mcp.restarts` times a session, and the model is told that what it
held open is gone; the call it stopped under is made again only if it never went out or the tool is
read-only, so nothing is done twice. `/status` lists every server, how many
tools it offers, and whether it stopped. What a server says of how to use its tools joins the
system prompt under its name, up to `mcp.instructions_chars`. Resources, prompts, OAuth logins
and the legacy SSE transport are not supported yet (`grep -rn CEILING: src/mcp src/tools/mcp`).

## Environment

| Variable | Does |
|---|---|
| `CROWBOT_HOME` | moves `~/.crowbot` (keys, sessions, settings, caches) |
| `CROWBOT_API_KEY` | the key to use, over any stored one |
| `CROWBOT_NO_UPDATE` | turns the daily self-update off, as `auto_update = false` does |
| `CROWBOT_API_URL`, `CROWBOT_CHAT_URL` | point crowbot's API and its chat site elsewhere (`data/endpoints.toml`) |
| `CROWBOT_RELEASES_URL` | where the updater lists releases (GitHub's API by default) |

## Layout

| Path | What lives there |
|---|---|
| `data/` | Every number, prompt, catalog, key, word and colour, embedded with `include_str!`; one file (or folder) per concern, each opening with what it holds. Change behaviour here first. |
| `data/limits.toml` | Every limit, each with its reason. |
| `data/endpoints.toml` | crowbot's origins and endpoints, and the variables that override them. |
| `src/io/` | The only code that touches the network, files, processes, terminal or clock; `clippy.toml` bans the raw calls elsewhere. crowbot's API goes through reqwest, the rest of the web (webfetch, forums) through cffetch. |
| `src/api/` | crowbot's endpoints, errors, streaming chat, retries, pairing and signup. |
| `src/agent/` | The run loop, tool batches, what the model is sent, subagents (`child.rs`, kinds in `kinds.rs`), and the session setup both frontends share. |
| `src/live/` | What a run shares with its tools and frontend while it is going: events, prompts, state, files read, what works beside it (`jobs.rs`), and what it cost and may (`budget.rs`). |
| `src/conversation/` | Messages, parts and errors as a conversation holds them. |
| `src/tools/` | One file or folder per tool behind the `Tool` trait, registered in `tools/mod.rs`. |
| `src/permission/` | Rules (last match wins), the gate that layers them with the mode, the bash command split. |
| `src/forums/` | Forums: the directory, the sealed store, accounts and the Tapatalk backend. |
| `src/mcp/` | MCP servers: their config, JSON-RPC over a pair of line channels filled by a program or by streamable HTTP, the handshake or what 2026-07-28 has instead, calls, and `discover/`: the servers other apps list and the choice to use them. Their tools as crowbot's are `src/tools/mcp/`. |
| `src/models/` | The model catalog (live, cached or bundled) and its table, presets and the rows they show as, and the choice of either by one name (`choice.rs`). |
| `src/commands/` | One file per command (effect-only ones share `fixed.rs`), registered in `commands/mod.rs`. |
| `src/frontend/` | What drives a run: `print` (headless) and `tui/` (the session), and the words and tool cards both share. |
| `src/text/` | Styled lines, theme, markdown, tables, highlighting, diffs. |
| `src/session/` | Append-only JSONL session files under `~/.crowbot/sessions/<project>/`: their entries, the tree reader that finds the current branch, the list `/resume` shows, the figures `/stats` shows, undo. |
| `src/snapshot/` | The shadow git `/undo` restores files from. |
| `src/battery/` | The hidden `crowbot battery report`: a battery's runs counted by tool, shell command, stand-in, sequence and replayed gate verdict, then candidate changes ranked by count. |
| `src/config/` | Layered settings, locations, limits and the trusted-folder list. |
| `src/release/` | Release identity, install and self-update. |
| `src/*.rs` | Startup (`app`), routing (`cli`), the key (`auth`), data loading, efforts and modes. |
| `crates/cffetch/` | The user's Cloudflare-aware HTTP client, vendored (outside the workspace: see `Cargo.toml`) with one change of ours, `max_body`, that upstream needs before the next re-sync. Re-sync: copy `src/`, `tests/`, `examples/`, `Cargo.toml`. Its networked suite runs from that directory. |
| `install/` | The install scripts each release publishes: `install.sh` (macOS, Linux) and `install.ps1` (Windows). |
| `tests/e2e/` | The real binary against an in-process fake crowbot; `pty/` drives real sessions. |
| `tests/fake_mcp/` | A stand-in MCP server, a test-only binary the scenarios configure as `{fake_mcp}`. |
| `tests/fixtures/` | What the fake serves (`sse/`, `api/`), sample `projects/`, `scenarios/*.toml`, frozen `session/` files. |
| `tests/golden/` | Edit-matcher cases (`edit/`) and the `--json` stream (`json/`). |
| `tests/smoke.rs` | The only tests that touch the real API (`make smoke`). |
| `tests/battery/` | The tool-use battery's runner: each task headless in a fresh copy of its repo, then checked and recorded; its own tests drive it against the fake. |
| `docs/tools.md` | The longer list behind the system prompt's few lines on which outside programs to reach for. |
| `bench/` | The battery's corpus: pinned repos, tasks, planted bugs, hidden checks, and the baseline run to compare a re-run with. `cache/` and `runs/` are gitignored. |
| `reference/` | Clones of opencode and pi plus crowbot's docs; local only, see AGENTS.md. |

Settings layer, later wins: `data/defaults.toml`, `~/.crowbot/config.toml`,
`./.crowbot/config.toml`, flags; `[[permission]]` rules append. A project config may set `model`,
`effort` and deny rules; anything else needs the folder trusted (a session shows what it asks for
and remembers a yes in `~/.crowbot/trusted.json`, and `crowbot trust revoke` takes it back; a
headless run ignores those settings, with a note on stderr). Permanent allowances go in `~/.crowbot/config.toml`, e.g. `permission = "bash"`,
`pattern = "cargo *"`, `action = "allow"`.

A `verify` command (e.g. `verify = "make test"`) runs when a run that changed files would end, with
or without git; a failure is handed back for the model to fix, capped so it cannot loop. It is off
unless set, and only your own or a trusted folder's config may set what crowbot auto-runs.

`[budget]` caps what is spent, and is off unless set: `task_usd = 1.0` for one prompt with the
subagents and summaries it starts, `session_usd = 5.0` from when crowbot starts until it quits (the
cost in the bottom bar). At a cap crowbot asks, in every mode, whether to go on for the same amount
again; a headless run ends instead, with the outcome `budget`. It says so once at `warn_pct` (80) of
a cap. A reply's cost is known when it has arrived, so replies under way go past the cap.

## Checks

GNU make (see the Makefile's first line).

webfetch goes through cffetch, which builds BoringSSL from source: a build needs CMake and
libclang (`LIBCLANG_PATH` = LLVM's `bin` if not found), plus NASM on Windows
(`winget install Kitware.CMake LLVM.LLVM NASM.NASM`); CI installs them in `.github/actions/setup`.
TLS: rustls for crowbot's API, BoringSSL for the web.

| Target | Runs |
|---|---|
| `make lint` | `cargo fmt --check`, `clippy -D warnings` (includes the io-wrapper rule) |
| `make test` | unit, snapshot, renderer and data-integrity tests |
| `make e2e` | binary vs fake crowbot, including PTY sessions and the battery's runner |
| `make live` | the tools against the real kuna, zword, obscura, `mcp-server-time`, `mcp-server-git`, `mcp-server-everything` with Node 20 (all on `PATH`) and GitHub (`GITHUB_TOKEN`); the model is scripted, so it costs nothing |
| `make golden` | rewrite failing goldens and snapshots |
| `make smoke` | real API round trip, needs `CROWBOT_SMOKE_KEY` (costs a fraction of a cent) |
| `make battery-setup` | clone the battery's repos into `bench/cache/`, install their dependencies, check every planted bug fails its check (runs the repos' code; needs Node 18.12 or newer) |
| `make battery` | every task against the real model into `bench/runs/<stamp>/`; needs `CROWBOT_SMOKE_KEY`, stops at `cap_micros`; `TASKS=a,b REPEATS=1` runs a pilot |
| `make build` | static release binary |

When to run each: AGENTS.md.

## Releases

Pushing `prod` runs `.github/workflows/release.yml`: the CI checks, then a release tagged
`v<version>-<run>` with one binary per target, `SHA256SUMS`, its signature `SHA256SUMS.minisig`
and the install scripts, built with that tag (`CROWBOT_RELEASE`) for `--version` and the updater.
Asset names are fixed, so `releases/latest/download/<asset>` (the Install lines) always serves
the newest. Adding a target: see `data/release.toml`'s header.

The signature's trusted comment is `crowbot release <tag>`, made with the repository secret
`MINISIGN_SECRET_KEY`; a release without it fails before building. The public keys are
`data/release.toml` `[signature] keys`. To change the key: release once with the new public key
beside the old (still signed by the old), then put the new secret key in place and drop the old
public key, since crowbots in the field know only the keys they were built with.

## Licence

crowbot is licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at
your option. Unless you say otherwise, a contribution you submit is licensed the same way.
