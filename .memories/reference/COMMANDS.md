# REFERENCE: Slash Commands
> Complete catalog of in-TUI slash commands. Source of truth: `src/commands/`.
> Last updated: 2026-11-14 (/panel, /landing, /resume; earlier 2026-11-07: accounts, routes, roles, pin, usage, secrets, doctor;
> `/providers` is now an alias for `/accounts`). Before: 2026-09-13 (`/update`
> gained a `channel [stable|dev]` subcommand and now checks a manifest-driven
> stable/dev release, not the old `latest` tag). Before: 2026-07-07 (added the 4
> rows this file had been missing — /providers, /models, /delete,
> /delete-local — verified against `src/commands/defs/`; count corrected to 44
> distinct). Before: 2026-07-06 session 3 (added /refetch-providers +
> /cache-providers — provider model-list freshness; earlier today: /serve +
> /server — API-server control). Before: 2026-07-05 (added /themes — theme
> gallery with live preview + custom-theme wizard; earlier: /rag — semantic
> matching status/on/off/reload); 2026-07-04 (added /debug; /rate gained a
> per-minute mode + bare-`/rate`-shows-current-settings + change confirmation)

## HOW COMMANDS WORK

- **Trait** `Command` → `src/commands/mod.rs` — methods: `name()`, `description()`, `usage()`, `execute(args, state, config)`.
- **Registry** `CommandRegistry` → `src/commands/mod.rs` — HashMap by name. `register_defaults()` registers every built-in.
- **Dispatch** `CommandRegistry::execute()` — parses `/{command} [args]`, returns a `CommandResult`.
- Input NOT starting with `/` → goes to the agent loop.
- Command files live in `src/commands/defs/` (one file per command).
- **During a turn** (`submit_input`): `CommandRegistry::during_turn` — names in
  `RUN_DURING_TURN` run at once (`DuringTurn::Now`); every other registered
  command opens `ConfirmState::interrupt` and on «yes» runs after
  `cancel_focused_turn` (`DuringTurn::Interrupt`), on «no» goes back to the
  input. A new command is `Interrupt` until added to the list; a test checks the
  list against the registry. Plain text during a turn steers it
  (`TurnControl`, see `ARCHITECTURE.md`); Alt/Ctrl+Enter queues it instead.

### `CommandResult` variants (`src/commands/mod.rs`)
`Handled` · `Detached(fn)` · `NeedsAgent(String)` · `LoadSession(String)` ·
`ResetProvider` · `Quit` · `Error(String)` · `TtlUpdate(u64)` · `ReloadMcp` ·
`OpenMcpAuth` · `OpenMcpAdd` · `ShowTools` · `Jobs` · `Timers` ·
`OpenWhitelist` · `ShowSkills` · `ToggleSkill` · `Sidechat` · `Compact` ·
`NewChat` · `OpenChats` · `SpawnAgent` · `OpenAgents` · `OpenDeleteSessions` ·
`OpenConfirm` · `OpenAccounts(Focus)` · `OpenAccountAdd` · `EnableGateway` ·
`Pin` · `ShowUsage` · `PromptSecret` · `ReloadConfig` · `SetProviderTools` ·
`OpenModels` · `SwitchModel` · `Rag` · `ConfirmUndo` · `Instructions` ·
`SearchHistory` · `OpenThemes` · `OpenThemeWizard` · `SetTheme` · `Serve` ·
`Update` · `ProviderModels` · `SetPanel` · `SetLanding` · `OpenResume` · `ResetProvider`…
`Detached` is how blocking work (keyring, files) leaves the event loop: the
closure runs on `spawn_blocking` and its text comes back as an event.

## FULL COMMAND LIST (60 distinct commands + 2 `/cwd` aliases + `/sessions` = 63 registered names, plus user commands from `.md`)

| Command | Aliases | Args | What it does | File |
|---------|---------|------|--------------|------|
| `/accounts` | `/providers` (bare) | `[add\|enable]` | Accounts, route chains, roles and their limits. Bare opens the screen; `add` opens the add-account wizard; `enable` turns the gateway on and turns old `[[providers]]` plus the DeepSeek token into accounts. Screen keys: `a` add, `Enter` details, `Space` on/off, `e` limits and favourites, `d` remove (with `y/n`), `r` join/leave the main route, `p` pin the chat, `u` rebuild an unavailable account, `K`/`J` move, `h` decision history, `Tab` cycles Accounts → Routes → Roles | `defs/accounts.rs` |
| `/routes` | — | — | The same screen focused on route chains. `←`/`→` switch route, `K`/`J` move a step, `x` removes one | `defs/routes.rs` |
| `/roles` | — | — | The same screen focused on roles (`main`, `title`, `summary`, `evaluator`). `←`/`→` cycles the route a role uses | `defs/roles.rs` |
| `/pin` | — | `<account>[/model]\|off` | Keep this chat on one account (a `Fixed` binding) without changing the global route; the footer shows `pinned <name>` | `defs/pin.rs` |
| `/bypass` | — | `[on\|off]` | Every tool runs without approval; persisted to the shared config as `[agent] bypass_approvals` by `App::set_bypass` and restored at startup, the project layer may not set it (`AppState::bypass_approvals`, checked in `App::whitelisted` before `always_ask`, so plan-mode commands, profile-protected writes and foreign-markup calls run too). Also turned on (and persisted) from the approval modal (`Grant::Bypass`, key `b`). Footer shows `bypass` | `defs/bypass.rs` |
| `/plan` | — | `[on\|off]` | Plan mode for the focused chat (`Conversation::plan_mode`): `ToolGate` refuses `write`/`edit`, shell commands ask past the whitelist, the system prompt gets a plan note. Bare toggles. Footer shows `plan` | `defs/plan.rs` |
| `/usage` | — | — | Table for the last 24 hours per account: calls, failures, fallbacks, tokens, cache share; estimates are marked `~` | `defs/usage.rs` |
| `/secrets` | — | `[list\|set <name>\|rm <name>\|bind <ref> <host>]` | Secret names and state (never values). `set` without a value opens a masked input; `bind` trusts a reference for a project account's host. The same operations exist as `pooprusteek secrets …` | `defs/secrets.rs` |
| `/doctor` | — | — | Config layers and origins, which secrets resolve, what the project layer holds back, `GatewayConfig::validate()` problems, file modes | `defs/doctor.rs` |
| `/help` | — | — | List available commands | `defs/help.rs` |
| `/version` | — | — | Show version info | `defs/version.rs` |
| `/clear` | — | — | Clear chat history | `defs/clear.rs` |
| `/home` | — | — | Go to landing screen (clears messages) | `defs/home.rs` |
| `/quit` | — | — | Exit application | `defs/quit.rs` |
| `/compact` | — | — | Summarize history to shrink context (uses `compact.prompt.md`) | `defs/compact.rs` |
| `/reset` | — | — | Reset session completely (new session + provider reset) | `defs/reset.rs` |
| `/cwd` | `/cd`, `/move` | `<path>` | Change working directory (expands `~`); also re-reads the project instruction chain for the new folder and reports it as a UI-only message | `defs/cwd.rs` |
| `/instructions` | — | `[reload\|on\|off]` | Project rule files (`AGENTS.md` and kin). Bare = status: on/off, section size, budget, and where it looked. `reload` re-reads after you edit a file — the section is cached, not read per turn. `on`/`off` persists `[instructions] enabled` and refreshes the cache immediately. Intent: `CommandResult::Instructions(bool)` → `apply_instructions_action` | `defs/instructions.rs` |
| `/undo` | — | `[list\|skip]` | Undo the agent's last file change. Bare = confirm modal (`ConfirmAction::Undo`), then the restore runs on `spawn_blocking` and reports through `AppEvent::UndoFinished` — reading a snapshot and `atomic_write`'s `sync_all` must not sit on the event loop. `list` = what can still be undone, newest first. `skip` = step past an entry that has no snapshot (a secret-looking or oversized file). Snapshots come from `edit`/`write` via `src/checkpoints.rs` | `defs/undo.rs` |
| `/attach` | — | `<path1> [path2]…` | Attach files to the NEXT message (quoted paths; relative to the workspace). Text inline, PDF/images uploaded by DeepSeek (`app/attachments.rs`); drag-and-drop and `@file` feed the same path | `defs/attach.rs` |
| `/export` | — | `[path]` | Export chat to Markdown (default `{data}/exports/{session_id}.md`) | `defs/export.rs` |
| `/import` | — | `<path.md>` | Import chat from Markdown; session tagged `Imported` | `defs/import.rs` |
| `/resume` | `/sessions` | — | Full-screen `View::Resume`: sessions of the current folder (Tab = every project), filter by title as you type, ↑↓/PgUp/PgDn/Home/End with a scrollbar, Enter loads, Esc back. List read off-loop (`AppEvent::ResumeSessionsLoaded`); `__goal_system__` sessions hidden, broken ones get a ⚠ prefix. Intent `OpenResume` | `defs/session_list.rs`, `app/resume.rs`, `keys/resume.rs`, `tui/render/resume.rs` |
| `/session` | — | — | Show current session info (stats, tokens, model) | `defs/session_info.rs` |
| `/load` | — | `<session_id>` | Load session by ID (local, or DeepSeek remote) | `defs/load.rs` |
| `/last` | — | — | Open most recent session, or start fresh | `defs/last.rs` |
| `/goal` | — | — | Toggle GOAL mode (iterative goal-driven loop) | `defs/goal.rs` |
| `/jobs` | — | `[list\|kill <id>\|prune]` | Manage background jobs (default `list`) | `defs/jobs.rs` |
| `/ps` | — | — | Alias for `/jobs list` | `defs/ps.rs` |
| `/timers` | — | `[list\|cancel <id>]` | Pending agent timers (default `list`); the agent arms them with the `timer` tool | `defs/timers.rs` |
| `/mcp` | — | `[ttl <secs>\|reload]` | Open MCP view; set cache TTL (1–86400); reload servers | `defs/mcp.rs` |
| `/tools` | — | — | Show all available tools (built-in + MCP) | `defs/tools.rs` |
| `/skills` | — | `[list\|enable <name>\|disable <name>]` | Manage skills; no-arg opens picker | `defs/skills.rs` |
| `/whitelist` | — | — | Manage auto-approval **rules** (`tool` + optional scope). Existing rules are listed checked — unchecking revokes that rule; every tool also appears as `tool · anything` (unchecked) so the widest grant is visible and can be given or refused deliberately. Narrow rules are created from the approval modal, not here | `defs/whitelist.rs` |
| `/rate` | — | `[<ms>\|<N>/min\|<N>rpm\|off]` | Set min delay between requests (`rate_limit_ms`) and/or max requests per rolling 60s window (`rate_limit_per_minute`) — independent gates, both may be active; `off` zeroes both. No args → prints current settings (`AgentConfig::rate_limit_display`) instead of just a usage error; every change pushes a confirmation system message | `defs/rate.rs` |
| `/retry` | — | `<N\|on\|off\|-1>` | Set max retries on API failure → `config.agent.max_retries` (-1/on = infinite, 0/off = none) | `defs/retry.rs` |
| `/btw` | — | `<question>` | One-shot side-question answered in the background (ephemeral `Sidechat` conversation, forked provider) — doesn't disturb the main turn | `defs/btw.rs` |
| `/new` | — | — | Open a new parallel chat (`Session` conversation, forked provider, fresh session) and switch to it | `defs/chats.rs` (`NewChatCommand`) |
| `/chats` | — | — | Picker to switch between parallel chats (Tab/Ctrl also cycles focus) | `defs/chats.rs` (`ChatsCommand`) |
| `/agent` | — | `<task>` | Launch a background sub-agent for a task | `defs/agent.rs` (`AgentCommand`) |
| `/agents` | — | — | List and stop running background sub-agents (picker) | `defs/agent.rs` (`AgentsCommand`) |
| `/logout` | — | — | Confirm → cancel all turns, clear `provider.token`, save config, show onboarding (`reset_to_onboarding`) | `defs/logout.rs` |
| `/wipe` | — | — | Confirm → cancel all turns, `remove_dir_all` over `wipe_roots()` (config-file parent + data dir, deduped), factory reset to `Config::default`, clear whitelist/history, show onboarding | `defs/wipe.rs` |
| `/debug` | — | `[on\|off]` | Toggle debug logging at runtime via `debug_log::set_enabled` (no args = flip current state); lazily opens the log on first enable — `.dev/debug.log` in debug builds, `<data_dir>/debug.log` in release (`debug_log::default_path`) | `defs/debug.rs` |
| `/search` | — | `[query]` | Opens the full-screen `View::Search`: query line + sort (`s`: relevance/newest/oldest) + role filter (`r`) + unique-per-session dedup (`u`); Enter on a result loads that session. Lookup runs off-loop (`spawn_history_search` → `AppEvent::HistorySearchDone`, stale replies dropped). Bare `/search` opens with an empty query | `defs/search.rs`, `app/search.rs`, `keys/search.rs`, `tui/render/search.rs` |
| `/rag` | — | `[on\|off\|reload]` | Semantic matching control. Bare = how-it-works + live status (state/model/indexed counts/config) + subcommand list. `on`/`off` = persist `semantic.enabled` + flip the running `SemanticService` (off → hints stop, full MCP schemas return; on → `spawn_init` if not ready). `reload` = drop model+corpora, re-verify/re-download model, re-embed skills and a freshly-fetched MCP tool list. Effects live in `apply_rag_action` (keys/dispatch.rs) via `CommandResult::Rag(RagAction)` | `defs/rag.rs` |
| `/rag-limit` | — | `[<N>\|auto\|off]` | Embedder batch cap = the ONNX memory guard (peak ≈ `batch × 12 heads × 512² × 4B`). Bare = status (mode + detected total RAM + effective batch). `auto` (default) sizes from RAM: `clamp(RAM×5% / 48 MiB, 1, 64)`, falls back to 8 when RAM can't be probed. `off` = no cap (fastembed default 256). `<N>` = fixed (not clamped — explicit override). Persists `semantic.rag_limit`, updates the live embedder immediately + on reload. Routed via `CommandResult::Rag(RagAction::{LimitStatus,SetLimit})` → `apply_rag_action` | `defs/rag_limit.rs` |
| `/serve` | — | `[on\|off\|api <openai\|anthropic\|gemini>]` | API-server control. Bare = status (state/addr/uptime/request counters/auth/exposed models + subcommand list). `on`/`off` = start/stop the hyper listener (`src/server/`). `api <d>` = persist the wire dialect (only `openai` implemented; others rejected with a message). Parsing is pure (`parse_serve_args`); effects live in `app/serve.rs::apply_serve_action` via `CommandResult::Serve(ServeAction)`. Also: `--serve`/`--server`/`--api` CLI flags start the TUI with the server already on | `defs/serve.rs` (`ServeCommand`) |
| `/server` | — | `<port>` | Set the API server port → `config.server.port` (saved for all future runs); a running server is restarted onto the new port (bind-retry absorbs the listener-close race). Bare `/server` = same status as `/serve`. Port 0 rejected | `defs/serve.rs` (`ServerCommand`) |
| `/refetch-providers` | — | `<ms\|off>` | Background period for re-fetching every `/providers` entry's model list (`GET /models`) → `config.provider_models.refetch_ms` (default 180000; off = only startup + provider add). Bare = show both knobs + per-provider fetch state (count, age). Runs off `AppEvent::Tick`; effects in `apply_provider_models_action` | `defs/provider_models.rs` |
| `/cache-providers` | — | `<ms\|off>` | How long persisted model lists (`data_dir/provider_models.json`) stay valid across restarts → `config.provider_models.cache_ms` (default 180000; off = every startup re-fetches). Bare = same status as `/refetch-providers` | `defs/provider_models.rs` |
| `/update` | — | `[channel [stable\|dev]]` | Self-update on the configured channel (`config.update.channel`): **stable** (default) is the latest non-prerelease GitHub release, tagged `vX.Y.Z`, installed only if its version is newer (semver); **dev** is the rolling `dev` prerelease tag published on every `develop` push, installed on a SHA-256 mismatch. Every release carries a `manifest.json` (version, tag, per-asset hashes) the updater reads instead of a raw `SHA256SUMS` file. On a match it downloads the platform asset, verifies its hash, **stages it at `<exe>.new`, then swaps** (Unix atomic rename; Windows move-to-`.old`+rename; applies on next launch). Bare `/update` runs the check now; `channel` (no value) shows the current channel; `channel <stable\|dev>` switches it. In a **debug/`cargo run`** build (`cfg!(debug_assertions)`) running it opens a confirm modal first (`ConfirmAction::Update`) — a dev binary always mismatches a released hash. All work off-loop (`app::spawn_update_task` → `AppEvent::UpdateStatus`); an `update_in_flight` AtomicBool blocks concurrent passes. **Contract points** (asset names ↔ CI, manifest shape) in `reference/AUTO-UPDATE.md` | `defs/update.rs` (`UpdateCommand`), `src/update/` |
| `/autoupdate` | — | `[on\|off]` | Startup auto-update switch → `config.update.auto` (default off). When on, every TUI launch runs the same check/install in the background — quiet if already current (status line only), chat message on install/failure. Bare = status + explanation. Intents: `CommandResult::Update(UpdateAction)` → `apply_update_action` (keys/dispatch.rs) | `defs/update.rs` (`AutoUpdateCommand`) |
| `/providers` | `/accounts` | `[add [<name> [openai\|anthropic] <base_url> [model] [api_key]]] \| tools <name> <native\|prompt>` | The old name for the accounts screen; a bare `/providers` opens `/accounts`. `add` opens the account wizard (the quick one-liner fills it and stops at confirmation; a parse error opens an empty wizard with an explanation). `tools` switches how an account declares tools. The `[[providers]]` config list is read but no longer written | `defs/providers.rs` |
| `/models` | — | `[<model_id>]` | List the active provider's available models (picker), or switch directly to `<model_id>` | `defs/models.rs` |
| `/delete` | — | `[session_id]` | Delete sessions both remotely (DeepSeek account) **and** their local copies; opens a picker when no id given | `defs/delete.rs` |
| `/delete-local` | — | `[session_id]` | Delete only the local session file(s); the DeepSeek account copy is left intact | `defs/delete.rs` |
| `/themes` | — | `[new\|<name>]` | Theme gallery (full-screen `View::Themes`): 10 built-in presets + `[[ui.custom_themes]]` entries; moving the cursor redraws the *whole frame* in the highlighted theme (live preview — `ThemesViewState::preview_theme` resolved in `render()`), Enter applies + saves `ui.theme`. `n`/`e`/`d` = new/edit/delete custom themes. `new`/`add`/`create` arg jumps straight into the step-by-step wizard (name → base preset → one step per `theme::ROLES` color role, hex prefilled from the base so Enter-through is fast, Ctrl+S = finish early → confirm saves + applies). `<name>` switches directly (validated against presets+customs). Intents: `OpenThemes`/`OpenThemeWizard`/`SetTheme` | `defs/themes.rs`, `app/themes.rs`, `keys/themes.rs`, `tui/render/themes.rs`, `tui/theme.rs` |
| `/panel` | — | `[on\|off\|auto]` | Right side panel of the chat (fixed 30 columns; sections Now / Context / Accounts / Tools). Bare `/panel` (and `Ctrl+B`) toggles; the choice is saved to `[ui] panel` through `App::set_panel`. `auto` = shown from `SIDEBAR_AUTO_COLS` (120) columns. Intent `SetPanel` | `defs/view.rs`, `app/ui_prefs.rs`, `tui/render/panel.rs` |
| `/landing` | — | `[center\|sheet]` | Home screen style, saved to `[ui] landing` (`App::set_landing`). Bare `/landing` switches to the other one. Intent `SetLanding` | `defs/view.rs`, `app/ui_prefs.rs`, `tui/render/welcome.rs` |

## NOTES & GOTCHAS

- `/btw`, `/new`+`/chats`, `/agent`+`/agents` arrived with the multi-chat wave (commits `438e60d`, `6c04774`, `38ce06f`). They rely on the `Conversation`/`Conversations` model and `LLMProvider::fork()` — see `ARCHITECTURE.md`.
- `/logout` and `/wipe` route through `CommandResult::OpenConfirm(ConfirmAction)` → `Modal::Confirm(ConfirmState)` rendered by `render_confirm` (dynamic-height, error-red border, Enter/y + n/Esc hints). `/wipe` deletes only paths in `wipe_roots()` — foreign configs (e.g. `~/.claude`, `~/.cursor`, VS Code) are never touched.
- The model can also spawn a sub-agent itself via the `task` tool (special-cased in `run_agent_loop`), independent of `/agent`.

- `/jobs` and `/ps` were added in commit `e801dbe` (2026-06-28) alongside GOAL mode.
- **Gateway commands (2026-11-06).** `/accounts`, `/routes`, `/roles`, `/pin` and
  `/usage` are thin intents; the screen reads only `Gateway::snapshot()` and
  writes only `Gateway::apply_edit()`. Every save goes through `ConfigPersist` →
  `AppEvent::GatewayPersist` → `config::save` (the same save queue as SECRETS),
  so a failed write is shown on the screen and in the status line. `/pin` binds
  the focused chat, not the route; a new chat is unpinned. `/usage` reads the
  ledger, so a run with `--data-dir` has its own table.
- `/secrets set <name> <value>` still accepts the value on the command line for
  compatibility, but the line is filtered out of input history. Prefer the
  masked modal (no value) or `pooprusteek secrets set`, whose value never enters
  `argv`.
- `/routes` and `/roles` are not separate screens: they set `Focus` on the same
  `View::Accounts`, so `Tab` keeps working between them.
- `/providers` with the gateway **off**: bare opens the screen that explains how
  to enable it; `add` still opens the wizard, but the account only takes effect
  after the gateway is enabled. The final intent after the release fix is that
  adding an account turns the gateway on; уточнить при слиянии.
- `always_ask` on an approval request bypasses `whitelist` and always shows the
  modal. The release may change the default approval flow — уточнить при
  слиянии (`.memories/JOURNAL/2026-11-07-fix-*.md`).
- `/goal`'s `name()` returns `"/goal"` (with leading slash) — minor inconsistency vs. other commands; harmless because dispatch strips the slash.
- `/import` always overwrites the tag with `"Imported"` — original export metadata is lost.
- `/mcp ttl <secs>` persists to `config.mcp.cache_ttl`; `/mcp reload` forces a fresh `tools/list` on all servers.
- Settings commands (`/rate`, `/retry`, `/mcp ttl`) mutate `Config` and save it to disk.
