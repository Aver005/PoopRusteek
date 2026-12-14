<div align="center">

<img src="assets/branding/pooprusteek-256.png" width="128" alt="Pooprusteek logo">

# Pooprusteek

**Пупра́стик** · a terminal coding agent in Rust, powered by DeepSeek

Parallel chats, sub-agents, a goal loop, MCP with OAuth, several accounts
behind one router and a fully local RAG layer, in one terminal UI.

[![CI](https://github.com/Aver005/pooprusteek/actions/workflows/ci.yml/badge.svg?branch=develop)](https://github.com/Aver005/pooprusteek/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/Aver005/pooprusteek?logo=github&label=release)](https://github.com/Aver005/pooprusteek/releases/latest)
[![Downloads](https://img.shields.io/github/downloads/Aver005/pooprusteek/total?logo=github)](https://github.com/Aver005/pooprusteek/releases)
[![Stars](https://img.shields.io/github/stars/Aver005/pooprusteek?style=flat&logo=github)](https://github.com/Aver005/pooprusteek/stargazers)
[![License](https://img.shields.io/github/license/Aver005/pooprusteek)](LICENSE)
<br>
[![Rust](https://img.shields.io/badge/Rust-edition_2024-CE412B?logo=rust&logoColor=white)](https://www.rust-lang.org)
[![MSRV](https://img.shields.io/badge/MSRV-1.91-blue)](Cargo.toml)
[![TUI](https://img.shields.io/badge/TUI-ratatui-7C3AED)](https://ratatui.rs)
[![Platforms](https://img.shields.io/badge/platform-Windows%20%C2%B7%20macOS%20%C2%B7%20Linux-success)](#-install)

[**Install**](#-install) ·
[**Quick start**](#-quick-start) ·
[**Features**](#-features) ·
[**Commands**](#-commands) ·
[**Config**](#%EF%B8%8F-configuration) ·
[**/serve**](#-serving-the-gateway) ·
[**Architecture**](#%EF%B8%8F-architecture) ·
[**Roadmap**](#%EF%B8%8F-roadmap)

</div>

---

Pooprusteek is a Rust rewrite of the TypeScript
[**Poopseek**](https://github.com/aver005/poopseek). It talks to DeepSeek's web
API directly (no paid API key)[^web-api], streams answers token by token, runs
shell tools and MCP servers, and drives several conversations and background
agents at once. API keys and subscription logins live in one place:
`/accounts` holds accounts, routes, limits and secrets, and `/serve` answers
OpenAI- and Anthropic-compatible clients from the same pool.

> [!NOTE]
> Pooprusteek uses the **reverse-engineered DeepSeek web API**
> (chat.deepseek.com), not the official API-key product. It needs a session
> token and solves DeepSeek's SHA-3 proof-of-work locally. It is unofficial and
> may break when the upstream changes.

## 🧭 At a glance

| | |
|---|---|
| 🗂️ **Parallel chats** | Every chat owns a forked provider session and its own agent task. `/new`, `/chats`, <kbd>Tab</kbd> to switch, `/btw` for a side question. |
| 🧠 **Local RAG** | e5-small ONNX embeddings + stemmed TF-IDF + RRF over skills, MCP tools and your saved sessions. Offline after a one-time ~120 MB download. |
| 🔀 **Accounts and routes** | DeepSeek web, OpenAI, Anthropic, Gemini, local OpenAI-compatible servers, Claude Code and OpenCode CLIs. Ordered fallback, limits, roles. |
| 🤖 **Sub-agents and GOAL** | `task` tool and `/agent` for isolated sub-tasks, your own agents and commands from Markdown files, `/plan` for read-only planning; `/goal` runs a worker and an evaluator until the goal is met. |
| 📉 **Context ladder** | Old tool bodies are cleared, a server session is re-seeded, old steps of a long turn are folded into a summary. |
| 🔌 **MCP and skills** | stdio / HTTP / SSE, 8 config sources, OAuth with PKCE, tokens in the OS keyring. `SKILL.md` skills from a dozen agent directories. |
| 🔐 **Secrets** | Keys live in the OS keyring; config files hold references (`keyring:`, `env:`, `cmd:`, `file:`). |
| 🌐 **`/serve`** | OpenAI Chat Completions and Anthropic Messages endpoints over the same routes, with the answering account in response headers. |

## 📦 Install

<details open>
<summary><b>🪟 Windows</b></summary>

Download **`pooprusteek-setup.exe`** from the
[latest release](https://github.com/Aver005/pooprusteek/releases/latest) and
click through. No admin rights are needed. The installer adds `pooprusteek` to
PATH and the Start menu and registers an uninstaller in *Apps*; uninstalling
asks whether to delete settings and sessions too.

> [!WARNING]
> The installer is not code-signed yet, so SmartScreen may warn:
> *More info → Run anyway*.

</details>

<details open>
<summary><b>🍎 macOS (Apple Silicon) · 🐧 Linux (x86_64 / arm64)</b></summary>

```sh
curl -fsSL https://github.com/Aver005/pooprusteek/releases/latest/download/install.sh | sh
```

Installs to `~/.local/bin` and adds it to PATH. Options go after `sh -s --`:
`--dir <path>`, `--channel dev`, `--uninstall`. Linux builds need glibc 2.39+
(Ubuntu 24.04 / Debian 13 or newer). Intel Macs are not supported: ONNX Runtime
ships no prebuilt library for them.

</details>

<details>
<summary><b>🦀 From source</b></summary>

```sh
cargo install --path .   # Rust edition 2024, MSRV 1.91
```

</details>

> [!TIP]
> `/update` installs new versions into the folder you installed into, so that
> folder must stay writable by you.

## 🚀 Quick start

```bash
pooprusteek                 # the TUI
pooprusteek --acp           # ACP server (JSON-RPC over stdio, for IDEs)
pooprusteek --serve         # the TUI with the HTTP API running
pooprusteek --proxy         # the HTTP API alone, request log on stdout
pooprusteek doctor          # config layers, secrets, problems; exit 1 on errors
pooprusteek secrets list    # names and state, never values
pooprusteek trust           # confirm a project config that changes request targets
```

The first launch asks for the DeepSeek token:

1. <kbd>Ctrl</kbd>+<kbd>O</kbd> opens chat.deepseek.com; log in.
2. <kbd>F12</kbd> → **Console**, run the line shown on screen
   (<kbd>Ctrl</kbd>+<kbd>Y</kbd> copies it):
   ```js
   copy(JSON.parse(localStorage.userToken).value)
   ```
3. Paste the token into the box and press <kbd>Enter</kbd>.

If you prefer not to run code in the console, copy `userToken` from
<kbd>F12</kbd> → **Application** → **Local Storage**; the whole
`{"value":…}` record is accepted as is. API keys and subscriptions are added
later in `/accounts`.

> [!TIP]
> The first launch also downloads the embedding model (~120 MB) in the
> background and indexes saved sessions; the status bar shows progress and the
> rest of the app works meanwhile. To skip it: `/rag off` or
> `[semantic] enabled = false`.

<details>
<summary><b>DeepSeek error codes</b></summary>

| Code | Meaning | Fix |
|---|---|---|
| `CLIENT_VERSION_TOO_LOW (40005)` | DeepSeek raised the minimum client version | `/update`. If no fixed build is out, copy the `x-client-version` request header from DevTools → **Network** into `[provider] client_version`. |
| `Authorization Failed (40003)` | The token expired | `/logout` and paste a fresh one |

</details>

## ✨ Features

### 🗂️ Parallel conversations

Each chat is an isolated conversation with its own forked session, so turns
never collide. `/new` and `/chats` open and switch chats, <kbd>Tab</kbd> /
<kbd>Shift</kbd>+<kbd>Tab</kbd> cycle focus, and `/btw <question>` asks a
one-shot side question in the background. Background chats keep streaming while
you work elsewhere; the status bar counts them.

Text typed during a turn is queued and sent when the turn ends. The queue is
written to disk as you type, so a killed process does not lose it: opening the
session again puts it back into the input.

### 🧠 Local RAG

An offline semantic layer: multilingual embeddings (e5-small, quantized ONNX
via [fastembed](https://github.com/Anush008/fastembed-rs)) and Snowball-stemmed
TF-IDF, fused with Reciprocal Rank Fusion. A Russian prompt matches English
descriptions and the other way round.

```mermaid
flowchart LR
    P([Your prompt]) --> E[e5-small embedding]
    P --> K[Stemmed TF-IDF]
    E --> R{{RRF fusion}}
    K --> R
    R --> S[Skills]
    R --> T[MCP tools]
    R --> H[Session history]
    S & T --> Hint[Per-turn hint to the model]
    H --> Search["/search screen and history_search tool"]
```

- **Skills.** Every prompt is matched against the skill catalog; the top hits
  ride along as an ephemeral hint, and the model loads one with the `skill`
  tool.
- **MCP tools.** Above 12 tools the system prompt carries only a server summary
  (`playwright (25 tools)`); full definitions arrive in the hint for matched
  tools or through `tool_search`. Without embeddings it falls back to lexical
  search, and with RAG off the full schemas come back.
- **History.** Saved sessions are chunked, embedded and stored in
  `data_dir/semantic/history.json`. `/search` opens a search screen (sort, role
  filter, one hit per session); the model can use `history_search` itself.

`/rag` shows the status, `/rag on|off` switches it, `/rag reload` re-checks the
model and re-embeds everything. Retrieval quality is tracked by an MRR eval:
skills **0.927**, MCP tools **0.836**[^mrr].

### 🔀 Accounts, routes and limits

The built-in DeepSeek web client is the default. `/accounts` (the old name
`/providers` still works) holds the rest:

| Kind | What it is |
|---|---|
| API accounts | OpenAI Chat Completions, Anthropic Messages, Google Gemini, any local OpenAI-compatible server. The key is a reference, never a literal in the shared file. |
| CLI subscriptions | Claude Code and OpenCode, each with its own login folder if you want. The CLI runs as a plain model: your tools, your approval prompts, our loop. |
| Routes | An ordered chain of accounts. The next step is tried only for the reasons the route names (`rate_limit`, `quota`, `spend_cap`, `overloaded`, `timeout`, `server_error`, `auth`) and only before the first visible chunk. |
| Roles | `main`, `title`, `summary`, `evaluator`: chat titles, `/compact` and the GOAL evaluator each use their own route. |
| Limits | Windows from response headers or the CLI's own events, each with its age and source. `soft_pct` moves an account down, `hard_pct` takes it out, `switch_at_pct` switches before the wall. |

```mermaid
sequenceDiagram
    autonumber
    participant Chat
    participant Router as RoutedProvider
    participant A as claude-work (CLI)
    participant B as openai-work (API)
    Chat->>Router: turn
    Router->>A: request
    A-->>Router: 429 rate_limit, nothing streamed yet
    Note over Router: on = [rate_limit, ...]<br/>so step 2 is allowed
    Router->>B: same request
    B-->>Router: first chunk
    Router-->>Chat: stream + route seam in history
```

<details>
<summary><b>Two subscriptions of one kind, step by step</b></summary>

1. `/accounts`. If the gateway is off, press <kbd>Enter</kbd> (or <kbd>a</kbd>
   to add straight away) to enable it. Existing `[[providers]]` and the
   DeepSeek token become accounts and a `main` route.
2. <kbd>a</kbd> opens the wizard. Choose **Claude Code** (or OpenCode).
3. Give it a name you will recognise, e.g. `Claude work`.
4. Choose **Own login folder**. The wizard shows the folder under
   `~/.pooprusteek/accounts/<id>` and the login command.
5. Repeat for the second subscription with another name. A shared login is
   possible, but signing out in one place may log the other out.
6. Run the login command (`claude auth login` / `opencode auth login`) in a
   normal terminal, then press <kbd>u</kbd> on the account if it still needs
   attention.
7. <kbd>Tab</kbd> to routes: both accounts are steps of the main route; move or
   remove steps with <kbd>K</kbd> / <kbd>J</kbd> / <kbd>x</kbd>.
   <kbd>Tab</kbd> again for roles.

</details>

`/pin <account>[/model]` keeps one chat on one account without touching the
global route; `/pin off` clears it. When a turn changes accounts, a route seam
appears in the history. `/usage` shows calls, failures, fallbacks, tokens and
cache share per account over 24 hours.

> [!IMPORTANT]
> **Subscriptions and their terms.** Claude is supported only through the real
> Claude Code CLI: its token is not read, its usage endpoint is not called, and
> `cli:claude` is not served to other clients. Direct subscription tokens for
> other providers are opt-in behind an explicit warning, since using them may
> break the provider's terms. All `cli:*` accounts are excluded from `/serve`.

> [!CAUTION]
> **Not verified in this release.** CLI adapters were tested against a scripted
> stand-in (`pooprusteek mock-cli`); two real logins of one CLI were never run
> side by side, and the real CLIs ran only on Windows. Codex works with a
> direct token only, not as a plain model. Treat the first real subscription
> as a check.

### 📉 Context ladder

Long sessions are kept inside the window by three steps, each switched on by
`[context] auto_compact` and measured against the usable window (window minus
the reserve for the answer):

```mermaid
flowchart TD
    S([Before every step]) --> U{Window used}
    U -- "≥ 70%" --> R1["Rung 1: clear old tool bodies,<br/>spill them to disk for read_file"]
    U -- "≥ 90%, server-side history" --> R2["Rung 2: start a fresh DeepSeek session,<br/>re-seed it with the local history"]
    U -- "≥ 85%, still full" --> R3["Fold old steps of this turn<br/>into a summary"]
    M(["/compact 1|2|3"]) --> C["Summarise earlier turns"]
```

The window of an API account is measured from the usage the server reports for
the last call, plus an estimate of what was appended since. Folding keeps the
task and the most recent steps verbatim; `/compact` does the same across turn
boundaries when you ask for it.

### 🤖 Sub-agents and 🎯 GOAL mode

The model spawns sub-agents with the `task` tool and you with `/agent <task>`.
A sub-agent runs in the foreground by default (only its conclusion comes back
into your turn) or detached with `background: true`. Its tools ask for approval
the same way the parent's do. `/agents` lists them and stops them.

**Your own agents** are Markdown files in `.pooprusteek/agents/`,
`.claude/agents/` or `.opencode/agent/` (in the project or in your home
folder; the project copy wins). The header gives `name`, `description` and an
optional `tools` list — Claude Code names such as `Read, Grep, Bash` are
understood — and the body is the agent's role. The model picks one with
`task agent=<name>`; any other tool is refused to it.

**Plan mode** (`/plan`) lets the agent read and propose but not change:
`write` and `edit` are refused, every shell command asks even if it is
whitelisted, and the footer shows `plan`. Sub-agents inherit it. `/plan` again
switches it off.

`/goal` arms a two-agent loop: a worker pursues the goal, a separate evaluator
judges whether it is met and returns concrete fixes until it passes. Sessions
are swapped after repeated failures to get out of dead ends.

### 🛠️ Tools, 🔌 MCP and 🧩 skills

<details>
<summary><b>Built-in tools (19)</b></summary>

| Tool | Purpose |
|---|---|
| `bash` / `powershell` | Shell commands: foreground, background, interactive PTY |
| `shell_output` · `shell_input` · `shell_list` · `shell_kill` | Talk to background and interactive processes |
| `read_file` · `edit` · `write` | Files; every edit is checkpointed for `/undo` |
| `grep` · `glob` | Search file contents by regex and paths by mask; respect `.gitignore`, never ask for approval |
| `web_fetch` | Fetch a URL; HTML comes back as Markdown, long pages in parts. No web search |
| `todo` · `timer` · `question` | Plan tracking, delayed wake-ups, asking you |
| `task` | Sub-agent |
| `skill` · `tool_search` · `history_search` | Semantic lookups over skills, MCP tools and past sessions |

Measured on 2026-12-14 in `src/tools/registry.rs`. On Windows `bash` is Git
Bash (`bash.exe` on PATH outside system folders, or the one next to `git.exe`).

</details>

- **Approval.** Every tool call asks unless a `/whitelist` rule allows it.
  `/jobs` and `/ps` list, kill and prune background jobs; persistent jobs such
  as dev servers survive turns with an idle TTL.
- **MCP** over stdio, HTTP and SSE, discovered from 8 sources (own, project,
  global, Claude Desktop, Claude CLI, VS Code, Cursor, OpenCode). `/mcp add`
  takes a JSON config, a wizard or a one-liner; `/mcp auth` runs the
  RFC 9728 / 8414 / 7591 + PKCE flow and keeps tokens in the OS keyring.
- **Skills** are `SKILL.md` instruction sets found in `.skills/`,
  `.claude/skills/`, `~/.agents/skills/` and the Cursor, Windsurf, Cline and
  Codex directories. `/skills` pins one into the system prompt, or the matcher
  suggests it per prompt.
- **Your own commands** are Markdown files in `.pooprusteek/commands/`,
  `.claude/commands/` or `.opencode/command/` (project or home). `review.md`
  becomes `/review`; `$ARGUMENTS` and `$1`…`$9` take what you type after it,
  and the expanded text goes to the model as your message. Built-in commands
  always win a name clash.

### 💅 Terminal UX

Markdown with syntax highlighting, a header and footer line, a boxed input, a
30-column side panel (<kbd>Ctrl</kbd>+<kbd>B</kbd>), two home screen styles,
a full-screen `/resume` picker, `@file` mentions, drag-and-drop attachments,
Markdown export and import, and a Catppuccin Mocha theme. Logs go to a file in
the data dir, never over the screen.

## ⌨️ Keys

| Keys | Action |
|---|---|
| <kbd>Enter</kbd> | Send. During a turn, plain text is queued; `/commands` and GOAL setup are not |
| <kbd>Shift</kbd>+<kbd>Enter</kbd> | Newline |
| <kbd>Tab</kbd> / <kbd>Shift</kbd>+<kbd>Tab</kbd> | Next / previous chat |
| <kbd>Esc</kbd> | Cancel generation · cancel GOAL setup · return the queue to the input · when idle, go home (the chat stays in `/resume`) |
| <kbd>Ctrl</kbd>+<kbd>C</kbd> | Cancel generation · in a chat, go home · on the home screen, quit |
| <kbd>Ctrl</kbd>+<kbd>L</kbd> | Redraw and jump to the latest message |
| <kbd>Ctrl</kbd>+<kbd>B</kbd> | Side panel on / off (`/panel on\|off\|auto`, saved in `[ui] panel`) |
| <kbd>Ctrl</kbd>+<kbd>A</kbd> | Select all input |
| <kbd>Ctrl</kbd>+<kbd>T</kbd> | Retype the input in the other keyboard layout: `ghbdtn` ⇄ `привет`; again to undo |
| <kbd>Ctrl</kbd>+<kbd>V</kbd> · <kbd>Shift</kbd>+<kbd>Insert</kbd> · right click | Paste (read from the clipboard directly, also in the Windows console) |
| <kbd>↑</kbd> / <kbd>↓</kbd> | Input history / scroll |
| <kbd>PgUp</kbd> / <kbd>PgDn</kbd> | Scroll history |

The home screen comes in two styles (`/landing` or `[ui] landing`): **center**
puts the input in the middle with recent sessions below, **sheet** is a
frameless page with session chips. <kbd>↓</kbd> / <kbd>↑</kbd> move the session
cursor, <kbd>Enter</kbd> or the session number opens it, typing wins over
navigation.

## 💬 Commands

<details open>
<summary><b>Chat and sessions</b></summary>

| Command | Description |
|---|---|
| `/new` · `/chats` | New parallel chat · switch chats |
| `/btw <question>` | One-shot background side question |
| `/search [query]` | Semantic + keyword search over saved sessions: sort (<kbd>s</kbd>), role filter (<kbd>r</kbd>), one per session (<kbd>u</kbd>), <kbd>Enter</kbd> opens |
| `/clear` · `/home` | Clear history · home screen |
| `/compact [1\|2\|3]` | Summarise history to shrink the context |
| `/reset` · `/last` | Reset the session · open the most recent one |
| `/load <id>` · `/resume` (`/sessions`) · `/session` | Load a session · pick one (this folder, <kbd>Tab</kbd> for all) · current session info |
| `/delete [id]` · `/delete-local [id]` | Delete sessions on the account and locally, or locally only |
| `/export [path]` · `/import <path.md>` | Markdown export / import |
| `/cwd` (`/cd`, `/move`) `<path>` | Change the working directory |
| `/attach <path…>` | Attach files to the next message |

</details>

<details>
<summary><b>Accounts, routes and secrets</b></summary>

| Command | Description |
|---|---|
| `/accounts` · `/providers` | Accounts, routes and limits. <kbd>a</kbd> add, <kbd>Enter</kbd> details, <kbd>Space</kbd> enable, <kbd>e</kbd> limits and favourites, <kbd>d</kbd> remove, <kbd>r</kbd> main route, <kbd>h</kbd> decision history, <kbd>u</kbd> rebuild |
| `/accounts add` · `/accounts enable` | Add-account wizard · turn the gateway on |
| `/routes` · `/roles` | The same screen on route chains or role routes |
| `/pin <account>[/model]` · `/pin off` | Keep this chat on one account · clear |
| `/usage` | Per-account calls, failures, fallbacks, tokens, cache share (24 h) |
| `/providers add …` · `/providers tools <name> <native\|prompt>` | One-line add · how an account declares tools |
| `/models [id]` | Pick a model from the account's live list |
| `/secrets` · `/secrets set\|rm <name>` · `/secrets bind <ref> <host>` | Secret names and state · store or delete one · trust a key for a project host |
| `/doctor` | Where every value came from, which secrets resolve, what the project layer holds back |

</details>

<details>
<summary><b>Agents and tools</b></summary>

| Command | Description |
|---|---|
| `/agent <task>` · `/agents` | Launch a sub-agent · list and stop agents |
| `/goal` | Toggle the worker / evaluator loop |
| `/plan [on\|off]` | Plan mode: read and propose, no `write`/`edit` |
| `/jobs [list\|kill <id>\|prune]` · `/ps` | Background jobs |
| `/tools` · `/whitelist` | List tools · approval rules |
| `/undo` | Revert the last file edit |
| `/mcp [add\|auth\|ttl <s>\|reload]` | MCP servers |
| `/skills [enable\|disable <name>]` | Skills |
| `/rag [on\|off\|reload]` | Semantic matching |

</details>

<details>
<summary><b>Server, settings and misc</b></summary>

| Command | Description |
|---|---|
| `/serve [on\|off\|api <openai\|anthropic>]` · `/server <port>` | HTTP API server · its port |
| `/rate <ms>\|<N>/min\|off` | Rate limit between requests |
| `/retry <N\|on\|off\|-1>` | Retries on API failure (`-1` is unlimited) |
| `/update [channel stable\|dev]` · `/autoupdate [on\|off]` | Self-update · startup check |
| `/panel` · `/landing` · `/themes` | Side panel · home style · colour themes |
| `/debug [on\|off]` | Debug log in `.dev/debug.log` |
| `/help` · `/version` · `/quit` | Help · version · exit |

</details>

## ⚙️ Configuration

The shared config is `~/.pooprusteek/config.toml` on every platform. The old
location is read once, on the first start after upgrading.

| | Linux | Windows | macOS |
|---|---|---|---|
| Shared config | `~/.pooprusteek/config.toml` | `%USERPROFILE%\.pooprusteek\config.toml` | `~/.pooprusteek/config.toml` |
| Old config (migration only) | `~/.config/pooprusteek/config.toml` | `%APPDATA%\pooprusteek\config.toml` | `~/Library/Application Support/pooprusteek/config.toml` |
| Data, cache, model | `~/.local/share/pooprusteek` | `%LOCALAPPDATA%\pooprusteek` | `~/Library/Application Support/pooprusteek` |

The data folder is the non-roaming one on purpose, so the ~120 MB model does
not travel between machines. Details:
[`.memories/reference/CONFIG.md`](.memories/reference/CONFIG.md).

```mermaid
flowchart LR
    G["~/.pooprusteek/config.toml<br/>shared layer"] --> M((merged config))
    P[".pooprusteek/config.toml<br/>project layer, untrusted"] -- "overrides by key;<br/>accounts and routes by id" --> M
    P -. "new request targets wait for<br/>pooprusteek trust" .-> T[trust]
    K[(OS keyring)] -- "keyring:global/name" --> M
```

The project layer is searched upwards from the launch folder to the git root.
Because it can be committed, it holds references, not secrets: a project
account gets a key only for a host you confirmed (`pooprusteek secrets bind`),
and changes to where requests go wait for `pooprusteek trust`. `--config <file>`
replaces both layers for one run; `--data-dir <dir>` moves sessions, logs and
the index.

A secret field is one of `keyring:global/name`, `env:NAME`,
`cmd:["op","read","…"]` (no shell; shared layer only), `file:/path` (shared
layer only) or `none`. On first start plain-text keys move into the keyring
with a write, read-back and compare; if the keyring is unavailable nothing
changes and `pooprusteek doctor` says why.

<details>
<summary><b>Example: accounts, a route and roles</b></summary>

```toml
[gateway]
schema = 1
enabled = true

[provider]                       # the built-in DeepSeek web client
token = "keyring:global/deepseek-token"
model = "deepseek-chat"

[[accounts]]
id = "openai-work"               # never changes; routes and secrets point at it
label = "OpenAI (work)"          # safe to rename
provider = "openai"              # openai | anthropic | gemini | custom
base_url = "https://api.openai.com/v1"
secret = "keyring:global/openai-work"
model = "gpt-5.5"
favorites = ["gpt-5.5", "your-cheap-model"]

[[accounts]]
id = "claude-work"
label = "Claude Code (work)"
provider = "cli:claude"          # the real Claude Code CLI; no token here
home = "~/.pooprusteek/accounts/claude-work"

[[routes]]
id = "coding"
switch_at_pct = 90
on = ["rate_limit", "quota", "overloaded", "timeout", "server_error", "auth"]
steps = [
  { account = "claude-work", model = "claude-opus-5-5" },
  { account = "openai-work" },
]

[roles]
main = "coding"
title = "cheap"                  # chat titles
summary = "cheap"                # /compact
evaluator = "cheap"              # GOAL evaluator
```

The full annotated schema is [`config.example.toml`](config.example.toml).
Other sections keep their old names: `[ui]`, `[agent]`, `[semantic]`,
`[context]`, `[instructions]`.

</details>

<details>
<summary><b><code>doctor</code>, <code>secrets</code>, <code>trust</code></b></summary>

```bash
pooprusteek doctor [--json] [--origins]   # layers, sources, secrets, problems
pooprusteek secrets list                  # names and state, never values
pooprusteek secrets set openai-work       # value from stdin or a hidden prompt
pooprusteek secrets test                  # write, read back, delete
pooprusteek secrets rm openai-work
pooprusteek secrets bind keyring:global/openai-work api.openai.com
pooprusteek trust [--yes] [--revoke]      # confirm this project's config
```

`doctor` names references without printing values, says whether each resolves,
where every setting came from, what the project layer holds back and which
files other users can read. `trust` records the SHA-256 of the project file;
editing the file asks again.

</details>

> [!WARNING]
> **Upgrading moves the config and the data dir.** After the first start the
> old `%APPDATA%` / `~/.config` file is only a rollback copy. Sessions,
> history, `mcp.json`, checkpoints and exports are copied; the embedding model
> is downloaded again.

> [!CAUTION]
> **What the keyring does not protect against.** It keeps keys out of files,
> backups, commits, logs and the model's casual reads. It does not stop another
> process running as you. An agent with `bash` has your rights: it can call
> `secret-tool`, `security find-generic-password` or `cmdkey` and read the same
> keyring. `env:` is weaker still, since child processes inherit it.

## 🌐 Serving the gateway

`/serve` (or `--serve`; `--proxy` without the TUI) exposes the same accounts on
`127.0.0.1:7667` by default. Two dialects are available, chosen with
`/serve api openai|anthropic` or `[server] api`:

<table>
<tr><th>OpenAI</th><th>Anthropic</th></tr>
<tr>
<td>

```bash
curl http://127.0.0.1:7667/v1/chat/completions \
  -H "Authorization: Bearer $KEY" \
  -H "Content-Type: application/json" \
  -d '{"model": "auto/main",
       "messages": [{"role": "user",
                     "content": "hi"}]}'
```

</td>
<td>

```bash
curl http://127.0.0.1:7667/v1/messages \
  -H "x-api-key: $KEY" \
  -H "Content-Type: application/json" \
  -d '{"model": "auto/main",
       "max_tokens": 1024,
       "messages": [{"role": "user",
                     "content": "hi"}]}'
```

</td>
</tr>
</table>

- Models are `auto/<route>` and `<account>/<model>`; anything else is 404
  without touching an upstream.
- A stream is held until the first text, tool call or finish, so a failure
  before that is a real status (`429` + `Retry-After`, `502`, `503`, `504`;
  the Anthropic dialect answers `529` for an overloaded upstream). After the
  first byte an error is a frame in the stream.
- `x-pooprusteek-account`, `-model`, `-route`, `-fallback` and
  `-fallback-reason` name who answered. `GET /v1/pooprusteek/status` reports
  accounts, limits and recent decisions behind the server key.
- The Anthropic dialect takes text, `tool_use` and `tool_result` blocks and
  refuses images and documents with 400.
- `cli:*` accounts are never listed or selected.

The server key (`[server] api_key`) is a reference too; `doctor` warns when the
server listens beyond loopback without one.

## 🏗️ Architecture

One `tokio::select!` loop owns the UI. Each turn runs in a spawned task and
talks to the app only through `AppEvent`s tagged with a `ConversationId`, so a
background chat never writes into the focused one. ONNX embeddings and the
SHA-3 proof-of-work run on blocking threads.

```mermaid
flowchart TB
    subgraph App["App · one select! loop"]
        UI[TUI render<br/>reads, never mutates]
        Conv[Conversations<br/>messages · forked provider · agent task]
    end
    Conv -- TurnSpec --> RT["AgentRuntime::spawn"]
    RT --> Loop[run_agent_loop]
    Loop -- AppEvent --> Conv
    Loop --> Tools[ToolRegistry]
    Loop --> Sem[SemanticService<br/>skills · MCP tools · history]
    Tools --> MCP[MCPManager<br/>stdio · HTTP · SSE · OAuth]
    Loop --> GW[RoutedProvider]
    GW --> DS[DeepSeek web<br/>PoW + SSE]
    GW --> API[OpenAI · Anthropic · Gemini]
    GW --> CLI[Claude Code · OpenCode CLI]
    Serve["/serve<br/>OpenAI · Anthropic"] --> GW
```

<details>
<summary><b>Source tree</b></summary>

```
src/
├── main.rs        entry point, flags, subcommands (secrets, doctor, trust, harness)
├── app/           coordinator: conversations, event loop, runtime, keys, goal, screens
├── agent/         agent loop, sub-agent runner, tool-call parser, repeat guard
├── context/       compaction ladder: prune, session reset, step folding, /compact
├── gateway/       accounts, routes, roles, routed provider, API and CLI backends, limits
├── provider/      DeepSeek web (auth, PoW, SSE), OpenAI / Anthropic / Gemini clients
├── secrets/       keyring store, references, resolver, redaction
├── config/        layered config, paths, save queue, migration
├── semantic/      embedder, hybrid index, corpora, history store, evals
├── tools/         shell, PTY processes, files, skill / tool_search / history_search
├── mcp/           MCP clients, transports, discovery, OAuth
├── server/        /serve: transport, OpenAI and Anthropic dialects
├── harness/       headless runs, scenarios, mock provider and CLI, mining
├── tui/           ratatui views, widgets, theme, markdown
├── commands/      slash commands, one file each
├── skills/        skill discovery and injection
├── acp/           Agent Client Protocol server
└── cli/           secrets, doctor, trust, @file mentions
```

</details>

> [!TIP]
> The repository ships a knowledge base for contributors and agents in
> [`.memories/`](.memories/INDEX.md); start at `INDEX.md`.

## 🧪 Development

```bash
cargo build                          # debug
cargo build --release                # LTO, one codegen unit, stripped
cargo test --bin pooprusteek         # 2181 tests on 2026-12-14, no network
cargo clippy --bin pooprusteek -- -D warnings
cargo test --bin pooprusteek semantic::eval -- --ignored --nocapture   # MRR evals
```

Agent behaviour has its own gate: the headless harness drives real turns
without a terminal and answers every approval from a policy. Mock scenarios
run against a scripted endpoint:

```bash
pooprusteek mock-provider --port 18811 --script sandbox/mock-scripts/<x>.toml
pooprusteek --config <throwaway.toml> --data-dir .dev/run \
    scenario sandbox/scenarios/mock/<x>.toml --repeat 3
```

Always pass `--config` and `--data-dir`: without them a run uses your real
token and writes into your sessions. Reference:
[`.memories/reference/HARNESS.md`](.memories/reference/HARNESS.md).

<details>
<summary><b>Git hooks, self-update and releases</b></summary>

**Pre-commit hook.** `.githooks/pre-commit` runs fmt, clippy and the tests.
Enable it once per clone with `git config core.hooksPath .githooks`; skip it
for one commit with `git commit --no-verify` (CI runs the same checks).

**Self-update.** `/update` downloads the build for your channel, checks it
against the release's `manifest.json`, stages it next to the current binary and
swaps it in on the next launch. `/autoupdate on` checks on every start.

| Channel | Source | Installs when |
|---|---|---|
| `stable` (default) | the latest `vX.Y.Z` release | its version is newer; never downgrades |
| `dev` | the rolling `dev` prerelease, rebuilt on every `develop` push | the binary differs |

Integrity is checked, authenticity is not: binaries are not signed yet.

**Releases.** `bash scripts/release.sh patch|minor|major` checks for a clean,
up-to-date `develop` and a non-empty `[Unreleased]` in `CHANGELOG.md`, bumps
`Cargo.toml`, tags `vX.Y.Z` and pushes. The tag starts `release.yml`, which
builds five targets and the Windows installer. Details:
[`.memories/reference/RELEASING.md`](.memories/reference/RELEASING.md).

</details>

## 🗺️ Roadmap

- [x] Accounts, routes, roles and limits behind one router
- [x] Anthropic Messages dialect in `/serve`
- [x] Queue of typed messages survives a killed process
- [x] Old steps of a long turn are folded into a summary
- [x] `grep`, `glob`, `web_fetch`; plan mode; your own commands and agents
- [ ] Agent mode for CLI accounts (the CLI uses its own tools)
- [ ] Codex as a plain model
- [ ] Route feed: which account answers, why, and what is next
- [ ] Dry-run of a route decision and a postmortem of a refusal
- [ ] Limit forecast and per-chat budget
- [ ] Waiting for a limit reset instead of falling back

The full list with reasons is in [`.memories/PLANS.md`](.memories/PLANS.md).

## 🙏 Acknowledgements

- [**Poopseek**](https://github.com/aver005/poopseek), the TypeScript original.
- [ratatui](https://ratatui.rs), [crossterm](https://github.com/crossterm-rs/crossterm),
  [tokio](https://tokio.rs), [fastembed-rs](https://github.com/Anush008/fastembed-rs)
  and the rest of the Rust ecosystem.

## 📄 License

[MIT](LICENSE) © 2026 Artemiy Averyanov

<div align="right"><a href="#pooprusteek">↑ back to top</a></div>

[^web-api]: The web API is the one chat.deepseek.com itself uses. It needs a
    session token and a proof-of-work answer for each request; both are
    handled locally.
[^mrr]: Mean reciprocal rank on the labelled sets in `src/semantic/eval`.
    Re-run with
    `cargo test --bin pooprusteek semantic::eval -- --ignored --nocapture`.
