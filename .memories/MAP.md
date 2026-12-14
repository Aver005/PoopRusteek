# MAP
> Codebase map — file → purpose. Navigation aid. (~15k LOC)
> Last updated: 2026-11-07 (gateway, secrets, accounts screen, CLI adapters,
> layered config; counts are approximate). Before: 2026-09-13 (self-update
> rewrite: `src/update.rs` → `src/update/` module; CI split into
> `checks.yml`/`build.yml`/`release.yml` + `ci.yml`; `packaging/` and
> `scripts/ci/` added). Before: 2026-08-27 (+ `scripts/` и `.githooks/`;
> 2026-08-25 — `src/harness/` и `sandbox/`; размеры приблизительные, опираться
> на имена, не на строки)

## ENTRY / ROOT
| File | Purpose | Lines |
|------|---------|-------|
| `src/main.rs` | CLI (`--acp`, `--debug-log`, `--version`), init order, launch TUI or ACP | 85 |
| `src/error.rs` | `AppError` enum, `AppResult<T>` | — |
| `src/prompts.rs` | `PromptFiles`, asset resolution for prompts | 67 |
| `src/instructions.rs` | Project rule files (`AGENTS.md`/`CLAUDE.md`/`GEMINI.md`/`POOPRUSTEEK.md`): directory-chain discovery to the repo root, symlink refusal, nonce envelope, whole-section byte budget. Cached in `AppState::instructions_section` via `app::reload_instructions`. | ~520 |
| `src/safe_write.rs` | Writing on the model's behalf: `refuse_protected` (agent's own config dirs + MCP configs, comparing resolved paths component-wise so a file that does not exist yet is still covered) and `write_preserving` (follows symlinks, keeps permissions, handles read-only). Both write paths — `tools::edit` and the undo — go through it. | ~200 |
| `src/checkpoints.rs` | Append-only snapshot journal behind `/undo`: `checkpoints.jsonl` + per-process-unique blobs, `Before::{Absent,Blob,Skipped}`, `after_len` guard against clobbering someone else's later change, secrets and oversized files never copied. Root set once by `Store::init` from `main`. | ~520 |
| `src/session.rs` | `Session`, save/load/list, tags, history file | 191 |
| `src/debug_log.rs` | Optional debug-log sink — `.dev/debug.log` in a debug build, `{data}/debug.log` in a release build | 68 |
| `src/update/` | Self-updater, was `src/update.rs`: `mod.rs` (`stable`/`dev` channels, `run()`, `platform_target`/`platform_asset`), `manifest.rs` (`Manifest`, semver `Version`), `swap.rs` (install/promote/`cleanup_stale_backup`, incl. `.old.<pid>` fallback), `install_record.rs` (Windows only — HKCU uninstall-key `DisplayVersion` sync + `PooprusteekRunning` named mutex for the Inno Setup `AppMutex`). Contract with CI: `reference/AUTO-UPDATE.md` | — |

## APP LAYER (Application) — decomposed from the old ~2.4k god-file into cohesive modules
| File | Purpose | Lines |
|------|---------|-------|
| `src/app/mod.rs` | Coordinator: `App` + `AppState`, event loop (`run_loop` — drains ≤256 events then renders once behind a dirty flag), `handle_event`, `send_focused_turn`, `FOREGROUND_CHILD_PID`, `PendingInteraction` queue, onboarding/logout/wipe, `format_size`/`format_duration_secs`/`format_tool_definition`. Re-slimmed 2026-07-04 (1659→~990) by extracting `sessions.rs` + `pickers.rs`; затем 2026-08-27 (1517→~1320) выносом `reduce.rs`/`interaction.rs` и разгрузкой `handle_event` (313→~120). Очередь `PendingInteraction` живёт в `interaction.rs`. | ~1320 |
| `src/app/sessions.rs` | Session lifecycle controller (extracted 2026-07-04): `handle_load_session`, `apply_session_availability`, `finalize_broken_session`, `apply_fetched_session`, `open_delete_sessions`, `execute_delete_sessions`, `auto_save_session` — network work spawned, results via `AppEvent` | ~450 |
| `src/app/pickers.rs` | Registry-inspection UI glue (extracted 2026-07-04): whitelist/skills pickers, `toggle_skill`, `/tools` + `/ps` markdown display builders | ~240 |
| `src/app/conversation.rs` | `ConversationId`, `ConversationKind` (Main/Session/Sidechat/SubAgent), `Conversation` (owns messages/provider/generation/agent_task) with unified reducer methods (`begin_assistant_message`/`append_chunk`/`discard_empty_assistant`/`finish_turn`), `Conversations` store (`focused()/focused_mut()/open()/add_background()/remove()/iter()`…), `Conversation::fresh_main` (shared constructor used by `App::new` and `reset_to_onboarding`) | ~230 |
| `src/app/runtime.rs` | `AgentRuntime` controller — owns `tools`/`mcp`/`event_tx`; `spawn(TurnSpec)` is the one place agent turns launch | ~65 |
| `src/app/system_prompt.rs` | `build(prompts, skills, tools, mcp, workspace)` — system-prompt assembly with explicit narrow deps (was god-method on `&self`) | ~80 |
| `src/app/background_stats.rs` | `BackgroundCounters` (total/interactive/persistent) + refresh/shutdown/kill/prune methods (data clump lifted off `AppState`) | ~100 |
| `src/app/mcp_status.rs` | `McpStatus` (UI view + cached counts) + `update_stats(&mcp)`/`refresh_view(&mcp)` poll methods, now `try_lock`-based with changed-flags instead of blocking the mutex | ~90 |
| `src/app/generation.rs` | `GenerationState` — per-turn streaming/animation/stats status | ~60 |
| `src/app/input.rs` | `InputState` + autocomplete state and input-editing logic | ~350 |
| `src/app/reduce.rs` | Редьюсер `AgentEvent` → `Conversation` (2026-08-27): `apply()` — единственное место, где агентское событие меняет историю (зовут фокусный чат, фоновый и `harness/driver.rs`); `turn_end` — тот же разбор без мутации, для беседы, которой у потребителя нет; `turn_tail(end, TurnOwner) -> TurnTail` — чей хвост у завершившегося хода; `TurnOwner::classify(focused, background)` — единственное место, где два флага разбираются в имя (`Focused`/`Background`/`Parallel`) | ~290 |
| `src/app/interaction.rs` | Очередь запросов к человеку, вынесена из `mod.rs` (2026-08-27): `on_tool_approval_requested`/`on_question_requested`/`present_tool_approval`/`present_question`/`present_next_interaction`/`purge_interactions_for` — один слот на экране, остальное в FIFO | ~130 |
| `src/app/list.rs` | Общий словарь навигации по спискам (2026-08-27): `ListNav` (`from_code` — только стрелки, для списков с набором текста; `from_code_vim` — плюс `k/j/g/G`), `ListCursor` (`apply`/`clamp`/`move_to`/`window`), `ListWindow` (`anchored` — окно из одного курсора; начало окна зажато по `len - visible`, иначе после растягивания терминала под списком остаётся пустота), `page_rows` + `rows::{SERVER,PROVIDER,THEME,MATCH}`, `NAV_HINT`/`NAV_HINT_ARROWS`. Заменил `clamp_scroll`, `QuestionState::update_scroll` и `clamp_autocomplete_scroll`; читают его восемь списков и оба мастера | ~380 |
| `src/app/goal.rs` | `GoalState`, `GoalOutcome`, `MAX_GOAL_ITERATIONS`, pure `apply_verdict`, `parse_goal_verdict`, `spawn_goal_evaluation`/`handle_goal_evaluation_done` (event-driven evaluator) + goal `impl App` methods | ~700 (grew: event-driven evaluator replaced the inline blocking call) |
| `src/app/keys/` | Key handling split by input surface (2026-07-05, was one 1318-line file): `mod.rs` (~80, `handle_key` dispatcher + `apply_text_key`), `chat.rs` (~300, chat-view keys + `submit_input`), `dispatch.rs` (~160, `apply_command_result` — the CommandResult→effects interpreter), `modal.rs` (~300, modal keys; pure `approval_key`/`confirm_key` decoders + tests; `Modal` taken/moved, not cloned per keystroke), `mcp.rs` (~365, MCP view/auth/add), `onboarding.rs` (~70), `autocomplete.rs` (~220). Everything except `handle_key` is private to the module. | ~1500 total |
| `src/app/multichat.rs` | `spawn_background_agent`/`spawn_sidechat`/`spawn_sub_agent`/`stop_background`/`finish_background`/`new_conversation`/`switch_to`/`cycle_focus`/pickers + `spawn_compaction`/`on_compact_finished`. `handle_background_event` удалён 2026-08-27: применение событий у фона и фокуса теперь общее (`app/reduce.rs`) | ~510 |
| `src/app/events.rs` | Кросс-слойный словарь `AppEvent` + вложенный `AgentEvent` (13 событий одного хода) (agent variants tagged with `ConversationId`; `SpawnSubAgent`; `GoalEvaluationDone(GoalEvalOutcome)`; `McpOperationDone`; `Resize { rows }`). Состояния модалок (`Modal`, `PickerState`, `QuestionState`, `OnboardingState`, `ConfirmState`, `DeleteSessionsState`) живут в `app/view_state.rs` с 2026-07-15 и лишь ре-экспортируются отсюда | ~380 |
| `src/config/mod.rs` | `Config` schema (provider/ui/agent/mcp/skills), paths, load/save (now via `util::atomic_write`) | ~140 |

## PROVIDER (Domain)
| File | Purpose | Lines |
|------|---------|-------|
| `src/provider/mod.rs` | `LLMProvider` trait (incl. `fork() -> Arc<dyn LLMProvider>`), `ChatMessage` (now has `ui_only: bool` + `user_with_display()`), `Role`, request/response types | ~250 |
| `src/provider/deepseek.rs` | DeepSeek web client: auth, ~30 endpoints (most unused ones now parked in a separate `#[allow(dead_code)]` impl block pending a planned split), session state, prompt build, SSE, retry; `fork_session()` (fresh session) + `fork()` impl + incremental `parent_message_id` persist/flush-on-error; reqwest client has `connect_timeout(10s)`/`read_timeout(120s)`, no stray `gzip` header, saturating retry backoff. Dead `parse_sse_event`/`ParsedSSEEvent` typed-SSE path removed. Still a large multi-responsibility file — split (endpoints/http/session/stream) still planned. | ~1600 |
| `src/provider/anthropic_compat.rs` | Anthropic Messages API wire format + conversions (2026-07-05): top-level `system`, strict role alternation w/ merging, tool→labeled-user-text, stop_reason mapping, typed SSE `parse_stream_event` — pure, tested | ~330 |
| `src/provider/anthropic_client.rs` | `AnthropicCompatProvider` — transport twin of `openai_client` (`x-api-key` + `anthropic-version`, `POST /messages`, `GET /models`), stateless fork | ~175 |
| `src/provider/gemini_compat.rs` | Google Generative Language (Gemini) wire format + conversions (2026-07-05): contents/parts w/ user|model alternation, `systemInstruction`, `generationConfig`, finishReason mapping, shared `extract_piece` for response+stream chunks — pure, tested | ~300 |
| `src/provider/gemini_client.rs` | `GeminiProvider` — model-in-URL transport (`:generateContent` / `:streamGenerateContent?alt=sse`, `x-goog-api-key`), `GET /models` w/ `models/` prefix strip, stateless fork | ~165 |
| `src/provider/openai_client.rs` | `OpenAiCompatProvider` — `LLMProvider` over any OpenAI-compatible endpoint (2026-07-05): one POST per turn, SSE via `SseLineBuffer`, `data: [DONE]` terminator, bearer auth, stateless `fork()`. Built from `config::ProviderEntry` by `provider::build_provider` (the single provider-construction point: `App::new`, `rebuild_provider`, onboarding) | ~150 |
| `src/app/providers.rs` | `/providers` state + pure logic (2026-07-05): `ProvidersViewState`, `provider_rows` (built-in deepseek row + entries), `ProviderAddState` wizard (Name→BaseUrl→ApiKey→Model→Confirm), `parse_quick_add`, name/URL validation — tests included | ~270 |
| `src/provider/openai_compat.rs` | OpenAI Chat Completions wire types + both-direction conversions to/from internal `CompletionRequest`/`Response`/`Chunk` (2026-07-05): inbound `to_internal_request` (content-parts flattening, role aliases, max_completion_tokens precedence), outbound `response_to_openai`/`delta_chunk`/`final_chunk` (streaming protocol), reverse `request_to_openai`/`response_from_openai`/`chunk_from_openai` for a future OpenAI-client provider, `model_list`, error envelope. Pure data mapping, no I/O; parked under a documented `allow(dead_code)` until server mode lands (PLANS.md). | ~430 |
| `src/provider/fake.rs` | `FakeProvider` test double (impls `fork()`) — `#[cfg(test)]`. Since 2026-08-26 records every request it receives (`request(n)`), letting a test assert on what the model actually gets (history-rewriting rungs — tool-output caps, compaction) | ~80 |
| `src/provider/prompt.rs` | Prompt/history assembly for the web API (extracted from deepseek.rs) | — |
| `src/provider/sse.rs` | `SseLineBuffer` — now byte-based (not string-slicing, was O(n²)) with a 4MiB cap | — |
| `src/provider/pow.rs` | SHA-3 PoW solver via `wasmtime` (native reimpl planned to drop the wasm dep) | ~245 |
| `src/provider/types.rs` | API/SSE response types (dead `ParsedSSEEvent` family + ~12 other unused structs/consts removed this session) | ~500 |

## AGENT (Domain)
| File | Purpose | Lines |
|------|---------|-------|
| `src/agent/runner.rs` | `run_agent_loop` — оркестратор хода (470→154 строки, 2026-08-27): ступени компакции через `apply_ladder`, стрим через `stream_step`, `classify_stream` (`StreamOutcome` → ошибка провайдера / спасение вызова), `finish_or_retry` (сломанный `<tool_use>` и пустой ответ, границы держит `RetryBudget`). Исполнение вызовов делегировано `tools_step::run_tool_calls`, телеметрия — `trace::StepTrace` | ~720 |
| `src/agent/tools_step.rs` | Вызовы инструментов одного шага: `run_tool_calls` (лимит `max_tools_per_step` с явным «Skipped:» `tool_result`), `execute_tool_call` → `ask_the_user`/`spawn_task`/`run_generic_tool` (все возвращают `ToolOutcome{text,is_error}`, а не кортеж), `ToolExecContext` + `emit`/`emit_tool_started`, `dispatch_generic_tool` (короткий лок MCP), `tool_skip_message`, `summarize_tool_result` (режет общим `util::truncate_at_char_boundary`). Вынесено из `runner.rs` 2026-08-27 | ~300 |
| `src/agent/trace.rs` | `StepTrace` — фасад над `debug_log` для телеметрии шага. Строки байт-в-байт те же, что раньше писались в `runner.rs` вручную (инвариант 11); общий префикс `conversation=N step=M/K` был скопирован 18 раз, теперь собирается один раз в `new`. Парные записи (строка + `.payload`) пишутся одним методом: `parsed`, `tool_call`, `tool_result(&ToolResultTrace)` | ~200 |
| `src/agent/retry.rs` | `RetryBudget` — два независимых счётчика повторов (`take_malformed`/`take_empty`) вместо ручных `u32` в обоих циклах; сюда же переехали `MAX_MALFORMED_TOOL_RETRIES`/`MAX_EMPTY_RESPONSE_RETRIES` | ~60 |
| `src/agent/stream.rs` | `collect_stream(provider, request, on_progress) -> StreamOutcome{text, got_stop, end: StreamEnd}` — the once-duplicated spawn-stream + 120s-idle-guard + post-mortem block shared by runner and sub_agent (extracted 2026-07-04). `StreamVerdict` + `StreamOutcome::verdict()` (2026-08-27) — единый разбор пары `end`+`got_stop`, который оба цикла раскладывали по-своему. Reports what happened; callers interpret (runner treats Completed-without-stop as error w/ salvage, sub_agent doesn't) | ~210 |
| `src/agent/sub_agent.rs` | `run_sub_agent(SubAgentSpec)` — безголовый изолированный прогон (свой форк провайдера, авто-аппрув), стрим с пустым колбэком, возвращает финальный текст. С 2026-08-27 разбирает конец стрима общим `StreamOutcome::verdict()` и повторяет пустой ответ через `RetryBudget` — раньше отдавал пустоту родителю как успех; на исчерпании шагов берёт последний **непустой** текст, иначе ошибка | ~170 |
| `src/agent/tool_parser.rs` | Parse/strip tool calls (XML / `[TOOL:]` / JSON), stream-visible text. Still truncates visible text at the first bare `<` and the legacy regex still can't parse nested-brace JSON (both open, see BUGS.md) | ~175 |

## GATEWAY (Domain — 2026-11-06, see `reference/GATEWAY.md`)
| File | Purpose |
|------|---------|
| `src/gateway/types.rs` | `Account`, `AccountProvider`, `Credential`, `AccountLimits`, `Route`, `Step`, `Strategy`, `FallbackTrigger`, `ToolMode`, `Role`/`Roles`, `GatewaySettings`, `GatewayConfig::validate/from_legacy`, `DIRECT_TOKEN_WARNING` |
| `src/gateway/backend.rs` | `Backend` trait (`call/list_models/probe/fork/context_window/accepts_attachment/remote sessions/proxy_json`), `Capabilities`, `CallContext`, `CallReport`, `BackendError`, `EmitTracker` |
| `src/gateway/handle.rs` | `Gateway` facade, `GatewaySnapshot`, `AccountView`, `Decision`/`Why`/`SkipReason`, `LimitSnapshot`/`LimitSource`, `ConfigEdit`, `CallSource`, `ServedBy`, `DisabledGateway`, `main_provider` |
| `src/gateway/engine.rs` | `Engine`, `Core::select`, `apply_edit`, `BackendFactory`/`BuiltinFactory`, `EngineDeps`, `build_gateway`, `gateway_config`, `ConfigPersist` |
| `src/gateway/routed.rs` | `RoutedProvider`: fallback before the first emitted chunk, per-account semaphore, `flatten_for_switch`, `CancelGuard`, `route_state`/`seed_route_state`, `served_by` |
| `src/gateway/state.rs` | `AccountState`, cooldown policy, `RouteState`, `HintStore` (`data_dir/gateway/state.json`) |
| `src/gateway/ledger.rs` | `EngineLedger` — `usage.json`, 30 s merge via `atomic_write`, dedup by `(request_id, attempt, account)` |
| `src/gateway/api_backend.rs` | `ApiBackend` over `build_entry_provider`; `drive_provider` drains the stream for OpenAI's late usage chunk; `proxy_json` for embeddings |
| `src/gateway/deepseek_backend.rs` | `DeepseekBackend` over the built-in web client |
| `src/gateway/history.rs` | `flatten_for_switch` — foreign tool calls become text on a target change |
| `src/gateway/pending.rs` | `PendingGateway`/`PendingHandle`/`PendingProvider` — build off the loop, `AppEvent::GatewayBuilt` |
| `src/gateway/clock.rs` | `Clock`, `SystemClock`, `ManualClock` (tests) |
| `src/gateway/cli/` | Claude/OpenCode/Codex adapters: `discover` (binary, version), `launch` (`Scratch`, env), `process` (process tree, idle guard), `claude`/`opencode`/`codex`, `classify` (failure samples), `adapter`, `factory`, `dialect::verify` |
| `src/gateway/{testkit,engine_tests,routed_tests,wiring_tests}.rs` | Test doubles and cross-track wiring tests |

## SECRETS AND CONFIG (Infrastructure — 2026-11-06)
| File | Purpose |
|------|---------|
| `src/secrets/store.rs` | `SecretStore` over keyring, process cache, `set_verified` (write → read back → compare) |
| `src/secrets/chunked.rs` | Long values split at 900 bytes, generations, `psec1`/`psec2` headers, crash-safe switch |
| `src/secrets/reference.rs` | `SecretRef::parse` — `keyring:`, `env:`, `cmd:`, `file:`, `none`; project-layer limits |
| `src/secrets/resolver.rs` | `SecretResolver`/`StoreResolver`, host binding, `resolve_for` |
| `src/secrets/redact.rs` | Removes known values and key shapes from logs, traces and CLI output |
| `src/secrets/secret.rs` | `Secret` without `Display`, `Debug = <secret>`, zeroed on drop |
| `src/secrets/ops.rs` | `list/set/rm/test/bind`, `Row` for `doctor` |
| `src/config/paths.rs` | New/old config, data dir, project layer search, `--config`, marker |
| `src/config/layers.rs`, `load.rs` | Two-layer merge, forbidden project keys, `TrustConfig`, `pending_trust` |
| `src/config/write.rs`, `queue.rs` | Diff via `toml_edit` under a file lock; one save worker, errors as events |
| `src/config/migrate.rs` | Data-dir copy list, `.legacy` collisions, config copy, key migration, backup scrub |
| `src/config/startup.rs` | Chooses the data dir; first-run notices |
| `src/config/{fields,describe,protect}.rs` | Secret-shaped fields, TOML errors without values, config-file protection |
| `src/cli/{secrets,doctor,trust}.rs` | The three subcommands; `src/cli/file_mentions.rs` — `@path` expansion |

**New app/TUI files for the screens:** `src/app/gateway_view.rs` (state, snapshot
cache, `App` glue) + `gateway_view/{rows,edits,wizard,forms}.rs` (pure logic and
the account wizard), `src/app/keys/accounts.rs`, `src/app/titles.rs` (service
role `title`), `src/tui/render/accounts.rs`, `src/tui/render/{layout,dock,
composer,footer,segments,chrome}.rs` (new skeleton and activity dock),
`src/app/{reduce,interaction,list,landing,queue,file_scan}.rs`.

## TOOLS (Domain)
| File | Purpose | Lines |
|------|---------|-------|
| `src/tools/mod.rs` | `Tool` trait, `ToolDefinition`, `ToolResult`, interactive/persistent heuristics | ~85 |
| `src/tools/registry.rs` | `ToolRegistry` — register/resolve/execute, skill injection; tool registration now platform-gated (PowerShell only on Windows) | — |
| `src/tools/shell.rs` | Unified shell tool (replaces the old separate `bash.rs`/`powershell.rs`) — fg/bg/interactive, foreground path now has a 300s timeout + 1MiB output cap + kill_on_drop + tree-kill; owns `FOREGROUND_CHILD_PID` writes | ~570 |
| `src/tools/task.rs` | `task` tool definition — model-invoked sub-agent spawn (fg/bg); `agent` enum from custom agents | — |
| `src/tools/gate.rs` | `ToolGate` — per-turn tool limits: plan mode, a custom agent's tool list | — |
| `src/tools/grep.rs`, `glob.rs` | content search and path-mask search over a .gitignore-aware walk | — |
| `src/tools/web_fetch.rs` | fetch a URL, HTML → markdown, paged by `offset` | — |
| `src/custom/` | user `.md` extensions: `frontmatter.rs` (shared header parser), `commands.rs` (slash commands), `agents.rs` (sub-agent roles) | — |
| `src/tools/question.rs` | question tool (special-cased in agent loop) | — |
| `src/tools/background/` | Background + PTY process registry, now a directory: `mod.rs` (re-exports), `registry.rs` (`shutdown_all` and friends), `spawn.rs` (output reader loop — UTF-8-lossy-safe, cp866 prefix fix), `types.rs` (`BackgroundHandle`, async `force_kill_pid` — Unix process-group kill, one-shot overflow marker) | ~900 total |
| `src/tools/shell_control.rs` | `shell_output/kill/list/input` tools; key→escape mapping | ~280 |
| `src/tools/skill.rs` | `skill` tool (list/load) | ~90 |

## MCP (Infrastructure)
| File | Purpose | Lines |
|------|---------|-------|
| `src/mcp/client.rs` | `MCPClient`, JSON-RPC, content flattening. Still no schema validation on tool args (open, see BUGS.md) | ~260 |
| `src/mcp/transport.rs` | Stdio + HTTP + SSE + Dummy transports; stdio now drains stderr continuously and correlates responses by JSON-RPC `id`; `Transport::close()` now has real call sites | ~600 |
| `src/mcp/config.rs` | 8-source config discovery (precedence); `persist_config` now saves only pooprusteek-owned servers (foreign servers get enable/disable overrides, no secret copying) | ~700 |
| `src/mcp/manager.rs` | Server lifecycle, tool caching/TTL, execution; `connect_all` now concurrent (was serial); lock-free `client_for` handles avoid holding the manager mutex across network `.await`s; `shutdown_all` now exists and is called on app exit | ~800 |
| `src/mcp/jsonrpc.rs` | JSON-RPC 2.0 wire types | — |
| `src/mcp/types.rs` | `MCPTool/Resource/ServerConfig`, states | ~110 |

## TUI (Presentation)
| File | Purpose | Lines |
|------|---------|-------|
| `src/tui/mod.rs` | Terminal init/restore | — |
| `src/tui/render/` | Split from the old 2160-line `render.rs` (2026-07-04) into layers: `mod.rs` (~130, `render()` dispatch only), `util.rs` (~215, pure helpers: truncate/format_date/centered_h/status_bar_gap/highlight_json + tests), `popup.rs` (~105, shared modal skeleton: `center_popup`/`modal_block`/`separator_line`/`fill_panel_space`/`push_text_box_lines` — deduped from 4–7 copies each), `status.rs` (~205, mini status bar/separators/attach bar), `landing.rs` (~210, landing + TTL'd session cache), `onboarding.rs` (~220, onboarding + `pulsing_title`), `mcp.rs` (~350, MCP view + `/mcp add` modal), `modals.rs` (~755, tool-approval/confirm/picker/question/delete-sessions/autocomplete) | ~2200 total |
| `src/tui/theme.rs` | Catppuccin Mocha palette (`Theme`) — unused color fields removed | — |
| `src/tui/markdown.rs` | Markdown + syntect highlight renderer; bold/italic/strikethrough now actually apply their style (were previously no-ops) | ~300 |
| `src/tui/widgets/input.rs` | Multi-line input, cursor, selection, wrapping | ~270 |
| `src/tui/widgets/chat.rs` | Chat history widget; now has a per-message thread-local markdown/syntect render cache (fingerprint-keyed, 4096-entry eviction) plus cached token estimates — the core fix for the render-perf critical | ~500 |
| `src/tui/render/panel.rs` | Right side panel of the chat (2026-11-14, replaced `widgets/panel.rs`): fixed `SIDEBAR_WIDTH` 30, sections Now (from `dock::model`) / Context / Accounts (shared `accounts::gauge_cells`) / Tools; empty sections hidden. `render/header.rs` — header line + `chat_title`; footer is its mirror | ~350 |
| `src/tui/widgets/status.rs` | Status bar; display-width gap fixed | ~110 |

## COMMANDS
| File | Purpose |
|------|---------|
| `src/commands/mod.rs` | `Command` trait, `CommandRegistry`, `CommandResult` (`NeedsAgent` dead variant removed; `OpenConfirm` variant added for confirm-modal routing) |
| `src/commands/defs/*.rs` | 57 command files / 59 registered names (count checked against `register_defaults` 2026-11-07; a few files register a second/third related command, e.g. `cwd`, `agent`, `chats`) — incl. `/accounts`, `/routes`, `/roles`, `/pin`, `/usage`, `/secrets`, `/doctor` — see `reference/COMMANDS.md`. `/help` is generated from the live registry. |
| `src/commands/defs/compact.rs` | `/compact [1|2|3]` (2026-08-26, replacing the stub) — parses the mode only and returns `CommandResult::Compact`; a synchronous command cannot make a model call, so `App::spawn_compaction` (`src/app/multichat.rs`) does the work off-loop and answers with `AppEvent::CompactFinished` |
| `src/commands/defs/default_compact.rs` | `/default-compact [1|2|3]` (2026-08-26) — persists `[context] compact_mode`, the fallback for chats that have not set `Conversation.compact_mode`; with no argument it reports the current default and lists the modes |
| `src/commands/defs/logout.rs` | `/logout` — confirm → `cancel_all_turns`, clear `provider.token`, `config::save`, `reset_to_onboarding` ("Logged out") |
| `src/commands/defs/wipe.rs` | `/wipe` — confirm → `cancel_all_turns`, `remove_dir_all` over `wipe_roots()` (deduped config-file parent + data dir; on Linux these differ, on Windows coincide), in-memory `Config::default` + cleared whitelist/history, lands on onboarding; errors go to tracing + status line |

## SERVER (API gateway — 2026-07-06)
| File | Purpose |
|------|---------|
| `src/server/mod.rs` | `ServerSettings::from_config` (config snapshot incl. `DeepseekSeed`, `request_log` flag), `ServerStats` (atomics), `ServerHandle` (generation, shutdown watch, task), `spawn(settings, models, gen, tx)` — the one launch point (used by `/serve on`, `--serve`, proxy) | ~160 |
| `src/server/catalog.rs` | Pure model-id → backend resolution over entries **+ fetched model map** (`FetchedModels` = `model_cache` snapshot): `DEEPSEEK_MODELS`, `ResolvedModel {Deepseek, Entry}`, `resolve_model` (`deepseek-chat`, `<entry>/<model>` sub-model override, bare entry name → default or first fetched, bare configured/fetched model), `list_model_ids` (default + fetched minus dup) — fully unit-tested | ~300 |
| `src/server/http.rs` | Hyper-1 transport: bind w/ retry (absorbs `/server <port>` restart race), accept loop (`JoinSet` + shutdown watch), bearer auth, CORS, `/health`, dialect dispatch (`ServerApi::Openai` → openai.rs, `Anthropic` → anthropic.rs + `reshape_error` on every error; gemini → 501), `x-api-key` accepted beside Bearer. Lifecycle → generation-tagged `AppEvent`s; per-request `ServerRequestLog` events when `request_log` (proxy), enriched via response-extension `LogDetail`. E2E socket test | ~380 |
| `src/server/openai.rs` | OpenAI dialect. Routes: `GET /[v1/]models` (live `models.snapshot()`), `POST /[v1/]chat/completions`, legacy `POST /[v1/]completions` (prompt→chat→`text_completion`, all backends), passthrough `POST /[v1/]embeddings` + `/[v1/]rerank` (forwarded verbatim to the entry upstream w/ sub-model rewrite; deepseek/non-openai → error). Shared `resolve_backend`/`read_body`/`model_not_found` helpers (`BackendResult` boxes the fat `Response` Err); fork-per-request, DeepSeek `discard_remote_session`; SSE bridges (`bridge_stream` chat + `bridge_legacy_stream` text) route `<think>` via `ReasoningStreamSplitter` → `reasoning_content` (chat) / stripped (legacy); client-hangup aborts upstream; stamps `LogDetail` | ~650 + tests |
| `src/server/anthropic.rs` | Anthropic Messages dialect (2026-12-14): `POST /v1/messages` (+ `count_tokens`, `GET /v1/models`) → `CompletionRequest`, reusing openai.rs's `resolve_backend`, tool bridge and completions; own SSE pump `text_bridge` (`message_start`…`message_stop`, `ping`); `reshape_error` rewrites any error into the Anthropic envelope (`overloaded` → 529). Images/documents → 400 | ~1500 incl. tests |
| `src/provider/openai_compat.rs` | + reasoning extraction: `split_reasoning` (leading `<think>`/`<thinking>` → `(reasoning, content)`), `ReasoningStreamSplitter` (incremental, holds only a partial-tag suffix, prefix-equivalence-tested), `split_delta_chunk` (reasoning+content delta); `reasoning_content` on `ChatCompletionMessage`/`Delta` |
| `src/server/proxy.rs` | `--proxy` / `--api --uiless` headless mode: same `spawn()` server, no TUI — timestamped stdout log (lifecycle, per-request lines, refresh summaries), own startup-fetch + interval refetch loop, Ctrl+C graceful (2× = hard exit) | ~110 |
| `src/provider/model_cache.rs` | `ProviderModelCache` — persistent per-entry model lists (`data_dir/provider_models.json`, atomic_write, rebuildable): `snapshot()`, `age_ms`, `refresh(entries, cache_ttl, force)` (concurrent `list_models`, 20s cap each, failures keep stale data, prunes deleted entries), `RefreshOutcome::summary()` | ~280 |
| `src/app/serve.rs` | `/serve`+`/server` effects on `App`: `apply_serve_action`, `start_server` (pub — `--serve` calls it), restart-on-port/dialect-change, `server_status_text` (live fetched-model list, capped at 24 shown) | ~170 |

## HARNESS (headless behaviour testing — added 2026-08-25, see `reference/HARNESS.md`)
| File | Purpose | Lines |
|------|---------|-------|
| `src/harness/mod.rs` | clap subcommands (`exec`/`scenario`/`suite`/`mine`/`mock-provider`) + `run()` dispatch returning a process exit code; `GlobalFlags` — глобальные `--config`/`--data-dir`, которые наследуют дочерние `exec`; `parse_semantic` (`off`/`background`/`ready[:s]`), `run_stamp`, `DEFAULT_OUT_DIR` (`.dev/harness`) | ~300 |
| `src/harness/driver.rs` | One real turn without a terminal: `assemble` (same deps as `App::new`) → `AgentRuntime::spawn(TurnSpec)` → `drive` (services `AppEvent`s under a wall-clock deadline). `--resume <session-id>` продолжает сохранённую сессию (история + серверная сессия провайдера, дозапись **в тот же** файл; неизвестный id — `setup_failed`). `ApprovePolicy` answers approvals (**`auto_approve` stays false** — `run_agent_loop` refuses sub-agents when it is on), `SemanticMode` gates RAG readiness, `SpawnSubAgent` honoured for real, `absolutize` keeps the trace out of the workspace under test. `RunOutcome`/`RunStatus` (exit 0/1/2/3). С 2026-08-27 историю корневой беседы ведёт общий `app::reduce::apply`, а не собственные плечи `match` — своя копия `apply_cleared_tool_output` удалена | ~1040 |
| `src/harness/trace.rs` | Reading side of the JSONL trace: `TraceRecord {seq, ts, action, message\|data}`, `Trace::{read,parse,by_action}` (seq-ordered, counts unparsable lines), `action::*` constants for the `harness.*` records | ~150 |
| `src/harness/metrics.rs` | `RunMetrics::from_trace` — steps, tool calls/errors/skips, per-tool counts, malformed count + exhausted flag, salvaged streams, stream timeouts, empty steps, semantic hint, `TurnEnd {Done, MaxSteps, Errored, Unknown}`. `message_field` parses the runner's `key=value` message lines (values run to the next ` <ident>=`, not the first space) | ~210 |
| `src/harness/scenario.rs` | `Scenario` + `Expect` TOML (`deny_unknown_fields` on both — a mistyped expectation must not silently pass), `Expect::check` → failure reasons, `execute` fans repeats out as **child processes** (`exec --json`, `kill_on_drop` + timeout+60s backstop, `GlobalFlags` (`--config`/`--data-dir`) forwarded), `plant_session` сажает копию фикстуры `session_template` под свежим id на каждый повтор, `collect_scenarios`, `EXIT_EXPECTATIONS_FAILED = 4` | ~530 |
| `src/harness/report.rs` | `RunReport`/`ScenarioReport`/`SuiteReport`, `Aggregate` + `Stat` (min/mean/**median**/max — one timeout otherwise swamps the mean), failure buckets, `render_run`/`render_scenario`/`render_suite`. Reports are written as JSON so runs are diffable across code changes | ~420 |
| `src/harness/mine.rs` | Pattern mining: `normalize` (quoted spans→`<str>`, path-like tokens→`<path>`, digit runs→`<n>` — in that order) → `Counter` → ranked `Bucket`s (`malformed-tool-calls`, `tool-errors`, `stream-problems`, `hints-without-tool-use`, `repeated-answers`), over traces and the saved-session corpus (`--sessions`) | ~430 |
| `src/harness/mock.rs` | Scripted OpenAI-compatible endpoint (hyper): `GET /v1/models` (with `context_length`), `POST /v1/chat/completions` blocking + SSE. `Reply {when, content, delay_ms, status, account, retry_after}`, positional order with the last reply repeating, `/<account>/v1/…` scripts with their own cursors. JSON hand-rolled on purpose — a double sharing wire code with the thing under test cannot catch a wire bug |
| `src/harness/mock_cli.rs` | Stand-in for `claude`/`opencode` (`pooprusteek mock-cli <scenario>`), used through `POOPRUSTEEK_CLI_*` on harness runs. Scenarios cover success, 429, silence, cut-off, grandchildren, exit codes, old version. |

## SANDBOX (Docker — see `sandbox/README.md`)
| File | Purpose |
|------|---------|
| `sandbox/Dockerfile` | 2-stage: `rust:1.91-trixie` builder (**trixie, not bookworm** — the prebuilt static ONNX Runtime needs glibc >= 2.38 for `__isoc23_strtoll`; BuildKit cache mounts, `BUILD_PROFILE` dev/release, `CARGO_BUILD_JOBS=4` so the ort/wasmtime link doesn't OOM the WSL2 VM) → `debian:trixie-slim` runtime (bash/git/curl/jq/tini, non-root `agent`, explicit XDG paths, `libonnxruntime*.so` copied out) |
| `sandbox/docker-compose.yml` | `sandbox` (one-shot `run --rm`, data volume + `./out` bind, `cap_drop: ALL`, `no-new-privileges`, pids/mem caps) + `mock` (long-running scripted provider, reachable as `http://mock:811/v1`) |
| `sandbox/entrypoint.sh` | Renders `config.template.toml` with `POOPRUSTEEK_TOKEN` at run time (never in an image layer), points skills at `/opt/sandbox/skills`, lets bare harness subcommands omit the binary name |
| `sandbox/sandbox.ps1` / `.sh` | Control CLI: `build`/`doctor`/`shell`/`exec`/`scenario`/`suite`/`mine`/`mock`/`stop`/`report`/`reset` |
| `sandbox/scenarios/live/*.toml` | Live scenarios: no-tool answer, shell reads workspace, denied-approval reporting, sub-agent spawn, RAG hint fires |
| `sandbox/scenarios/mock/*.toml` | Deterministic scenarios: malformed-tool-call recovery, clean failure on 429, gateway fallback (`falls-back-after-429`), CLI refusal → API (`cli-refusal-falls-back-to-api`), compaction rung 1, resume, project instructions, edits/plan/DSML |
| `sandbox/mock-scripts/*.toml` | Scripted replies for the mock provider, incl. per-account gateway scripts (`gateway-fallback`, `cli-fallback`) |
| `sandbox/gateway/*.toml` | Full configs for gateway scenarios (`two-mock-accounts`, `cli-then-api`) — `--config` for the run |
| `sandbox/fixtures/tiny-repo/` | Read-only workspace scenarios run against (declares version `0.4.2`, which expectations assert on) |

## OTHER
| File | Purpose |
|------|---------|
| `src/acp/server.rs` | ACP JSON-RPC-over-stdio server (`--acp`) — nested-runtime panic fixed with `block_in_place` + `Handle::current()` | ~185 |
| `src/acp/types.rs` | ACP request/response/content types |
| `src/skills/mod.rs` | `SkillDefinition`, `SkillSource`, frontmatter parse — now keeps repeated keys instead of only the first occurrence |
| `src/skills/discovery.rs` | Skill discovery (many dirs), formats; tilde expansion fixed via `util::expand_tilde` | ~280 |
| `src/semantic/mod.rs` | `SemanticService` — off-loop init handle over both corpora (skills + MCP tools); `match_prompt` (one query embedding, both corpora), `update_mcp_tools` (re-embed on server changes), `search_tools` (semantic → lexical fallback), `render_hint` |
| `src/semantic/embedder.rs` | fastembed wrapper pinned to multilingual-e5-small; e5 `query:`/`passage:` prefix contract, L2-normalized outputs; model cache `Config::data_dir()/models` |
| `src/semantic/sparse.rs` | Stemmed TF-IDF sparse vectors (ru/en Snowball) — lexical half of the hybrid match |
| `src/semantic/index.rs` | `HybridIndex` — generic dense+sparse ranker with RRF fusion and the dense-floor/lexical-overlap gate |
| `src/semantic/matcher.rs` | Typed corpora over `HybridIndex`: `SkillCorpus` (skips enabled), `McpCorpus` (carries input_schema in matches) |
| `src/semantic/history.rs` | `HistoryStore` — persistent message-history index (chunked user/assistant messages of saved sessions; JSON + base64 vectors via `atomic_write`; per-session watermarks; model-stamp wipe; 50k cap) |
| `src/semantic/eval.rs` | Retrieval eval: skill + MCP fixtures → MRR, history E2E roundtrip (`#[ignore]`, need the model). Latest: skills 0.927, MCP 0.836 |
| `src/context/mod.rs` | Context-compaction ladder, peer of `semantic/` — module doc points at `.docs/context-compaction.md`; re-exports `budget::{ContextBudget, budget_tokens, conversation_tokens}`, `spec::ContextSpec`, `tool_output::cap_tool_output`; `PRUNE_TRIGGER_PERCENT` (70) gates rung 1, `SESSION_RESET_PERCENT` (90) gates rung 2; `modes`/`summary`/`compact` are rung 3 |
| `src/context/budget.rs` | Step 1 (measurement only, 2026-08-26): `budget_tokens` (`chars/3` estimate), `conversation_tokens`, `ContextBudget`/`BudgetSnapshot`/`WindowSource` — `usable()` returns `None` when the window is unknown or the reserve swallows it (invariant 12) |
| `src/context/tool_output.rs` | Step 2 / ladder rung 0 (2026-08-26): `cap_tool_output(text, limit_chars)` — keeps 20% head + 80% tail with a cut-count marker, char-boundary safe. Applied in `run_agent_loop` (`src/agent/runner.rs`) and `run_sub_agent` (`src/agent/sub_agent.rs`), both fed `TurnSpec.tool_output_limit` / `[context] tool_output_limit` (default 10 000 chars) |
| `src/context/prune.rs` | Step 3 / ladder rung 1 (2026-08-26): `plan_prune(messages, protect_tokens)` — oldest-first tool-result victims, walking backwards from the in-flight tail (`in_flight_tail_start`, protected unconditionally); `freed_tokens`, `cleared_marker`/`is_cleared`, `spill_file_name` (sanitises a model-supplied tool-call id to `[A-Za-z0-9_-]`). Pure — `agent/runner.rs::prune_tool_output` does the spilling/rewriting and is skipped outright when `LLMProvider::keeps_server_side_history()` is true (DeepSeek) |
| `src/context/modes.rs` | Step 5 / ladder rung 3, where to cut (2026-08-26): `CompactMode` (1 first+last verbatim, 2 chunked oldest half, 3 all but the last turn; `from_number` falls back to 1) and `plan()` → `CompactPlan { head, summarize, tail }`. Pure index maths — turn boundaries from `turn_starts` (a turn owns its tool calls, so a cut never splits call from result), `MODE2_CHUNK_TOKENS` (2 000, chunk *size* not chunk count), `MODE1_HEAD_SHARE` (the opening turn is kept only under a quarter of the usable window). Fewer than two turns → empty plan |
| `src/context/summary.rs` | Step 5 / ladder rung 3, what to ask (2026-08-26): `build_request` (opencode-style `<template>`, five sections with `(none)`, plus merge rules when a `<prior-summary>` exists), `validate` (every heading or the reply is refused — a truncated form must not become the whole context), `observed_facts` (`## Tools Used` computed from tool messages, §5.4 — never asked of the model). `TOOL_RESULT_CHARS_FOR_SUMMARY` = 2 000 cuts tool bodies before the summariser. A test asserts the prompt never asks for a compression ratio |
| `src/context/steps.rs` | Rung 3 inside one turn (2026-12-14): `plan` picks old steps after the turn start up to the protected tail, ≤ half the usable window; `span_range` finds the same steps by two tool-call ids in any copy of the history; `replace_range` keeps `ui_only` notes; `summarize` uses the `/compact` form with a leading summary as prior. Driven by `runner::summarize_old_steps` at `STEP_SUMMARY_PERCENT` (85) | ~250 incl. tests |
| `src/context/compact.rs` | Step 5 / ladder rung 3, the executor (2026-08-26): `compact(provider, messages, mode, usable, model)` → `CompactOutcome { messages, calls, before_tokens, after_tokens }`. One model call per chunk at `SUMMARY_MAX_TOKENS` = 4 096 / `temperature 0.2`; summary re-enters as a **user** message prefixed `SUMMARY_PREFIX` (`[Context summary]`), which the next run detects and merges instead of summarising a summary (first chunk only). Refuses and keeps the original history when the reply is short of a section or the summary is not smaller. Knows nothing of `App` (invariant 6) |
| `src/context/spec.rs` | `ContextSpec` — the per-turn ladder settings (`auto_compact`, window, `preserve_recent_tokens`, spill dir under `data_dir/tool-output/<session>/`), carried on `TurnSpec.context` from every call site (TUI, sidechat, harness). `Default` keeps the ladder off |
| `src/tools/read_file.rs` | `read_file` builtin (2026-08-26) — paged UTF-8 read (1-based `offset`/`limit`, default 400 lines), UTF-16 decoded via `util::decode_process_output`, blocking read on `spawn_blocking`. The model's way to fetch a rung-1-cleared tool body back from disk |
| `src/tools/tool_search.rs` | `tool_search` builtin — capability search over MCP tools, returns full definitions; lexical fallback pre-init. The escape hatch for deferred MCP schemas |
| `src/tools/history_search.rs` | `history_search` builtin — agent-facing search over past sessions (session id + title + date + excerpt per hit) |
| `src/app/search.rs` | `View::Search` state: query `InputState`, matches in ranker order, pure `visible_indices` (role filter → per-session dedup → sort), `spawn_history_search` |
| `src/app/resume.rs`, `src/app/keys/resume.rs`, `src/tui/render/resume.rs` | `/resume` (= `/sessions`) full-screen session picker: folder scope + Tab, title filter, scrollbar (2026-11-14). Row shared with the home screen: `src/tui/render/session_row.rs` |
| `src/tui/render/welcome.rs` | Home screen, drawn on its own: `center` (logo, boxed input, recent sessions) and `sheet` (question, chips); `visible_sessions` feeds the landing keys (2026-11-14) |
| `src/app/ui_prefs.rs`, `src/commands/defs/view.rs` | `/panel`, `/landing` and Ctrl+B: change `[ui] panel` / `[ui] landing` and save |
| `src/app/keys/search.rs` | Search-screen keys — two focus zones (query text vs results hotkeys: s/r/u/Enter-open/q) |
| `src/tui/render/search.rs` | Search-screen render: query box w/ drawn cursor, filter chips bar, 3-row result items, selection-derived scroll |
| `src/util.rs` | `atomic_write` (now actually used everywhere), `expand_tilde` (single shared impl), `truncate_at_char_boundary` |
| `src/cli/onboarding.rs` | **DELETED** — replaced by `View::Onboarding` in-TUI flow | — |
| `src/cli/file_mentions.rs` | `@file:line` expansion — line-range clamp fixed (was an out-of-bounds slice panic) | ~120 |
| `assets/prompts/` | base/tools/compact/goal-evaluator + persona & figma prompts |
| `assets/sha3_wasm_bg.*.wasm` | DeepSeek PoW solver blob |
| `.github/workflows/ci.yml` | Checks on every push/PR to `main`/`develop`; a `develop` push additionally builds via `build.yml` and publishes the rolling `dev` prerelease (`publish-dev` job) — the `dev` update channel |
| `.github/workflows/checks.yml` | Reusable: tests on windows/ubuntu/macos + `fmt --check` + `clippy -D warnings` |
| `.github/workflows/build.yml` | Reusable: release binaries (windows-x86_64, windows-arm64, linux-x86_64, linux-arm64, macos-arm64) + the Windows installer (Inno Setup 7.1.0 over `packaging/windows/pooprusteek.iss`) |
| `.github/workflows/release.yml` | Tag-triggered (`v*`) stable release — the `stable` update channel |
| `.githooks/pre-commit` | Локальная проверка перед коммитом: `cargo fmt --check` + `clippy -D warnings` + тесты. Включается `git config core.hooksPath .githooks` |
| `packaging/windows/pooprusteek.iss` | Inno Setup script → `pooprusteek-setup.exe` (per-user install under `%LOCALAPPDATA%\Programs\Pooprusteek`, PATH, Start-menu shortcut, uninstall asks to delete `%APPDATA%\pooprusteek`) |
| `scripts/release.sh` | `patch\|minor\|major\|X.Y.Z [--dry-run] [--yes]` — bumps `Cargo.toml`, tags `vX.Y.Z`, pushes the tag to trigger `release.yml` |
| `scripts/install.sh` | `curl \| sh` installer for macOS arm64 / Linux — `~/.local/bin`, `--dir`, `--channel`, `--uninstall` |
| `scripts/ci/package.sh`, `scripts/ci/make-manifest.sh`, `scripts/ci/collect-assets.sh`, `scripts/ci/changelog-section.sh` | CI helpers shared by `build.yml`/`release.yml`: per-target packaging, `manifest.json` generation (version/tag/commit/asset hashes), asset collection, changelog-section extraction |
| `scripts/render-release-notes.sh` | Подстановка `{{VAR}}` в шаблон заметок к выпуску; общий для `ci.yml` (`publish-dev`), `release.yml` и `.gitlab-ci.yml`, чтобы все конвейеры давали одинаковый текст |
| `scripts/dev-release.template.md` | Шаблон заметок катящегося `dev`-релиза (used by `ci.yml`'s `publish-dev` job) |
| `scripts/stable-release.template.md` | Шаблон заметок стабильного релиза (used by `release.yml`) |
| `scripts/find-ai-marks.{sh,ps1}` | Поиск в последних N коммитах (по умолчанию 20) со-авторства и прочих следов ИИ-агентов: трейлеры `Co-authored-by`/`Generated-by`, адреса ИИ-сервисов, фразы о генерации, 🤖, ИИ-имена в `%an/%ae/%cn/%ce`. Две версии дают одинаковый вывод; коды возврата 0/1/2 (чисто / нашлось / ошибка запуска), так что годится и для проверки в конвейере |
| `CLAUDE.md` | Repo-root bridge that points Claude Code at `.memories/INDEX.md` |
| `.docs/` | Human docs (partly aspirational — trust code/`.memories` over it). `review-2026-08-26-rust.md`: full-codebase review, 20 findings, source of record for BUGS.md's open review items. `vision-local-image-understanding.md`: local image-understanding research/plan, Stage 0 done (see JOURNAL/2026-08-26.md). `context-compaction.md`: context-compaction research/plan (decided 2026-08-26; step 1/measurement shipped same day, rest not implemented), closes review #3/#4 — see `PLANS.md`/`BUGS.md` |

> Sizes above are **approximate** (rounded, several files grew/shrank this session) — anchor to function/struct names, not line counts, when citing something specific.

## CROSS-REFERENCES
- Provider ↔ Agent: `runner.rs` → `LLMProvider::complete_stream()`, spawned as its own task so the idle guard races live network I/O
- Agent ↔ Tools: `runner.rs` → `ToolRegistry::execute()` / `MCPManager::call_tool()` via lock-free `client_for(name)` handles — the agent/runner never holds the `MCPManager` mutex across the network `.await`
- App ↔ MCP: `app/mod.rs` owns `Arc<Mutex<MCPManager>>`; the lock is held only for short synchronous operations (status polling uses `try_lock`), never across a tool call
- App ↔ TUI: `app/mod.rs` → `render.rs`, but only when `run_loop`'s dirty flag is set (event batching, not every tick)
- App ↔ Agent: every turn launches via `AgentRuntime::spawn(TurnSpec)` (`app/runtime.rs`); spawned task ↔ main loop via `AppEvent` channels (tagged with `ConversationId`) + `Notify` handshakes
- Conversations: `App.state.conversations: Conversations` (`app/conversation.rs`) — one focused, others background; агентские события идут через `on_agent_event` (`app/mod.rs`) → `reduce::apply` → `reduce::turn_tail` (`app/reduce.rs`). Развилка по **виду** беседы, не по фокусу, поэтому побочный чат сворачивается в родителя даже будучи на экране
- Each `Conversation` owns its **own forked provider** (`LLMProvider::fork()`) → isolated DeepSeek session, no `parent_message_id` cross-talk
