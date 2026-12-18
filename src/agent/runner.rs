use crate::agent::continuation::{MAX_CONTINUATIONS, continue_cut_off};
use crate::agent::repeat_guard::{RepeatGuard, stuck_message};
use crate::agent::retry::{MAX_EMPTY_RESPONSE_RETRIES, MAX_MALFORMED_TOOL_RETRIES, RetryBudget};
use crate::agent::silence::{Silence, SilenceGuard};
use crate::agent::stream::{StreamEnd, StreamOutcome, StreamVerdict, collect_stream};
use crate::agent::tool_parser::{
    ParseCtx, ParsedReply, ReasoningTracker, StreamTextTracker, ToolCatalog, parse_step, parse_text,
};
use crate::agent::tools_step::{ToolExecContext, run_tool_calls};
use crate::agent::trace::{self, StepTrace};
use crate::app::conversation::ConversationId;
use crate::app::events::{AgentEvent, AgentResult, AppEvent, ToolCallInfo};
use crate::app::runtime::TurnSpec;
use crate::debug_log;
use crate::mcp::MCPManager;
use crate::provider::{ChatMessage, CompletionRequest, LLMProvider, Role};
use crate::semantic::SemanticService;
use crate::tools::ToolDefinition;
use crate::tools::registry::ToolRegistry;
use std::sync::Arc;
use tokio::sync::mpsc;

/// Провести один ход. События помечены чатом хода, чтобы приложение несло их
/// куда нужно. Ход без человека отклоняет `question`, `timer` и вложенный `task`.
pub async fn run_agent_loop(
    spec: TurnSpec,
    tools: Arc<ToolRegistry>,
    mcp: Arc<tokio::sync::Mutex<MCPManager>>,
    semantic: Arc<SemanticService>,
    event_tx: mpsc::UnboundedSender<AppEvent>,
) {
    let TurnSpec {
        conversation,
        provider,
        mut messages,
        system_prompt,
        model,
        temperature,
        max_tokens,
        max_steps,
        max_tools_per_step,
        unattended,
        mut gate,
        tool_output_limit,
        context,
        control,
    } = spec;
    let mut collected_tool_calls = Vec::new();
    let mut retries = RetryBudget::default();
    let mut compaction = CompactionState::default();
    let mut repeats = RepeatGuard::default();
    let mut silence = SilenceGuard::default();
    let catalog = ToolCatalog::snapshot(&tools, &mcp).await;
    let mut native_tools = native_tool_definitions(&provider, &tools, &mcp, &gate).await;
    // Суб-агент получает исходный промпт и сам добавляет свои ограничения.
    let mut model_prompt = gate.decorate(&system_prompt);

    inject_semantic_hint(conversation, &semantic, &mut messages).await;

    let compaction_ctx = CompactionCtx {
        conversation,
        provider: &provider,
        context: &context,
        system_prompt: &system_prompt,
        event_tx: &event_tx,
        model: &model,
        turn_from: messages.len(),
    };

    for step in 0..max_steps {
        let trace = StepTrace::new(conversation, step + 1, max_steps);
        // Человек мог переключить план или написать, пока шёл прошлый шаг.
        if let Some(control) = &control {
            if control.plan() != gate.plan {
                gate.plan = control.plan();
                model_prompt = gate.decorate(&system_prompt);
                native_tools = native_tool_definitions(&provider, &tools, &mcp, &gate).await;
                messages.push(ChatMessage::system(plan_switched_note(gate.plan)));
            }
            for steer in control.take_steer() {
                messages.push(steer.message.clone());
                emit(&event_tx, conversation, AgentEvent::Message(steer.message));
            }
        }
        trace.start(messages.len());
        let ctx = ToolExecContext {
            conversation,
            provider: &provider,
            tools: &tools,
            mcp: &mcp,
            system_prompt: &system_prompt,
            model: &model,
            temperature,
            max_tokens,
            max_steps,
            max_tools_per_step,
            unattended,
            gate: &gate,
            tool_output_limit,
            event_tx: &event_tx,
            semantic: &semantic,
            context: &context,
        };

        let used = apply_ladder(&compaction_ctx, &mut messages, &mut compaction).await;

        ctx.emit(AgentEvent::BeginAssistantMessage);
        let request = build_step_request(
            &model_prompt,
            &messages,
            &native_tools,
            &model,
            temperature,
            max_tokens,
        );
        ctx.emit(AgentEvent::ContextUsage(used));

        let sent = messages.len();
        let outcome = stream_step(conversation, &provider, request, &event_tx).await;
        if let Some(usage) = &outcome.usage {
            compaction.measured = Some(Measured {
                tokens: usage.prompt_tokens.saturating_add(usage.completion_tokens),
                sent,
            });
        }
        let notes = classify_stream(&outcome, &trace);
        let mut truncated = notes.truncated;
        let mut provider_error = notes.provider_error;
        // Замолчавшего провайдера не просят продолжать: это ещё один срок тишины.
        let continuable = !matches!(
            outcome.verdict(),
            StreamVerdict::Failed(_) | StreamVerdict::IdleTimeout
        );
        // Обрыв именно лимитом вывода: совет «дроби» верен, только если причина — он.
        let cut_by_limit = truncated.is_some();
        let mut cut_by_output_limit = false;
        let StreamOutcome {
            text: raw,
            got_stop,
            tool_calls: native_calls,
            ..
        } = outcome;
        let parse_ctx = ParseCtx {
            catalog: &catalog,
            tool_outputs: tool_outputs(&messages),
            unattended,
        };

        let raw = if continuable && native_calls.is_empty() {
            let base = build_step_request(
                &model_prompt,
                &messages,
                &native_tools,
                &model,
                temperature,
                max_tokens,
            );
            let continued = continue_cut_off(
                &provider,
                &base,
                raw,
                |text| parse_text(text, &parse_ctx).cut_at,
                |attempt| {
                    ctx.emit(AgentEvent::Message(ChatMessage::ui_system(&format!(
                        "↻ The reply was cut off mid tool call — asking the model to continue ({attempt}/{MAX_CONTINUATIONS})"
                    ))))
                },
            )
            .await;
            if continued.attempts > 0 {
                trace.continued(
                    continued.attempts,
                    continued.failure.as_deref(),
                    continued.text.len(),
                );
                if continued.failure.is_none() {
                    // Обрыв закрыт дозапросом — жалобы на стрим больше не про этот ответ.
                    provider_error = None;
                    truncated = None;
                } else {
                    cut_by_output_limit = cut_by_limit;
                }
            }
            continued.text
        } else {
            raw
        };
        // Модели тоже: иначе она не знает, что её ответ обрезан.
        if let Some(notice) = &truncated {
            ctx.emit(AgentEvent::Message(ChatMessage::system(notice)));
        }

        let ParsedReply {
            calls: tool_calls,
            errors: mut parse_errors,
            visible: visible_text,
            suspect,
            ..
        } = parse_step(&raw, &native_calls, &parse_ctx);
        // Рядом с выполненными вызовами неразобранная разметка идёт в ту же
        // заметку: бюджет повтора на неё не тратится.
        if !tool_calls.is_empty()
            && let Some(suspect) = &suspect
        {
            parse_errors.push(unparsed_markup(suspect));
        }
        trace.parsed(
            got_stop,
            provider_error.as_deref(),
            &raw,
            &visible_text,
            &tool_calls,
        );

        // Оборванный стрим, из которого всё же вынулся целый вызов, — не
        // повод терять ход: продолжаем и предупреждаем.
        if let Some(error) = provider_error {
            if tool_calls.is_empty() {
                ctx.emit(AgentEvent::Failed(turn_failure(
                    &error,
                    &collected_tool_calls,
                )));
                return;
            }
            trace.salvaged(&error, tool_calls.len());
            ctx.emit(AgentEvent::Message(ChatMessage::ui_system(
                "Warning: stream ended early, but a complete tool call was recovered. Continuing.",
            )));
        }

        if tool_calls.is_empty() {
            match finish_or_retry(
                &ctx,
                &trace,
                &mut retries,
                &mut messages,
                StepText {
                    raw: &raw,
                    visible: &visible_text,
                    parse_errors: &parse_errors,
                    suspect: suspect.as_deref(),
                    cut_by_output_limit,
                },
                &collected_tool_calls,
            ) {
                StepEnd::Retry => continue,
                // Ответ готов, но человек успел написать: ход продолжается с его сообщением.
                StepEnd::Answer(_) if control.as_ref().is_some_and(|c| c.has_steer()) => continue,
                StepEnd::Answer(text) => {
                    trace.turn_done(&text, collected_tool_calls.len());
                    ctx.emit(AgentEvent::Done(AgentResult {
                        text,
                        tool_calls: collected_tool_calls,
                        truncated,
                    }));
                    return;
                }
                StepEnd::GiveUp => return,
            }
        }

        let mut assistant = ChatMessage::assistant(&visible_text);
        assistant.tool_calls = native_calls.clone();
        if provider.keeps_reasoning() {
            assistant.reasoning = crate::provider::openai_compat::split_reasoning(&raw).0;
        }
        messages.push(assistant);
        let spoke = !visible_text.trim().is_empty();
        // Закрываем сообщение всегда: событие и прикрепляет вызовы к копии
        // приложения, и решает, пустышка ли это. Раньше здесь был сброс,
        // который в родном протоколе стирал бы шаг целиком.
        ctx.emit(AgentEvent::EndAssistantMessage {
            tool_calls: native_calls,
            text: visible_text,
        });
        let handled: Vec<String> = tool_calls.iter().map(|call| call.name.clone()).collect();
        run_tool_calls(
            tool_calls,
            &ctx,
            &trace,
            &mut messages,
            &mut collected_tool_calls,
            &mut repeats,
        )
        .await;
        if repeats.stuck() {
            ctx.emit(AgentEvent::Failed(turn_failure(
                &stuck_message(),
                &collected_tool_calls,
            )));
            return;
        }
        match silence.step(spoke) {
            Silence::Fine => {}
            Silence::Nudge(steps) => {
                messages.push(ChatMessage::user(&crate::agent::silence::nudge_message(
                    steps,
                )));
                ctx.emit(AgentEvent::Message(ChatMessage::ui_system(&format!(
                    "⚠ {steps} tool calls without a word from the model — asking it for a status"
                ))));
            }
            Silence::Stop(steps) => {
                ctx.emit(AgentEvent::Failed(turn_failure(
                    &crate::agent::silence::stop_reason(steps),
                    &collected_tool_calls,
                )));
                return;
            }
        }
        retries.reset();
        if !parse_errors.is_empty() {
            trace.malformed_beside_calls(handled.len(), &parse_errors);
            messages.push(ChatMessage::system(&beside_calls_note(
                &parse_errors,
                &handled,
            )));
            ctx.emit(AgentEvent::Message(ChatMessage::ui_system(
                "⚠ Some tool calls could not be parsed — the rest ran, asking the model to re-send the broken ones",
            )));
        }
    }

    trace::turn_out_of_steps(conversation, max_steps, collected_tool_calls.len());
    emit(
        &event_tx,
        conversation,
        AgentEvent::Failed(turn_failure(
            &format!("Reached the limit of {max_steps} agent steps before a final answer."),
            &collected_tool_calls,
        )),
    );
}

/// Событие хода вне шага, где `ToolExecContext` ещё или уже не собран.
fn emit(
    event_tx: &mpsc::UnboundedSender<AppEvent>,
    conversation: ConversationId,
    event: AgentEvent,
) {
    let _ = event_tx.send(AppEvent::Agent {
        conversation,
        event,
    });
}

/// Модели о переключении плана посреди хода: промпт и инструменты уже другие.
fn plan_switched_note(on: bool) -> &'static str {
    if on {
        "The user switched PLAN MODE on: from now on investigate and propose only, do not change files or run commands that change anything."
    } else {
        "The user switched PLAN MODE off: you may now edit files and run commands to carry out the plan."
    }
}

/// Сколько места у причины в тексте провала хода.
const TURN_FAILURE_REASON_BYTES: usize = 400;

/// Провал хода со списком того, что он успел сделать: без списка повтор
/// запроса ложится поверх уже изменённых файлов. Читают и человек, и модель.
fn turn_failure(reason: &str, done: &[ToolCallInfo]) -> String {
    // Причина бывает длинной (тело ответа, битые вызовы) — список важнее.
    let reason = crate::util::truncate_with_ellipsis(reason, TURN_FAILURE_REASON_BYTES);
    if done.is_empty() {
        return format!("{reason} Nothing was run in this turn, so nothing was changed.");
    }
    let mut names: Vec<&str> = Vec::new();
    for call in done {
        if !names.contains(&call.name.as_str()) {
            names.push(&call.name);
        }
    }
    format!(
        "{reason} Before that, this turn had already run {} tool call(s) ({}), so some work may already be done — check it before repeating.",
        done.len(),
        names.join(", ")
    )
}

/// Пройти ступени компакции и вернуть заполненность окна для этого шага.
///
/// Зовётся на каждом шаге, а не на границе хода: один ход бывает в дюжину
/// вызовов, и после роста истории её больше никто не проверит.
async fn apply_ladder(
    ctx: &CompactionCtx<'_>,
    messages: &mut Vec<ChatMessage>,
    compaction: &mut CompactionState,
) -> u32 {
    // Мерим здесь: только это место видит, что реально уходит на провод.
    let mut used = context_used(
        ctx.provider,
        ctx.system_prompt,
        messages,
        compaction.measured,
    );
    // Переписанная история сервером ещё не мерена: снова оценка.
    if prune_tool_output(ctx, used, messages, compaction).await {
        compaction.measured = None;
        used = context_used(ctx.provider, ctx.system_prompt, messages, None);
    }
    // Ступень 2 на том же чекпойнте и с порогом выше: ступень 1 бесплатна,
    // поэтому право первого отказа у неё.
    if reset_server_session(ctx, used, messages, compaction).await {
        compaction.measured = None;
        used = context_used(ctx.provider, ctx.system_prompt, messages, None);
    }
    if summarize_old_steps(ctx, used, messages, compaction).await {
        compaction.measured = None;
        used = context_used(ctx.provider, ctx.system_prompt, messages, None);
    }
    used
}

/// Чем кончился шаг без вызовов инструментов.
enum StepEnd {
    /// Модель попросили переписать — идём на следующий шаг.
    Retry,
    /// Готовый ответ хода.
    Answer(String),
    /// Ход провален, событие уже отправлено.
    GiveUp,
}

/// Что цикл узнал о закончившемся стриме: жалоба провайдера (её ещё можно
/// пережить, если из текста вынулся целый вызов) и пометка об обрыве по лимиту.
#[derive(Default)]
struct StreamNotes {
    provider_error: Option<String>,
    truncated: Option<String>,
}

fn classify_stream(outcome: &StreamOutcome, trace: &StepTrace) -> StreamNotes {
    let verdict = outcome.verdict();
    // Таймаут — это своя строка; вторая про «закрылся без stop» удвоила бы
    // его в отчёте `mine`, где каждая запись считается отдельно.
    if !outcome.got_stop && verdict != StreamVerdict::IdleTimeout {
        trace.stream_closed(outcome.text.len());
    }
    match &outcome.end {
        StreamEnd::Completed if outcome.got_stop => trace.provider_ok(outcome.text.len()),
        StreamEnd::ProviderError(error) => {
            trace.error(&format!("reason=provider_error error={error}"))
        }
        StreamEnd::TaskFailed(error) => {
            trace.error(&format!("reason=stream_task_join_error error={error}"))
        }
        StreamEnd::IdleTimeout(_) | StreamEnd::Completed => {}
    }
    match verdict {
        // Тайм-аут не убивает ход сразу: целый вызов, пришедший до тишины, спасаем.
        StreamVerdict::IdleTimeout => {
            trace.error("reason=stream_timeout");
            let waited = match outcome.end {
                StreamEnd::IdleTimeout(waited) => waited,
                _ => crate::agent::stream::idle_timeout(),
            };
            StreamNotes {
                provider_error: Some(format!(
                    "Stream timed out ({}).",
                    crate::agent::stream::silence_message(waited)
                )),
                ..StreamNotes::default()
            }
        }
        StreamVerdict::Ok => StreamNotes::default(),
        // Ответ дописан, но обрезан. Раньше это был `ClosedWithoutStop`, то
        // есть ошибка, и готовый текст выбрасывался.
        StreamVerdict::Finished(reason) => StreamNotes {
            truncated: Some(trace.truncated(&reason, outcome.text.len())),
            ..StreamNotes::default()
        },
        StreamVerdict::ClosedWithoutStop => StreamNotes {
            provider_error: Some(trace.closed_without_stop(outcome.text.len())),
            ..StreamNotes::default()
        },
        StreamVerdict::Failed(error) => StreamNotes {
            provider_error: Some(error),
            ..StreamNotes::default()
        },
    }
}

/// Что шаг вынул из ответа модели, кроме самих вызовов: сырой текст (его
/// ждёт провайдер с полной историей), видимая часть и ошибки разбора.
/// Вместе, потому что порознь они не значат ничего и разъезжаются по
/// сигнатурам.
struct StepText<'a> {
    raw: &'a str,
    visible: &'a str,
    parse_errors: &'a [String],
    /// Имя инструмента в разметке, которую никто не разобрал.
    suspect: Option<&'a str>,
    /// Вызов оборван лимитом вывода (`length`), и дозапросы его не закрыли.
    cut_by_output_limit: bool,
}

/// Закрыть сообщение шага без вызовов его итоговым текстом; пустое сбрасывается.
fn end_message(ctx: &ToolExecContext<'_>, text: &str) {
    ctx.emit(AgentEvent::EndAssistantMessage {
        tool_calls: Vec::new(),
        text: text.to_string(),
    });
}

/// Шаг без вызовов инструментов: сломанный `<tool_use>`, пустой ответ или
/// готовый текст. Границы повторов держит `RetryBudget`.
fn finish_or_retry(
    ctx: &ToolExecContext<'_>,
    trace: &StepTrace,
    retries: &mut RetryBudget,
    messages: &mut Vec<ChatMessage>,
    step: StepText<'_>,
    done_so_far: &[ToolCallInfo],
) -> StepEnd {
    let StepText {
        raw,
        visible,
        parse_errors,
        suspect,
        cut_by_output_limit,
    } = step;
    // Ноль разобранных вызовов при непустых ошибках — это сломанный блок, а
    // не финальный ответ. Молча закончить ход здесь и значило «агент завис».
    if !parse_errors.is_empty() {
        // Обрыв по лимиту вывода — не ошибка формата: «перепиши так же» снова
        // упрётся в лимит, модели надо дробить.
        let (feedback, notice) = if cut_by_output_limit {
            (
                OUTPUT_LIMIT_FEEDBACK.to_string(),
                "⚠ The reply hit the output limit mid tool call — asking the model to split it",
            )
        } else {
            (
                malformed_tool_feedback(parse_errors),
                "⚠ Malformed tool call — asking the model to retry",
            )
        };
        if let Some(attempt) = retries.take_malformed() {
            end_message(ctx, visible);
            // Кладём сырое: провайдеру с полной историей нужно увидеть ошибку.
            messages.push(ChatMessage::assistant(raw));
            messages.push(ChatMessage::user(&feedback));
            trace.malformed(attempt, MAX_MALFORMED_TOOL_RETRIES, parse_errors);
            ctx.emit(AgentEvent::Message(ChatMessage::ui_system(&format!(
                "{notice} ({attempt}/{MAX_MALFORMED_TOOL_RETRIES})"
            ))));
            return StepEnd::Retry;
        }
        // Бюджет кончился: ход провален, а не «отвечен» прозой перед вызовом.
        trace.malformed_exhausted(parse_errors);
        trace.turn_error(&format!(
            "status=malformed_exhausted tool_calls={}",
            done_so_far.len()
        ));
        end_message(ctx, visible);
        let reason = if cut_by_output_limit {
            "The model's tool call kept exceeding the output limit and was never run.".to_string()
        } else {
            format!(
                "The model kept sending tool calls that could not be parsed ({}).",
                parse_errors.join("; ")
            )
        };
        ctx.emit(AgentEvent::Failed(turn_failure(&reason, done_so_far)));
        return StepEnd::GiveUp;
    }

    // Похоже на вызов, но ни один формат его не взял. Одна попытка: если
    // модель ответит тем же, это был пример, и ответ отдаётся как есть.
    if parse_errors.is_empty()
        && let Some(suspect) = suspect
        && retries.take_residue().is_some()
    {
        end_message(ctx, visible);
        messages.push(ChatMessage::assistant(raw));
        messages.push(ChatMessage::system(&unparsed_markup_feedback(suspect)));
        trace.unparsed_markup(suspect);
        ctx.emit(AgentEvent::Message(ChatMessage::ui_system(
            "⚠ The reply looks like a tool call in a format the agent could not read — asking the model to re-send it",
        )));
        return StepEnd::Retry;
    }

    end_message(ctx, visible);
    if !visible.is_empty() {
        messages.push(ChatMessage::assistant(visible));
        // «Создам три файла.» и конец хода: человек увидел бы уверенный ответ и пустую папку.
        // В режиме плана описать работу и остановиться — и есть правильный конец.
        if !ctx.gate.plan
            && let Some(sentence) = crate::agent::announce::announced_work(visible)
            && retries.take_announce().is_some()
        {
            messages.push(ChatMessage::user(&announced_work_feedback(&sentence)));
            trace.announced_work(&sentence);
            ctx.emit(AgentEvent::Message(ChatMessage::ui_system(
                "⚠ The reply announced work without doing it — asking the model to carry on",
            )));
            return StepEnd::Retry;
        }
        return StepEnd::Answer(visible.to_string());
    }

    // Ни текста, ни вызова — ход не сделал ничего. Считать это успехом и
    // значило вернуть «готово» над пустым каталогом.
    trace.empty_assistant();
    if let Some(attempt) = retries.take_empty() {
        messages.push(ChatMessage::user(EMPTY_RESPONSE_FEEDBACK));
        trace.empty_retry(attempt, MAX_EMPTY_RESPONSE_RETRIES);
        ctx.emit(AgentEvent::Message(ChatMessage::ui_system(&format!(
            "⚠ Empty reply from the model (attempt {attempt}/{MAX_EMPTY_RESPONSE_RETRIES}) — retrying"
        ))));
        return StepEnd::Retry;
    }
    trace.turn_error(&format!(
        "status=empty_response_exhausted tool_calls={}",
        done_so_far.len()
    ));
    ctx.emit(AgentEvent::Failed(turn_failure(
        "The model returned only empty replies.",
        done_so_far,
    )));
    StepEnd::GiveUp
}

/// How full the window is, from the one source that knows. A provider holding
/// the history itself counts what it was actually sent since its session
/// began — its `usage` tally is the real number; everyone else by the usage the
/// server reported for the last call plus an estimate of what was appended since,
/// or by the local history when no usage came back. `session_tokens` of a
/// provider that keeps no session is not that size.
///
/// The single caller feeds all three consumers — `AgentEvent::ContextUsage`,
/// rung 1 and rung 2 — from the same value, so the status bar can never
/// disagree with what the ladder acted on.
fn context_used(
    provider: &Arc<dyn LLMProvider>,
    system_prompt: &str,
    messages: &[ChatMessage],
    measured: Option<Measured>,
) -> u32 {
    if provider.keeps_server_side_history()
        && let Some(reported) = provider.session_tokens()
    {
        return reported;
    }
    // Ответ сервера покрывает запрос и свой ответ; дальше — оценка дописанного.
    if let Some(Measured { tokens, sent }) = measured
        && sent < messages.len()
    {
        let added = &messages[sent + 1..];
        let estimate = crate::context::conversation_tokens("", added)
            .saturating_sub(crate::context::conversation_tokens("", &[]));
        return tokens.saturating_add(estimate);
    }
    crate::context::conversation_tokens(system_prompt, messages)
}

/// Расход, сообщённый сервером: `tokens` — вход и выход вызова, отправленного
/// с `sent` сообщениями истории; ответ ляжет сообщением с индексом `sent`.
#[derive(Clone, Copy)]
struct Measured {
    tokens: u32,
    sent: usize,
}

/// What the ladder already did this turn. Each skip is logged once per turn,
/// not once per step, and rung 2 resets the session at most once.
#[derive(Default)]
struct CompactionState {
    /// Последний расход от сервера; `None` — сервер молчит или история переписана.
    measured: Option<Measured>,
    prune_skip_logged: bool,
    session_reset_done: bool,
    /// A re-seed judged pointless once stays judged: retrying it every step
    /// would repeat the whole estimate and the log line with it.
    reset_refused: bool,
    reset_skip_logged: bool,
    /// Свёртка шагов не удалась: в этом ходу её больше не пробуем.
    steps_refused: bool,
}

/// What every rung of the ladder needs and no rung changes. Built once per
/// turn; the history and the per-turn state are passed alongside it.
struct CompactionCtx<'a> {
    conversation: ConversationId,
    provider: &'a Arc<dyn LLMProvider>,
    context: &'a crate::context::ContextSpec,
    system_prompt: &'a str,
    event_tx: &'a mpsc::UnboundedSender<AppEvent>,
    model: &'a str,
    /// Первое сообщение шагов этого хода: всё до него свёртка не трогает.
    turn_from: usize,
}

/// Ступень 3 внутри хода: старые шаги длинного хода сворачиваются в сводку,
/// когда чистка тел не помогла. Провайдер с историей на сервере — дело ступени 2.
async fn summarize_old_steps(
    ctx: &CompactionCtx<'_>,
    used: u32,
    messages: &mut Vec<ChatMessage>,
    state: &mut CompactionState,
) -> bool {
    if !ctx.context.auto_compact || state.steps_refused || ctx.provider.keeps_server_side_history()
    {
        return false;
    }
    let Some(snapshot) = ctx.context.budget().snapshot(used) else {
        return false; // Unknown window: the ladder stays off (invariant 12).
    };
    if snapshot.percent_used() < crate::context::STEP_SUMMARY_PERCENT {
        return false;
    }
    let conversation = ctx.conversation;
    let skip = |state: &mut CompactionState, reason: &str| {
        state.steps_refused = true;
        debug_log::log(
            "context.step_summary.skipped",
            format!("conversation={conversation} reason={reason}"),
        );
        false
    };
    // Сводку читает та же модель: кусок больше половины окна она не осилит.
    let Some((span, range)) = crate::context::steps::plan(
        messages,
        ctx.turn_from,
        protect_tokens(ctx, &snapshot),
        snapshot.usable / 2,
    ) else {
        return skip(state, "no_old_steps");
    };
    let before = crate::context::conversation_tokens("", &messages[range.clone()]);
    if before < crate::context::prune::min_worthwhile_gain(snapshot.usable) {
        return skip(state, "small_gain");
    }
    let summarizer = ctx.provider.fork();
    let summary =
        match crate::context::steps::summarize(&summarizer, &messages[range.clone()], ctx.model)
            .await
        {
            Ok(summary) => summary,
            Err(error) => {
                tracing::warn!("step summary failed: {error}");
                return skip(state, "summariser_failed");
            }
        };
    let after = crate::context::conversation_tokens("", std::slice::from_ref(&summary));
    if after >= before {
        return skip(state, "not_smaller");
    }
    crate::context::steps::replace_range(messages, range, summary.clone());
    debug_log::log(
        "context.step_summary",
        format!(
            "conversation={conversation} before_tokens={before} after_tokens={after} percent_used={}",
            snapshot.percent_used()
        ),
    );
    let _ = ctx.event_tx.send(AppEvent::Agent {
        conversation,
        event: AgentEvent::StepsSummarized {
            span,
            summary,
            before_tokens: before,
            after_tokens: after,
        },
    });
    true
}

/// Rung 1 of the compaction ladder: once the window is filling up, clear the
/// bodies of the oldest tool results, spilling each full text to disk so
/// `read_file` can fetch it back. Rewrites this turn's message copy and emits
/// `ToolOutputCleared` so the app applies the same edit to its own history.
///
/// Takes the caller's already-computed `used` (one history walk per step) and
/// returns whether it rewrote anything, which makes that number stale.
///
/// Skipped entirely when the provider keeps the history on its own side: those
/// messages are never sent again, so clearing them costs a disk write for
/// nothing (`.docs/context-compaction.md` §2.1).
async fn prune_tool_output(
    ctx: &CompactionCtx<'_>,
    used: u32,
    messages: &mut [ChatMessage],
    state: &mut CompactionState,
) -> bool {
    if !ctx.context.auto_compact {
        return false;
    }
    if ctx.provider.keeps_server_side_history() {
        if !state.prune_skip_logged {
            state.prune_skip_logged = true;
            debug_log::log(
                "context.prune.skipped",
                format!(
                    "conversation={} reason=server_side_history",
                    ctx.conversation
                ),
            );
        }
        return false;
    }
    let Some(snapshot) = ctx.context.budget().snapshot(used) else {
        return false; // Unknown window: the ladder stays off (invariant 12).
    };
    if snapshot.percent_used() < crate::context::PRUNE_TRIGGER_PERCENT {
        return false;
    }
    // Правка истории сбивает кэш промпта у сервера: ради крох её не делаем, иначе
    // при почти полном окне чистка шла на каждом шаге и каждый раз всё перечитывалось.
    let victims = crate::context::prune::plan_prune(
        messages,
        protect_tokens(ctx, &snapshot),
        &ctx.context.spill_dir,
    );
    let freed = crate::context::prune::freed_tokens(messages, &victims);
    if freed < crate::context::prune::min_worthwhile_gain(snapshot.usable) {
        debug_log::log(
            "context.prune.skipped",
            format!(
                "conversation={} reason=small_gain freed_tokens={freed}",
                ctx.conversation
            ),
        );
        return false;
    }
    clear_tool_bodies(ctx, &snapshot, messages).await
}

/// Verbatim tail kept out of every rung's reach, in tokens: the explicit
/// setting, or a quarter of the usable window.
fn protect_tokens(
    ctx: &CompactionCtx<'_>,
    snapshot: &crate::context::budget::BudgetSnapshot,
) -> u32 {
    match ctx.context.preserve_recent_tokens {
        0 => (snapshot.usable / 4).clamp(2_000, 15_000),
        explicit => explicit,
    }
}

/// The clearing itself, without the decision to run it: spill the bodies of
/// the settled tool results, leave a marker in their place, tell the app.
/// Shared by rung 1 and by rung 2, which applies the same edit to the history
/// it is about to re-seed a fresh session with.
///
/// A body is traded for its marker only once it is on disk: a failed spill
/// leaves the result whole rather than naming a file that is not there.
async fn clear_tool_bodies(
    ctx: &CompactionCtx<'_>,
    snapshot: &crate::context::budget::BudgetSnapshot,
    messages: &mut [ChatMessage],
) -> bool {
    let victims = crate::context::prune::plan_prune(
        messages,
        protect_tokens(ctx, snapshot),
        &ctx.context.spill_dir,
    );
    if victims.is_empty() {
        return false;
    }

    let mut spills = Vec::with_capacity(victims.len());
    let mut markers = Vec::with_capacity(victims.len());
    for index in &victims {
        let Some(message) = messages.get(*index) else {
            continue;
        };
        // Named by tool-call id so a re-clear overwrites the same file; the id
        // is model output, so `spill_file_name` sanitises it into a file name.
        let name = crate::context::prune::spill_file_name(message.tool_call_id.as_deref(), *index);
        let path = ctx.context.spill_dir.join(name);
        markers.push((
            *index,
            crate::context::prune::cleared_marker(&path.to_string_lossy()),
        ));
        spills.push((*index, path, message.content.clone()));
    }
    // Blocking file I/O never runs on an async worker (invariant 9); awaited so
    // the spill exists before the model can be told to read it back.
    let written: Vec<usize> = tokio::task::spawn_blocking(move || {
        let mut written = Vec::with_capacity(spills.len());
        for (index, path, content) in spills {
            match crate::util::atomic_write(&path, content.as_bytes()) {
                Ok(()) => written.push(index),
                Err(e) => tracing::warn!("Failed to spill tool output to {}: {e}", path.display()),
            }
        }
        written
    })
    .await
    .unwrap_or_else(|e| {
        tracing::warn!("Tool-output spill task failed: {e}");
        Vec::new()
    });

    let mut cleared = Vec::with_capacity(written.len());
    let mut freed = 0u32;
    let mut rewrote = 0usize;
    for (index, marker) in markers {
        if !written.contains(&index) {
            continue;
        }
        let Some(message) = messages.get_mut(index) else {
            continue;
        };
        freed = freed.saturating_add(crate::context::budget_tokens(&message.content));
        rewrote += 1;
        if let Some(id) = message.tool_call_id.clone() {
            cleared.push((id, marker.clone()));
        }
        message.content = marker;
    }

    debug_log::log(
        "context.prune",
        format!(
            "conversation={} cleared={rewrote} spill_failed={} freed_tokens={freed} percent_used={}",
            ctx.conversation,
            victims.len().saturating_sub(rewrote),
            snapshot.percent_used()
        ),
    );

    // Sent after the spill so the marker never points at a file that is not
    // there yet.
    if !cleared.is_empty() {
        let _ = ctx.event_tx.send(AppEvent::Agent {
            conversation: ctx.conversation,
            event: AgentEvent::ToolOutputCleared {
                cleared,
                freed_tokens: freed,
            },
        });
    }
    rewrote > 0
}

/// Rung 2 for providers that keep the history on their side (DeepSeek's web
/// API). Their branch lives on the server, so the only lever is a new session:
/// `reset()` drops the session state, and the next request re-seeds a fresh
/// one with the system prompt plus the local history as `LOCAL MEMORY`
/// (`.docs/context-compaction.md` §2.1).
///
/// Rung 1's clearing is applied here even though it is normally skipped for
/// these providers: it is worthless while nothing is re-sent, and it is the
/// whole point once everything is — so it runs only on the path that actually
/// re-seeds: a refused or failed reset must not cost a single body. The old
/// server-side session is left in place, an ordinary chat in the account.
///
/// Returns whether it rewrote the history, which makes the caller's `used`
/// stale.
async fn reset_server_session(
    ctx: &CompactionCtx<'_>,
    used: u32,
    messages: &mut [ChatMessage],
    state: &mut CompactionState,
) -> bool {
    if !ctx.context.auto_compact || !ctx.provider.keeps_server_side_history() {
        return false;
    }
    let Some(snapshot) = ctx.context.budget().snapshot(used) else {
        return false; // Unknown window: the ladder stays off (invariant 12).
    };
    if snapshot.percent_used() < crate::context::SESSION_RESET_PERCENT {
        return false;
    }
    let conversation = ctx.conversation;
    if state.session_reset_done || state.reset_refused {
        // A second reset in one turn means the re-seed did not help, and a
        // refusal stands: the history only grows from here.
        if !state.reset_skip_logged {
            state.reset_skip_logged = true;
            let reason = if state.session_reset_done {
                "already_reset_this_turn"
            } else {
                "still_over_usable"
            };
            debug_log::log(
                "context.session_reset.skipped",
                format!(
                    "conversation={conversation} reason={reason} percent_used={}",
                    snapshot.percent_used()
                ),
            );
        }
        return false;
    }

    // Prospective, before anything is touched: the local history the re-seed
    // would carry, less what clearing frees, plus the markers it leaves.
    let victims = crate::context::prune::plan_prune(
        messages,
        protect_tokens(ctx, &snapshot),
        &ctx.context.spill_dir,
    );
    let markers: u32 = victims
        .iter()
        .filter_map(|index| messages.get(*index).map(|message| (*index, message)))
        .map(|(index, message)| {
            crate::context::prune::marker_tokens(
                &ctx.context.spill_dir,
                message.tool_call_id.as_deref(),
                index,
            )
        })
        .sum();
    let after = crate::context::conversation_tokens(ctx.system_prompt, messages)
        .saturating_sub(crate::context::prune::freed_tokens(messages, &victims))
        .saturating_add(markers);
    if after > snapshot.usable {
        // The re-seed would be oversized too — rung 3's job. Nothing is
        // cleared: a body that is never re-sent is cleared for nothing.
        state.reset_refused = true;
        state.reset_skip_logged = true;
        debug_log::log(
            "context.session_reset.skipped",
            format!(
                "conversation={conversation} reason=still_over_usable before_tokens={used} after_tokens={after} usable={}",
                snapshot.usable
            ),
        );
        return false;
    }
    if let Err(e) = ctx.provider.reset().await {
        tracing::warn!("Context session reset failed: {e}");
        debug_log::log(
            "context.session_reset.failed",
            format!("conversation={conversation} error={e}"),
        );
        return false;
    }

    state.session_reset_done = true;
    // Only now: the bodies are cleared for the re-seed that is actually going
    // to happen, and the real figure replaces the estimate.
    clear_tool_bodies(ctx, &snapshot, messages).await;
    let after = crate::context::conversation_tokens(ctx.system_prompt, messages);
    debug_log::log(
        "context.session_reset",
        format!(
            "conversation={conversation} before_tokens={used} after_tokens={after} percent_used={}",
            snapshot.percent_used()
        ),
    );
    let _ = ctx.event_tx.send(AppEvent::Agent {
        conversation,
        event: AgentEvent::SessionReset {
            before_tokens: used,
            after_tokens: after,
        },
    });
    true
}

/// Semantic hint: match the newest user message against the skill and
/// MCP-tool corpora and insert an advisory note the model can act on
/// (`skill` tool / listed MCP tools). Mutates only this turn's local message
/// copy — it is never persisted to the conversation. ONNX inference is
/// CPU-bound, so it runs on a blocking thread, not this task; a
/// not-yet-initialized matcher returns nothing instantly.
///
/// The hint is inserted *before* the user message it annotates, never
/// after: providers that send only the newest tail (DeepSeek's flat prompt)
/// must always deliver the user's text as the final USER INPUT — a trailing
/// system note used to displace it entirely.
async fn inject_semantic_hint(
    conversation: ConversationId,
    semantic: &Arc<SemanticService>,
    messages: &mut Vec<ChatMessage>,
) {
    let Some(user_idx) = messages
        .iter()
        .rposition(|m| matches!(m.role, Role::User) && !m.content.trim().is_empty())
    else {
        return;
    };
    let user_text = messages[user_idx].content.clone();
    let service = Arc::clone(semantic);
    // Подсказки не обязательны (инвариант 12), но упавший эмбеддер не должен
    // выключать их молча.
    let matches = match tokio::task::spawn_blocking(move || service.match_prompt(&user_text)).await
    {
        Ok(matches) => matches,
        Err(error) => {
            debug_log::log("agent.semantic_hint.failed", error.to_string());
            tracing::warn!("semantic hint matching failed: {error}");
            Default::default()
        }
    };
    if let Some(hint) = semantic.render_hint(&matches) {
        let described: Vec<String> = matches
            .skills
            .iter()
            .map(|m| format!("skill:{}(d={:.3},s={:.3})", m.slug, m.dense, m.sparse))
            .chain(
                matches
                    .mcp_tools
                    .iter()
                    .map(|m| format!("mcp:{}(d={:.3},s={:.3})", m.full_name, m.dense, m.sparse)),
            )
            .collect();
        debug_log::log(
            "agent.semantic_hint",
            format!(
                "conversation={conversation} matches={}",
                described.join(", ")
            ),
        );
        messages.insert(user_idx, ChatMessage::system(&hint));
    }
}

/// Stream one step's completion, emitting visible-text deltas as they
/// arrive: tool-call syntax is stripped from the accumulated text and only
/// the newly-appended visible suffix is streamed. The tracker is per-step —
/// the accumulated text is append-only within one completion, which is
/// exactly what its incremental freezing relies on.
async fn stream_step(
    conversation: ConversationId,
    provider: &Arc<dyn LLMProvider>,
    request: CompletionRequest,
    event_tx: &mpsc::UnboundedSender<AppEvent>,
) -> StreamOutcome {
    let mut streamed_visible = String::new();
    let mut visible_tracker = StreamTextTracker::default();
    let mut reasoning_tracker = ReasoningTracker::default();
    let progress_tx = event_tx.clone();
    let mut meter = SpeedMeter::default();
    let outcome = collect_stream(provider, request, |full_response| {
        if let Some((tokens, secs)) = meter.sample(full_response) {
            let _ = progress_tx.send(AppEvent::Agent {
                conversation,
                event: AgentEvent::Speed {
                    tokens,
                    secs,
                    finished: false,
                },
            });
        }
        let next_visible = visible_tracker.visible(full_response);
        if next_visible.starts_with(&streamed_visible) {
            let delta = &next_visible[streamed_visible.len()..];
            if !delta.is_empty() {
                let _ = progress_tx.send(AppEvent::Agent {
                    conversation,
                    event: AgentEvent::Chunk(delta.to_string()),
                });
            }
        } else if !next_visible.is_empty() {
            let _ = progress_tx.send(AppEvent::Agent {
                conversation,
                event: AgentEvent::Message(ChatMessage::ui_system(
                    "⚠ Streaming sync issue — agent will continue",
                )),
            });
        }
        streamed_visible = next_visible;
        let thought = reasoning_tracker.delta(full_response);
        if !thought.is_empty() {
            let _ = progress_tx.send(AppEvent::Agent {
                conversation,
                event: AgentEvent::Reasoning(thought),
            });
        }
    })
    .await;
    // Точное число вывода — из расхода сервера, если он его прислал.
    let exact = outcome
        .usage
        .as_ref()
        .map(|usage| usage.completion_tokens)
        .filter(|tokens| *tokens > 0);
    if let Some((tokens, secs)) = meter.finish(&outcome.text, exact) {
        let _ = event_tx.send(AppEvent::Agent {
            conversation,
            event: AgentEvent::Speed {
                tokens,
                secs,
                finished: true,
            },
        });
    }
    outcome
}

/// Скорость потока одного шага: от первого байта до последнего. Ожидание
/// первого токена и работа инструментов в неё не входят.
#[derive(Default)]
struct SpeedMeter {
    first: Option<std::time::Instant>,
    last: Option<std::time::Instant>,
    sent: Option<std::time::Instant>,
}

/// Как часто шлём показание во время потока.
const SPEED_SAMPLE: std::time::Duration = std::time::Duration::from_millis(500);

impl SpeedMeter {
    fn sample(&mut self, text: &str) -> Option<(u32, f64)> {
        let now = std::time::Instant::now();
        let first = *self.first.get_or_insert(now);
        self.last = Some(now);
        if self
            .sent
            .is_some_and(|sent| now.duration_since(sent) < SPEED_SAMPLE)
        {
            return None;
        }
        self.sent = Some(now);
        Some((
            crate::provider::estimate_tokens(text),
            now.duration_since(first).as_secs_f64(),
        ))
    }

    fn finish(&self, text: &str, exact: Option<u32>) -> Option<(u32, f64)> {
        let (first, last) = (self.first?, self.last?);
        let tokens = exact.unwrap_or_else(|| crate::provider::estimate_tokens(text));
        Some((tokens, last.duration_since(first).as_secs_f64()))
    }
}

/// Инструменты хода для провайдера с родным протоколом: встроенные и все MCP.
/// Пусто — инструменты описаны текстом в системном промпте.
async fn native_tool_definitions(
    provider: &Arc<dyn LLMProvider>,
    tools: &ToolRegistry,
    mcp: &tokio::sync::Mutex<MCPManager>,
    gate: &crate::tools::gate::ToolGate,
) -> Vec<ToolDefinition> {
    if !provider.native_tools() {
        return Vec::new();
    }
    // Лок MCP — только на копирование списка, как в `ToolCatalog::snapshot`.
    let mcp_tools = mcp.lock().await.get_all_tools();
    let mut definitions = tools.definitions();
    definitions.extend(mcp_tools.into_iter().map(|full| ToolDefinition {
        name: full.full_name,
        description: full.tool.description,
        parameters: full.tool.input_schema,
    }));
    definitions.retain(|definition| gate.allows(&definition.name));
    definitions
}

/// Запрос шага: системный промпт, затем история.
fn build_step_request(
    system_prompt: &str,
    messages: &[ChatMessage],
    tools: &[ToolDefinition],
    model: &str,
    temperature: f32,
    max_tokens: u32,
) -> CompletionRequest {
    let mut request_messages = Vec::with_capacity(messages.len() + 1);
    request_messages.push(ChatMessage::system(system_prompt));
    request_messages.extend(messages.iter().cloned());
    CompletionRequest {
        messages: request_messages,
        tools: tools.to_vec(),
        model: model.to_string(),
        temperature,
        max_tokens,
        stream: true,
    }
}

/// Nudge sent back after an empty reply. Deliberately concrete about the two
/// acceptable shapes of a turn, since the failure is the model producing
/// neither.
const EMPTY_RESPONSE_FEEDBACK: &str = "Your last reply was completely empty. Answer the request now: either write the text of the answer, or emit a tool call in the documented <tool_use> form. Do not reply with nothing.";

/// Вызов не влез в лимит вывода даже с дозапросами.
const OUTPUT_LIMIT_FEEDBACK: &str = "Your previous reply hit the output length limit in the middle of a tool call, so the call was cut off and NOT executed. Re-send it in smaller pieces: write a large file in several parts (create it with the first part, then add the rest with edits), or split the work into several smaller calls.";

/// Ответ объявил работу и не сделал её. Роль `User`: системный хвост звучит слишком слабо.
fn announced_work_feedback(sentence: &str) -> String {
    format!(
        "[automatic check, not a message from the user] Your reply ended by announcing work (\"{sentence}\") without calling a tool, so nothing was done and the turn would end here. If that work is part of the request, do it now: call the tools in this reply. If you are actually finished, or you need something from the user first, give your final answer again in full."
    )
}

/// Correction message handed back to the model after it emitted a `<tool_use>`
/// block that couldn't be parsed. Names each concrete problem and restates the
/// exact required shape so the model can re-issue the call.
pub(crate) fn malformed_tool_feedback(errors: &[String]) -> String {
    format!(
        "Your previous message contained a tool call that could NOT be parsed, \
         so it was NOT executed:\n- {}\n\nRe-issue it using exactly this shape, \
         and nothing after </tool_use>:\n\
         <tool_use>\n<name>TOOL_NAME</name>\n<arguments>\n{{ \"key\": \"value\" }}\n</arguments>\n</tool_use>\n\n\
         The arguments must be a single valid JSON object. Inside JSON string \
         values, escape every backslash as \\\\ and every double quote as \\\" \
         (e.g. a Windows path: \"C:\\\\Users\\\\Aver\\\\file.png\").",
        errors.join("\n- ")
    )
}

/// Выводы инструментов беседы: чужая разметка, взятая оттуда, не исполняется.
pub(crate) fn tool_outputs(messages: &[ChatMessage]) -> Vec<&str> {
    messages
        .iter()
        .filter(|message| message.role == Role::Tool)
        .map(|message| message.content.as_str())
        .collect()
}

/// Неразобранная разметка одной строкой — для заметки рядом с вызовами.
fn unparsed_markup(snippet: &str) -> String {
    format!(
        "markup that mentions a tool could not be read as a call: «{}»",
        snippet.split_whitespace().collect::<Vec<_>>().join(" ")
    )
}

fn unparsed_markup_feedback(snippet: &str) -> String {
    format!(
        "Your previous reply seems to contain a tool call in a format this agent cannot read, \
         so nothing was run:\n{snippet}\n\nIf you meant to call a tool, re-send the call as \
         <tool_use><name>TOOL</name><arguments>{{ valid JSON }}</arguments></tool_use>. If that \
         text was only an example, repeat your answer unchanged."
    )
}

/// Заметка модели, когда рядом с выполненными вызовами были битые. Системная,
/// а не от пользователя: в хвосте DeepSeek она идёт как `### NOTE`.
fn beside_calls_note(errors: &[String], handled: &[String]) -> String {
    format!(
        "Some tool calls in your previous message could NOT be parsed and were NOT run:\n- {}\n\n\
         The other calls from that message were handled — their results are above, do not \
         repeat them: {}.\nRe-send only the failed calls, as \
         <tool_use><name>TOOL</name><arguments>{{ valid JSON }}</arguments></tool_use>.",
        errors.join("\n- "),
        handled.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::fake::FakeProvider;

    fn steer(text: &str) -> crate::app::runtime::Steer {
        crate::app::runtime::Steer {
            message: ChatMessage::user(text),
            original: crate::app::conversation::QueuedMessage {
                text: text.to_string(),
                chips: Vec::new(),
                named: Vec::new(),
            },
        }
    }

    /// Человек написал, пока модель отвечала: готовый ответ не закрывает ход,
    /// следующий шаг уходит с его сообщением сразу за ответом.
    #[tokio::test]
    async fn a_message_written_during_the_answer_keeps_the_turn_going() {
        let control = Arc::new(crate::app::runtime::TurnControl::default());
        let hook_control = Arc::clone(&control);
        let fake = Arc::new(
            FakeProvider::with_responses(vec!["Done with A.".into(), "Switched to B.".into()])
                .on_request(move |index| {
                    if index == 0 {
                        hook_control.steer(steer("use B instead"));
                    }
                }),
        );
        let provider: Arc<dyn LLMProvider> = fake.clone();
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        // Вызов, ждущий подтверждения, повесил бы тест: срок превращает это в провал.
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            run_agent_loop(
                TurnSpec {
                    control: Some(Arc::clone(&control)),
                    conversation: ConversationId::next(),
                    provider,
                    messages: vec![ChatMessage::user("do A")],
                    system_prompt: "system".to_string(),
                    model: "fake".to_string(),
                    temperature: 0.0,
                    max_tokens: 128,
                    max_steps: 4,
                    max_tools_per_step: 4,
                    unattended: false,
                    gate: crate::tools::gate::ToolGate::default(),
                    tool_output_limit: 0,
                    context: crate::context::ContextSpec::default(),
                },
                Arc::new(ToolRegistry::new()),
                Arc::new(tokio::sync::Mutex::new(MCPManager::new())),
                SemanticService::disabled(),
                event_tx,
            ),
        )
        .await
        .expect("the turn finished");

        let second = fake.request(1).expect("the turn went on to a second step");
        let tail: Vec<&str> = second
            .iter()
            .rev()
            .take(2)
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(tail, ["use B instead", "Done with A."]);
        let mut delivered = false;
        let mut done = None;
        while let Ok(event) = event_rx.try_recv() {
            match event {
                AppEvent::Agent {
                    event: AgentEvent::Message(message),
                    ..
                } if message.content == "use B instead" => delivered = true,
                AppEvent::Agent {
                    event: AgentEvent::Done(result),
                    ..
                } => done = Some(result.text),
                _ => {}
            }
        }
        assert!(delivered, "the app gets the message in its place");
        assert_eq!(done.as_deref(), Some("Switched to B."));
        assert!(!control.has_steer());
    }

    /// `/plan on` посреди хода: шаг, во время которого его включили, доживает как был,
    /// а со следующего промпт несёт режим плана и запись закрыта.
    #[tokio::test]
    async fn plan_mode_switched_during_a_turn_applies_from_the_next_step() {
        let control = Arc::new(crate::app::runtime::TurnControl::default());
        let hook_control = Arc::clone(&control);
        let fake = Arc::new(
            FakeProvider::with_responses(vec![
                "<tool_use><name>todo</name><arguments>{\"todos\":[{\"content\":\"look\",\"status\":\"pending\"}]}</arguments></tool_use>".into(),
                "<tool_use><name>write</name><arguments>{\"path\":\"a.txt\",\"content\":\"x\"}</arguments></tool_use>".into(),
                "Planned.".into(),
            ])
            .on_request(move |index| {
                if index == 0 {
                    hook_control.set_plan(true);
                }
            }),
        );
        let provider: Arc<dyn LLMProvider> = fake.clone();
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        // Вызов, ждущий подтверждения, повесил бы тест: срок превращает это в провал.
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            run_agent_loop(
                TurnSpec {
                    control: Some(Arc::clone(&control)),
                    conversation: ConversationId::next(),
                    provider,
                    messages: vec![ChatMessage::user("write a.txt")],
                    system_prompt: "system".to_string(),
                    model: "fake".to_string(),
                    temperature: 0.0,
                    max_tokens: 128,
                    max_steps: 4,
                    max_tools_per_step: 4,
                    unattended: false,
                    gate: crate::tools::gate::ToolGate::default(),
                    tool_output_limit: 0,
                    context: crate::context::ContextSpec::default(),
                },
                Arc::new(ToolRegistry::new()),
                Arc::new(tokio::sync::Mutex::new(MCPManager::new())),
                SemanticService::disabled(),
                event_tx,
            ),
        )
        .await
        .expect("the turn finished");

        let second = fake.request(1).expect("a second step");
        assert!(
            second
                .iter()
                .any(|m| m.content.contains("switched PLAN MODE on")),
            "the model is told"
        );
        let mut refused = false;
        while let Ok(event) = event_rx.try_recv() {
            if let AppEvent::Agent {
                event: AgentEvent::Message(message),
                ..
            } = event
                && message.role == crate::provider::Role::Tool
            {
                refused |= message.tool_error;
            }
        }
        assert!(
            refused,
            "the write already running into plan mode is refused"
        );
    }

    /// Сто шагов с вызовами без слова: следующий запрос несёт просьбу отчитаться,
    /// а лента — заметку об этом.
    #[tokio::test]
    async fn a_hundred_silent_steps_ask_the_model_for_a_status() {
        let steps = crate::agent::silence::SILENT_STEPS;
        let mut replies: Vec<String> = (0..steps)
            .map(|n| {
                format!(
                    "<tool_use><name>todo</name><arguments>{{\"todos\":[{{\"content\":\"step {n}\",\"status\":\"pending\"}}]}}</arguments></tool_use>"
                )
            })
            .collect();
        replies.push("Status: done.".to_string());
        let fake = Arc::new(FakeProvider::with_responses(replies));
        let provider: Arc<dyn LLMProvider> = fake.clone();
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            run_agent_loop(
                TurnSpec {
                    control: None,
                    conversation: ConversationId::next(),
                    provider,
                    messages: vec![ChatMessage::user("plan it")],
                    system_prompt: "system".to_string(),
                    model: "fake".to_string(),
                    temperature: 0.0,
                    max_tokens: 128,
                    max_steps: steps + 5,
                    max_tools_per_step: 4,
                    unattended: false,
                    gate: crate::tools::gate::ToolGate::default(),
                    tool_output_limit: 0,
                    context: crate::context::ContextSpec::default(),
                },
                Arc::new(ToolRegistry::new()),
                Arc::new(tokio::sync::Mutex::new(MCPManager::new())),
                SemanticService::disabled(),
                event_tx,
            ),
        )
        .await
        .expect("the turn finished");

        let asks = |n: usize| {
            fake.request(n)
                .expect("request")
                .iter()
                .any(|m| m.content.contains("without writing a word"))
        };
        assert!(!asks(steps - 1), "not before the hundredth step");
        assert!(asks(steps), "the request after it carries the ask");
        let mut noted = false;
        while let Ok(event) = event_rx.try_recv() {
            if let AppEvent::Agent {
                event: AgentEvent::Message(message),
                ..
            } = event
            {
                noted |= message.content.contains("without a word from the model");
            }
        }
        assert!(noted);
    }

    /// The provider seam is substitutable: with a `FakeProvider` the agent loop
    /// runs to completion — streaming visible text, then `AgentEvent::Done` — with no
    /// network, no proof-of-work, and no DeepSeek token.
    #[tokio::test]
    async fn agent_loop_streams_plain_response_then_done() {
        let provider: Arc<dyn LLMProvider> =
            Arc::new(FakeProvider::with_response("Hello, world!").chunked(3));
        let tools = Arc::new(ToolRegistry::new());
        let mcp = Arc::new(tokio::sync::Mutex::new(MCPManager::new()));
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let cid = ConversationId::next();

        run_agent_loop(
            TurnSpec {
                control: None,
                conversation: cid,
                provider,
                messages: vec![ChatMessage::user("hi")],
                system_prompt: "system".to_string(),
                model: "fake".to_string(),
                temperature: 0.0,
                max_tokens: 128,
                max_steps: 4,
                max_tools_per_step: 4,
                unattended: false,
                gate: crate::tools::gate::ToolGate::default(),
                tool_output_limit: 0,
                context: crate::context::ContextSpec::default(),
            },
            tools,
            mcp,
            SemanticService::disabled(),
            event_tx,
        )
        .await;

        let mut events = Vec::new();
        while let Ok(ev) = event_rx.try_recv() {
            events.push(ev);
        }

        // First event opens the assistant message, tagged with our conversation.
        assert!(
            matches!(events.first(), Some(AppEvent::Agent { conversation: id, event: AgentEvent::BeginAssistantMessage }) if *id == cid)
        );

        // The streamed deltas reassemble into the full visible response.
        let streamed: String = events
            .iter()
            .filter_map(|e| match e {
                AppEvent::Agent {
                    conversation: _,
                    event: AgentEvent::Chunk(s),
                } => Some(s.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(streamed, "Hello, world!");

        // The turn ends with AgentEvent::Done carrying the final text and no tool calls.
        let done = events
            .iter()
            .find_map(|e| match e {
                AppEvent::Agent {
                    conversation: _,
                    event: AgentEvent::Done(result),
                } => Some(result),
                _ => None,
            })
            .expect("agent loop should finish with AgentEvent::Done");
        assert_eq!(done.text, "Hello, world!");
        assert!(done.tool_calls.is_empty());
    }

    #[tokio::test]
    async fn agent_loop_reports_error_when_stream_ends_without_stop() {
        let provider: Arc<dyn LLMProvider> = Arc::new(
            FakeProvider::with_response("partial")
                .chunked(2)
                .abrupt_eof(),
        );
        let tools = Arc::new(ToolRegistry::new());
        let mcp = Arc::new(tokio::sync::Mutex::new(MCPManager::new()));
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let cid = ConversationId::next();

        run_agent_loop(
            TurnSpec {
                control: None,
                conversation: cid,
                provider,
                messages: vec![ChatMessage::user("hi")],
                system_prompt: "system".to_string(),
                model: "fake".to_string(),
                temperature: 0.0,
                max_tokens: 128,
                max_steps: 4,
                max_tools_per_step: 4,
                unattended: false,
                gate: crate::tools::gate::ToolGate::default(),
                tool_output_limit: 0,
                context: crate::context::ContextSpec::default(),
            },
            tools,
            mcp,
            SemanticService::disabled(),
            event_tx,
        )
        .await;

        let mut saw_done = false;
        let mut saw_error = None;
        while let Ok(ev) = event_rx.try_recv() {
            match ev {
                AppEvent::Agent {
                    conversation: _,
                    event: AgentEvent::Done(_),
                } => saw_done = true,
                AppEvent::Agent {
                    conversation: id,
                    event: AgentEvent::Failed(message),
                } if id == cid => saw_error = Some(message),
                _ => {}
            }
        }

        assert!(!saw_done, "abrupt EOF must not look like a successful turn");
        let error = saw_error.expect("abrupt EOF should surface as AgentEvent::Failed");
        assert!(error.contains("without stop"));
    }

    /// Found by the harness on a real "build me a page" run: DeepSeek closed
    /// the stream with `got_stop=true` and zero bytes, and the loop reported
    /// `turn.done status=success`. The user asked for three files and got an
    /// empty directory, in 1.4 seconds, with no error anywhere.
    #[tokio::test]
    async fn agent_loop_retries_an_empty_reply_then_succeeds() {
        // Empty, empty, then a real answer: within the retry budget.
        let provider: Arc<dyn LLMProvider> = Arc::new(FakeProvider::with_responses(vec![
            String::new(),
            String::new(),
            "Here is the answer.".to_string(),
        ]));
        let (done, error) = drive_turn(provider, 6).await;
        assert!(error.is_none(), "should have recovered: {error:?}");
        assert_eq!(
            done.expect("turn should finish").text,
            "Here is the answer."
        );
    }

    /// BUGS «Announcing work ends the turn»: «Создам три файла.» над пустой папкой.
    #[tokio::test]
    async fn an_announcement_gets_one_reminder_before_the_turn_ends() {
        let fake = Arc::new(FakeProvider::with_responses(vec![
            "Директория пуста. Создам три файла.".to_string(),
            "Готово: файлы созданы.".to_string(),
        ]));
        let provider: Arc<dyn LLMProvider> = fake.clone();
        let (done, error) = drive_turn(provider, 6).await;
        assert!(error.is_none(), "{error:?}");
        assert_eq!(done.expect("turn ends").text, "Готово: файлы созданы.");
        let second = fake.request(1).expect("the reminder is a second request");
        let reminder = &second.last().expect("history").content;
        assert!(reminder.contains("Создам три файла"), "{reminder}");
    }

    #[tokio::test]
    async fn a_second_announcement_in_a_row_is_taken_as_the_answer() {
        let fake = Arc::new(FakeProvider::with_responses(vec![
            "Создам файл.".to_string(),
            "Создам файл.".to_string(),
            "never asked".to_string(),
        ]));
        let provider: Arc<dyn LLMProvider> = fake.clone();
        let (done, _) = drive_turn(provider, 6).await;
        assert_eq!(done.expect("turn ends").text, "Создам файл.");
        assert!(fake.request(2).is_none(), "one reminder, not a loop");
    }

    /// Ход, который уже сделал работу, не имеет права отчитываться «ничего не
    /// изменено»: пользователь на такой отчёт повторяет запрос и накладывает
    /// правку второй раз на уже изменённый файл.
    #[test]
    fn a_turn_that_did_work_is_not_reported_as_having_changed_nothing() {
        let done = [
            tool_call_info("read_file"),
            tool_call_info("edit"),
            tool_call_info("edit"),
        ];
        let message = turn_failure("The model returned only empty replies.", &done);
        assert!(
            !message.contains("nothing was changed"),
            "the turn edited files: {message}"
        );
        assert!(
            message.contains('3'),
            "the count must be visible: {message}"
        );
        // Имена без повторов — чтобы «edit, edit» не выглядело как список.
        assert!(message.contains("read_file, edit"), "{message}");
        assert!(
            message.contains("check it before repeating"),
            "the user must be steered away from blindly repeating: {message}"
        );
    }

    /// Обратная сторона: ход, который правда ничего не сделал, обязан
    /// говорить именно это.
    #[test]
    fn a_turn_that_did_nothing_still_says_so() {
        let message = turn_failure("The model returned only empty replies.", &[]);
        assert!(message.contains("nothing was changed"), "{message}");
    }

    fn tool_call_info(name: &str) -> ToolCallInfo {
        ToolCallInfo {
            name: name.to_string(),
            arguments: serde_json::Value::Null,
            result: None,
        }
    }

    #[tokio::test]
    async fn agent_loop_reports_an_error_when_every_reply_is_empty() {
        // One more empty reply than the budget allows.
        let provider: Arc<dyn LLMProvider> = Arc::new(FakeProvider::with_responses(vec![
            String::new(),
            String::new(),
            String::new(),
            String::new(),
        ]));
        let (done, error) = drive_turn(provider, 6).await;
        assert!(
            done.is_none(),
            "an empty turn must not be reported as a success"
        );
        let message = error.expect("empty turn should surface an error");
        assert!(message.contains("empty"), "{message}");
        // Этот ход и правда ничего не сделал — ни одного вызова. Про ход,
        // который сделал, утверждение обратное: см.
        // `a_turn_that_did_work_is_not_reported_as_having_changed_nothing`.
        assert!(
            message.contains("nothing was changed"),
            "a turn with no tool calls must say no work happened: {message}"
        );
    }

    /// Провести ход, одобряя каждый запрос подтверждения, как человек, и
    /// вернуть все его события. Автоодобрения в самом ходе больше нет.
    async fn run_approving(spec: TurnSpec) -> Vec<AppEvent> {
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let turn = tokio::spawn(run_agent_loop(
            spec,
            Arc::new(ToolRegistry::new()),
            Arc::new(tokio::sync::Mutex::new(MCPManager::new())),
            SemanticService::disabled(),
            event_tx,
        ));
        let mut events = Vec::new();
        while let Some(event) = event_rx.recv().await {
            if let AppEvent::RequestToolApproval(request) = &event {
                request.resolve(true).await;
            }
            events.push(event);
        }
        turn.await.expect("the turn task");
        events
    }

    /// Длинный ход, где тела инструментов малы, а рассуждения велики: чистка тел
    /// не помогает, и старые шаги сворачиваются в сводку прямо посреди хода.
    #[tokio::test]
    async fn a_long_turn_folds_its_old_steps_into_a_summary() {
        const FORM: &str = "## Objective
- read the files
## Important Details
(none)
## Work State
### Completed
- read f0..f4
### Active
(none)
### Blocked
(none)
## Next Move
1. read the rest
## Relevant Files
- f0.txt: read";
        let dir = std::env::temp_dir().join(format!("pooprusteek-fold-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let prose = "thinking ".repeat(330);
        let mut replies: Vec<String> = (0..12)
            .map(|n| {
                let path = dir.join(format!("f{n}.txt"));
                std::fs::write(&path, format!("file number {n}")).unwrap();
                let path = path.to_string_lossy().replace('\\', "/");
                format!(
                    "{prose}
<tool_use><name>read_file</name><arguments>{{\"path\": \"{path}\"}}</arguments></tool_use>"
                )
            })
            .collect();
        replies.push("All files read.".to_string());
        let provider =
            Arc::new(FakeProvider::with_responses(replies).forks_with(vec![FORM.to_string()]));
        let context = crate::context::ContextSpec {
            auto_compact: true,
            context_window: 12_000,
            reserved_tokens: 1_000,
            preserve_recent_tokens: 1_500,
            spill_dir: dir.join("spill"),
            ..Default::default()
        };
        let events = run_approving(TurnSpec {
            control: None,
            conversation: ConversationId::next(),
            provider: Arc::clone(&provider) as Arc<dyn LLMProvider>,
            messages: vec![ChatMessage::user("read every file")],
            system_prompt: "system".to_string(),
            model: "fake".to_string(),
            temperature: 0.0,
            max_tokens: 1_000,
            max_steps: 16,
            max_tools_per_step: 4,
            unattended: false,
            gate: crate::tools::gate::ToolGate::default(),
            tool_output_limit: 0,
            context,
        })
        .await;
        let _ = std::fs::remove_dir_all(&dir);

        let folds: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                AppEvent::Agent {
                    event: AgentEvent::StepsSummarized { span, .. },
                    ..
                } => Some(span.clone()),
                _ => None,
            })
            .collect();
        assert!(!folds.is_empty(), "the old steps were folded");
        assert!(events.iter().any(|event| matches!(
            event,
            AppEvent::Agent { event: AgentEvent::Done(result), .. } if result.text == "All files read."
        )));
        // Последний запрос: задача на месте, сводка вместо первых шагов.
        let last = (0..)
            .map_while(|n| provider.request(n))
            .last()
            .expect("requests were made");
        assert!(last.iter().any(|m| m.content == "read every file"));
        assert!(last.iter().any(|m| {
            m.content
                .starts_with(crate::context::compact::SUMMARY_PREFIX)
        }));
        assert!(!last.iter().any(|m| m.content.contains("file number 0")));
    }

    /// Run one turn and collect its terminal events.
    async fn drive_turn(
        provider: Arc<dyn LLMProvider>,
        max_steps: usize,
    ) -> (Option<AgentResult>, Option<String>) {
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let cid = ConversationId::next();
        run_agent_loop(
            TurnSpec {
                control: None,
                conversation: cid,
                provider,
                messages: vec![ChatMessage::user("hi")],
                system_prompt: "system".to_string(),
                model: "fake".to_string(),
                temperature: 0.0,
                max_tokens: 128,
                max_steps,
                max_tools_per_step: 4,
                unattended: true,
                gate: crate::tools::gate::ToolGate::default(),
                tool_output_limit: 0,
                context: crate::context::ContextSpec::default(),
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(tokio::sync::Mutex::new(MCPManager::new())),
            SemanticService::disabled(),
            event_tx,
        )
        .await;

        let (mut done, mut error) = (None, None);
        while let Ok(event) = event_rx.try_recv() {
            match event {
                AppEvent::Agent {
                    conversation: id,
                    event: AgentEvent::Done(result),
                } if id == cid => done = Some(result),
                AppEvent::Agent {
                    conversation: id,
                    event: AgentEvent::Failed(message),
                } if id == cid => error = Some(message),
                _ => {}
            }
        }
        (done, error)
    }

    /// Модель так и не смогла записать вызов — ход провален, а не «отвечен»
    /// прозой, стоявшей перед битым вызовом.
    #[tokio::test]
    async fn malformed_calls_to_the_end_fail_the_turn() {
        let broken = "I'll write it now:\n<tool_use>\n<name>write</name>\n<arguments>\n{ not json }\n</arguments>\n</tool_use>";
        let provider: Arc<dyn LLMProvider> =
            Arc::new(FakeProvider::with_responses(vec![broken.to_string(); 3]));
        let (done, error) = drive_turn(provider, 8).await;
        assert!(done.is_none(), "a broken call is not an answer: {done:?}");
        let error = error.expect("the turn must fail");
        assert!(error.contains("could not be parsed"), "{error}");
    }

    /// Любой провал хода называет уже сделанное, а не только пустой ответ.
    #[test]
    fn a_turn_failure_names_the_work_already_done() {
        let message = turn_failure("Stream timed out.", &[tool_call_info("write")]);
        assert!(message.starts_with("Stream timed out."), "{message}");
        assert!(message.contains("1 tool call(s) (write)"), "{message}");
        let idle = turn_failure("Stream timed out.", &[]);
        assert!(idle.contains("Nothing was run"), "{idle}");
    }

    /// Окно — расход, сообщённый сервером, плюс оценка того, что дописано после
    /// ответа; без расхода — оценка всей истории.
    #[test]
    fn the_window_counts_from_the_reported_usage_plus_what_came_after() {
        let provider: Arc<dyn LLMProvider> =
            Arc::new(crate::provider::fake::FakeProvider::with_response("x"));
        let mut messages = vec![ChatMessage::user(&"q".repeat(4000))];
        let measured = Some(Measured {
            tokens: 50_000,
            sent: messages.len(),
        });
        messages.push(ChatMessage::assistant("call"));
        assert_eq!(context_used(&provider, "", &messages, measured), 50_000);
        messages.push(ChatMessage::user(&"r".repeat(400)));
        let grown = context_used(&provider, "", &messages, measured);
        assert!(grown > 50_000 && grown < 50_400, "{grown}");
        let estimated = context_used(&provider, "", &messages, None);
        assert!(estimated < 5_000, "{estimated}");
    }

    /// Тайм-аут простоя — жалоба, которую ещё можно пережить, а не мгновенный
    /// конец хода: целый вызов, пришедший до тишины, исполняется.
    #[test]
    fn an_idle_timeout_is_a_survivable_provider_error() {
        let outcome = StreamOutcome {
            text: "<tool_use><name>loud</name><arguments>{}</arguments></tool_use>".to_string(),
            got_stop: false,
            tool_calls: Vec::new(),
            stop_reason: None,
            end: crate::agent::stream::StreamEnd::IdleTimeout(std::time::Duration::from_secs(420)),
            failure: None,
            usage: None,
        };
        let trace = StepTrace::new(ConversationId::next(), 1, 1);
        let notes = classify_stream(&outcome, &trace);
        let error = notes.provider_error.expect("the timeout is reported");
        assert!(error.contains("timed out"), "{error}");
        assert!(error.contains("420s"), "the real wait is named: {error}");
    }

    /// Ответ, обрезанный по лимиту токенов, — это ответ. Провайдер сказал
    /// `length`, а цикл считал stop-сигналом только `stop`, поэтому целый
    /// (пусть неполный) текст уходил в ошибку «stream ended without stop»
    /// и до человека не доходил вовсе.
    #[tokio::test]
    async fn a_reply_cut_off_by_the_token_limit_is_delivered_not_failed() {
        let provider: Arc<dyn LLMProvider> =
            Arc::new(FakeProvider::with_response("Half an ans").finish_reason("length"));
        let (done, error) = drive_turn(provider, 4).await;

        assert!(error.is_none(), "a truncated reply must not fail the turn");
        assert_eq!(done.expect("turn must finish").text, "Half an ans");
    }

    /// …и человеку говорят, что ответ обрезан, иначе «Half an ans» выглядит
    /// как всё, что модель хотела сказать.
    #[tokio::test]
    async fn a_truncated_reply_is_announced() {
        let provider: Arc<dyn LLMProvider> =
            Arc::new(FakeProvider::with_response("Half an ans").finish_reason("length"));
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let cid = ConversationId::next();
        run_agent_loop(
            TurnSpec {
                control: None,
                conversation: cid,
                provider,
                messages: vec![ChatMessage::user("hi")],
                system_prompt: "system".to_string(),
                model: "fake".to_string(),
                temperature: 0.0,
                max_tokens: 128,
                max_steps: 4,
                max_tools_per_step: 4,
                unattended: true,
                gate: crate::tools::gate::ToolGate::default(),
                tool_output_limit: 0,
                context: crate::context::ContextSpec::default(),
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(tokio::sync::Mutex::new(MCPManager::new())),
            SemanticService::disabled(),
            event_tx,
        )
        .await;

        let mut notices = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            if let AppEvent::Agent {
                event: AgentEvent::Message(message),
                ..
            } = event
            {
                notices.push(message.content);
            }
        }
        assert!(
            notices.iter().any(|n| n.contains("reason=length")
                || (n.contains("length") && n.contains("incomplete"))),
            "the truncation must be surfaced, got: {notices:?}"
        );
    }

    /// Вызов, оборванный лимитом, дописывается и выполняется; пометки об
    /// обрезке нет — ответ в итоге цел.
    #[tokio::test]
    async fn a_call_cut_by_the_output_limit_is_continued_and_run() {
        let fake = Arc::new(
            FakeProvider::with_responses(vec![
                r#"<tool_use><name>loud</name><arguments>{"a": "x"#.to_string(),
                r#"y"}</arguments></tool_use>"#.to_string(),
                "Done.".to_string(),
            ])
            .finish_reason("length"),
        );
        let provider: Arc<dyn LLMProvider> = Arc::clone(&fake) as Arc<dyn LLMProvider>;
        let tools = Arc::new(ToolRegistry::new());
        tools.register(Arc::new(LoudTool));
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        run_agent_loop(
            TurnSpec {
                control: None,
                conversation: ConversationId::next(),
                provider,
                messages: vec![ChatMessage::user("go")],
                system_prompt: "system".to_string(),
                model: "fake".to_string(),
                temperature: 0.0,
                max_tokens: 128,
                max_steps: 4,
                max_tools_per_step: 4,
                unattended: true,
                gate: crate::tools::gate::ToolGate::default(),
                tool_output_limit: 0,
                context: crate::context::ContextSpec::default(),
            },
            tools,
            Arc::new(tokio::sync::Mutex::new(MCPManager::new())),
            SemanticService::disabled(),
            event_tx,
        )
        .await;

        let continuation = fake.request(1).expect("a continuation request");
        assert!(
            continuation
                .last()
                .is_some_and(|m| m.role == Role::User && m.content.contains("cut off"))
        );
        let after_tool = fake.request(2).expect("a request after the tool ran");
        assert_eq!(
            after_tool.iter().filter(|m| m.role == Role::Tool).count(),
            1
        );
        let mut notices = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            if let AppEvent::Agent {
                event: AgentEvent::Message(message),
                ..
            } = event
            {
                notices.push(message.content);
            }
        }
        assert!(
            notices.iter().any(|n| n.contains("continue (1/")),
            "{notices:?}"
        );
        // Фейк ставит `length` каждому ответу: пометку получает только
        // последний шаг («Done.»), дописанный вызов — нет.
        let truncated = notices
            .iter()
            .filter(|n| n.contains("may be incomplete"))
            .count();
        assert_eq!(
            truncated, 1,
            "a continued call must not be reported as truncated"
        );
    }

    /// Обычный `stop` ничего лишнего не печатает — иначе пометка об обрезке
    /// висела бы на каждом ходу.
    #[tokio::test]
    async fn a_normal_reply_carries_no_truncation_notice() {
        let provider: Arc<dyn LLMProvider> = Arc::new(FakeProvider::with_response("All done."));
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let cid = ConversationId::next();
        run_agent_loop(
            TurnSpec {
                control: None,
                conversation: cid,
                provider,
                messages: vec![ChatMessage::user("hi")],
                system_prompt: "system".to_string(),
                model: "fake".to_string(),
                temperature: 0.0,
                max_tokens: 128,
                max_steps: 4,
                max_tools_per_step: 4,
                unattended: true,
                gate: crate::tools::gate::ToolGate::default(),
                tool_output_limit: 0,
                context: crate::context::ContextSpec::default(),
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(tokio::sync::Mutex::new(MCPManager::new())),
            SemanticService::disabled(),
            event_tx,
        )
        .await;

        while let Ok(event) = event_rx.try_recv() {
            if let AppEvent::Agent {
                event: AgentEvent::Message(message),
                ..
            } = event
            {
                assert!(
                    !message.content.contains("incomplete"),
                    "unexpected truncation notice: {}",
                    message.content
                );
            }
        }
    }

    /// Ход с родным вызовом инструмента. Провайдер заканчивает его причиной
    /// `tool_calls` — это штатный конец, а не обрыв: пометки «ответ неполный»
    /// быть не должно. Пока `tool_calls` считался обрезкой, такая заметка
    /// вставлялась в историю **на каждом** родном шаге и уезжала обратно
    /// модели, сообщая ей, что её же вызов оборвался.
    #[tokio::test]
    async fn tools_are_declared_only_to_a_native_provider() {
        for native in [true, false] {
            let fake = FakeProvider::with_response("Done.");
            let fake = Arc::new(if native { fake.native_tools() } else { fake });
            let provider: Arc<dyn LLMProvider> = Arc::clone(&fake) as Arc<dyn LLMProvider>;
            let tools = Arc::new(ToolRegistry::new());
            tools.register(Arc::new(LoudTool));
            let (event_tx, _event_rx) = mpsc::unbounded_channel();
            run_agent_loop(
                TurnSpec {
                    control: None,
                    conversation: ConversationId::next(),
                    provider,
                    messages: vec![ChatMessage::user("go")],
                    system_prompt: "system".to_string(),
                    model: "fake".to_string(),
                    temperature: 0.0,
                    max_tokens: 128,
                    max_steps: 2,
                    max_tools_per_step: 4,
                    unattended: true,
                    gate: crate::tools::gate::ToolGate::default(),
                    tool_output_limit: 0,
                    context: crate::context::ContextSpec::default(),
                },
                tools,
                Arc::new(tokio::sync::Mutex::new(MCPManager::new())),
                SemanticService::disabled(),
                event_tx,
            )
            .await;
            let declared = fake.declared_tools(0).expect("one request");
            if native {
                assert!(declared.contains(&"loud".to_string()), "{declared:?}");
            } else {
                assert!(
                    declared.is_empty(),
                    "prompt path declares nothing: {declared:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_native_tool_call_is_a_normal_end_of_step_not_a_truncation() {
        let provider: Arc<dyn LLMProvider> = Arc::new(
            FakeProvider::with_responses(vec![String::new(), "All done.".to_string()])
                .with_tool_calls(vec![crate::provider::ToolCall {
                    id: "call_1".to_string(),
                    name: "read_file".to_string(),
                    arguments: serde_json::json!({"path": "Cargo.toml"}),
                    provider_state: None,
                }]),
        );
        let events = run_approving(TurnSpec {
            control: None,
            conversation: ConversationId::next(),
            provider,
            messages: vec![ChatMessage::user("read the manifest")],
            system_prompt: "system".to_string(),
            model: "fake".to_string(),
            temperature: 0.0,
            max_tokens: 128,
            max_steps: 4,
            max_tools_per_step: 4,
            unattended: true,
            gate: crate::tools::gate::ToolGate::default(),
            tool_output_limit: 0,
            context: crate::context::ContextSpec::default(),
        })
        .await;

        let mut notices = Vec::new();
        let mut ended_with = Vec::new();
        let mut ran_tools = Vec::new();
        for event in events {
            match event {
                AppEvent::Agent {
                    event: AgentEvent::Message(message),
                    ..
                } => notices.push(message.content),
                AppEvent::Agent {
                    event: AgentEvent::EndAssistantMessage { tool_calls, .. },
                    ..
                } => ended_with.push(tool_calls),
                AppEvent::Agent {
                    event: AgentEvent::ToolStarted { name, .. },
                    ..
                } => ran_tools.push(name),
                _ => {}
            }
        }

        assert!(
            !notices.iter().any(|n| n.contains("incomplete")),
            "a native tool call must not be reported as a truncated reply: {notices:?}"
        );
        assert!(
            ran_tools.contains(&"read_file".to_string()),
            "the declared tool must actually run, got {ran_tools:?}"
        );
        assert!(
            ended_with.iter().any(|calls| calls
                .iter()
                .any(|call| call.id == "call_1" && call.name == "read_file")),
            "the assistant message must carry its calls, got {ended_with:?}"
        );
    }

    #[tokio::test]
    async fn agent_loop_salvages_complete_tool_call_when_stream_ends_early() {
        let response = r#"<tool_use><name>question</name><arguments>{"question":"q","options":[],"allow_custom":false}</arguments></tool_use>"#;
        // Two scripted replies: the salvaged tool call, then a normal answer.
        // A single reply used to be enough because the drained queue returned
        // an empty string and the loop ended the turn on it — that silent
        // "success on nothing" is now an error, so the fake has to behave like
        // a real provider and actually answer.
        let provider: Arc<dyn LLMProvider> = Arc::new(
            FakeProvider::with_responses(vec![response.to_string(), "All done.".to_string()])
                .abrupt_eof(),
        );
        let tools = Arc::new(ToolRegistry::new());
        let mcp = Arc::new(tokio::sync::Mutex::new(MCPManager::new()));
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let cid = ConversationId::next();

        run_agent_loop(
            TurnSpec {
                control: None,
                conversation: cid,
                provider,
                messages: vec![ChatMessage::user("hi")],
                system_prompt: "system".to_string(),
                model: "fake".to_string(),
                temperature: 0.0,
                max_tokens: 128,
                max_steps: 4,
                max_tools_per_step: 4,
                unattended: true,
                gate: crate::tools::gate::ToolGate::default(),
                tool_output_limit: 0,
                context: crate::context::ContextSpec::default(),
            },
            tools,
            mcp,
            SemanticService::disabled(),
            event_tx,
        )
        .await;

        let mut saw_done = None;
        let mut saw_error = None;
        while let Ok(ev) = event_rx.try_recv() {
            match ev {
                AppEvent::Agent {
                    conversation: id,
                    event: AgentEvent::Done(result),
                } if id == cid => saw_done = Some(result),
                AppEvent::Agent {
                    conversation: id,
                    event: AgentEvent::Failed(message),
                } if id == cid => saw_error = Some(message),
                _ => {}
            }
        }

        assert!(saw_error.is_none(), "complete tool call should be salvaged");
        let done = saw_done.expect("salvaged tool call should still finish the turn");
        assert_eq!(done.tool_calls.len(), 1);
        assert_eq!(done.tool_calls[0].name, "question");
    }

    /// A tool whose output is deliberately larger than any sane cap.
    struct LoudTool;

    #[async_trait::async_trait]
    impl crate::tools::Tool for LoudTool {
        // Тестам важно другое; подтверждение проверяют тесты суб-агента.
        fn requires_approval(&self) -> bool {
            false
        }
        fn definition(&self) -> crate::tools::ToolDefinition {
            crate::tools::ToolDefinition {
                name: "loud".to_string(),
                description: "emits a lot".to_string(),
                parameters: serde_json::json!({"type": "object", "properties": {}}),
            }
        }
        async fn execute(&self, _args: serde_json::Value) -> crate::tools::ToolResult {
            crate::tools::ToolResult {
                content: format!("START{}END", "x".repeat(5_000)),
                is_error: false,
            }
        }
    }

    /// Rung 0 end to end: the model's next request must carry the capped tool
    /// result, while the event stream still reports what the tool really said.
    #[tokio::test]
    async fn tool_output_is_capped_before_it_reaches_the_model() {
        let call = r#"<tool_use><name>loud</name><arguments>{}</arguments></tool_use>"#;
        let fake = Arc::new(FakeProvider::with_responses(vec![
            call.to_string(),
            "Done.".to_string(),
        ]));
        let provider: Arc<dyn LLMProvider> = Arc::clone(&fake) as Arc<dyn LLMProvider>;
        let tools = Arc::new(ToolRegistry::new());
        tools.register(Arc::new(LoudTool));
        let mcp = Arc::new(tokio::sync::Mutex::new(MCPManager::new()));
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let cid = ConversationId::next();

        run_agent_loop(
            TurnSpec {
                control: None,
                conversation: cid,
                provider,
                messages: vec![ChatMessage::user("go")],
                system_prompt: "system".to_string(),
                model: "fake".to_string(),
                temperature: 0.0,
                max_tokens: 128,
                max_steps: 4,
                max_tools_per_step: 4,
                unattended: true,
                gate: crate::tools::gate::ToolGate::default(),
                tool_output_limit: 500,
                context: crate::context::ContextSpec::default(),
            },
            tools,
            mcp,
            SemanticService::disabled(),
            event_tx,
        )
        .await;

        let second = fake
            .request(1)
            .expect("a second request after the tool ran");
        let tool_message = second
            .iter()
            .find(|m| m.role == Role::Tool)
            .expect("tool result in the follow-up request");
        assert!(
            tool_message.content.chars().count() < 1_000,
            "capped, got {} chars",
            tool_message.content.chars().count()
        );
        assert!(
            tool_message
                .content
                .starts_with("[WARNING: this output was too long"),
            "the model is warned first"
        );
        assert!(tool_message.content.contains("]\nSTART"), "head kept");
        assert!(tool_message.content.ends_with("END"), "tail kept");

        // The event stream is the user's and the harness's view: uncapped.
        let mut reported = None;
        while let Ok(ev) = event_rx.try_recv() {
            if let AppEvent::Agent {
                conversation: id,
                event: AgentEvent::Done(result),
            } = ev
                && id == cid
            {
                reported = result.tool_calls.first().and_then(|c| c.result.clone());
            }
        }
        let reported = reported.expect("tool call reported on the event stream");
        assert!(
            reported.chars().count() > 5_000,
            "event stream keeps the full output, got {}",
            reported.chars().count()
        );
    }

    /// Целый вызов выполняется, а про битый рядом модель узнаёт заметкой —
    /// раньше он терялся молча, если рядом был целый.
    #[tokio::test]
    async fn a_broken_call_beside_a_good_one_is_reported_to_the_model() {
        let reply = concat!(
            "<tool_use><name>loud</name><arguments>{}</arguments></tool_use>",
            "<tool_use><name>loud</name><arguments>{\"a\": \"C:\\x\"}</arguments></tool_use>",
        );
        let fake = Arc::new(FakeProvider::with_responses(vec![
            reply.to_string(),
            "Done.".to_string(),
        ]));
        let provider: Arc<dyn LLMProvider> = Arc::clone(&fake) as Arc<dyn LLMProvider>;
        let tools = Arc::new(ToolRegistry::new());
        tools.register(Arc::new(LoudTool));
        let mcp = Arc::new(tokio::sync::Mutex::new(MCPManager::new()));
        let (event_tx, _event_rx) = mpsc::unbounded_channel();

        run_agent_loop(
            TurnSpec {
                control: None,
                conversation: ConversationId::next(),
                provider,
                messages: vec![ChatMessage::user("go")],
                system_prompt: "system".to_string(),
                model: "fake".to_string(),
                temperature: 0.0,
                max_tokens: 128,
                max_steps: 4,
                max_tools_per_step: 4,
                unattended: true,
                gate: crate::tools::gate::ToolGate::default(),
                tool_output_limit: 500,
                context: crate::context::ContextSpec::default(),
            },
            tools,
            mcp,
            SemanticService::disabled(),
            event_tx,
        )
        .await;

        let second = fake
            .request(1)
            .expect("a second request after the tool ran");
        assert_eq!(second.iter().filter(|m| m.role == Role::Tool).count(), 1);
        let note = second
            .iter()
            .find(|m| m.role == Role::System && m.content.contains("could NOT be parsed"))
            .expect("the broken call is reported beside the good one");
        assert!(
            note.content.contains("do not repeat them: loud"),
            "{}",
            note.content
        );
    }

    /// Разметка с именем инструмента, которую не взял ни один формат, не
    /// становится молча ответом: модель переспрашивают один раз.
    #[tokio::test]
    async fn unreadable_call_markup_is_questioned_once() {
        let fake = Arc::new(FakeProvider::with_responses(vec![
            "Running <run_tool:loud/>".to_string(),
            "Done.".to_string(),
        ]));
        let provider: Arc<dyn LLMProvider> = Arc::clone(&fake) as Arc<dyn LLMProvider>;
        let tools = Arc::new(ToolRegistry::new());
        tools.register(Arc::new(LoudTool));
        let mcp = Arc::new(tokio::sync::Mutex::new(MCPManager::new()));
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();

        run_agent_loop(
            TurnSpec {
                control: None,
                conversation: ConversationId::next(),
                provider,
                messages: vec![ChatMessage::user("go")],
                system_prompt: "system".to_string(),
                model: "fake".to_string(),
                temperature: 0.0,
                max_tokens: 128,
                max_steps: 4,
                max_tools_per_step: 4,
                unattended: true,
                gate: crate::tools::gate::ToolGate::default(),
                tool_output_limit: 500,
                context: crate::context::ContextSpec::default(),
            },
            tools,
            mcp,
            SemanticService::disabled(),
            event_tx,
        )
        .await;

        let second = fake.request(1).expect("the model is asked again");
        assert!(
            second
                .iter()
                .any(|m| m.role == Role::System && m.content.contains("cannot read")),
            "{second:?}"
        );
        let mut answer = None;
        while let Ok(event) = event_rx.try_recv() {
            if let AppEvent::Agent {
                event: AgentEvent::Done(result),
                ..
            } = event
            {
                answer = Some(result.text);
            }
        }
        assert_eq!(answer.as_deref(), Some("Done."));
    }

    /// A tool whose single result on its own crosses the prune trigger.
    struct HugeTool;

    #[async_trait::async_trait]
    impl crate::tools::Tool for HugeTool {
        // Тестам важно другое; подтверждение проверяют тесты суб-агента.
        fn requires_approval(&self) -> bool {
            false
        }
        fn definition(&self) -> crate::tools::ToolDefinition {
            crate::tools::ToolDefinition {
                name: "huge".to_string(),
                description: "emits a whole context window".to_string(),
                parameters: serde_json::json!({"type": "object", "properties": {}}),
            }
        }
        async fn execute(&self, _args: serde_json::Value) -> crate::tools::ToolResult {
            crate::tools::ToolResult {
                content: "h".repeat(30_000),
                is_error: false,
            }
        }
    }

    /// A turn that fills the window with its own tool calls. Rung 1 has to run
    /// per step: checked once at the turn boundary it would never fire again.
    #[tokio::test]
    async fn an_old_tool_result_is_cleared_mid_turn() {
        let call = r#"<tool_use><name>huge</name><arguments>{}</arguments></tool_use>"#;
        let dir = std::env::temp_dir().join(format!("pooprusteek-prune-{}", uuid::Uuid::new_v4()));
        let fake = Arc::new(FakeProvider::with_responses(vec![
            call.to_string(),
            call.to_string(),
            "Done.".to_string(),
        ]));
        let provider: Arc<dyn LLMProvider> = Arc::clone(&fake) as Arc<dyn LLMProvider>;
        let tools = Arc::new(ToolRegistry::new());
        tools.register(Arc::new(HugeTool));
        let (event_tx, _event_rx) = mpsc::unbounded_channel();

        run_agent_loop(
            TurnSpec {
                control: None,
                conversation: ConversationId::next(),
                provider,
                messages: vec![ChatMessage::user("go")],
                system_prompt: "system".to_string(),
                model: "fake".to_string(),
                temperature: 0.0,
                max_tokens: 128,
                max_steps: 5,
                max_tools_per_step: 4,
                unattended: true,
                gate: crate::tools::gate::ToolGate::default(),
                tool_output_limit: 0,
                context: crate::context::ContextSpec {
                    auto_compact: true,
                    context_window: 15_000,
                    provider_window: Default::default(),
                    reserved_tokens: 3_000,
                    preserve_recent_tokens: 500,
                    spill_dir: dir.clone(),
                },
            },
            tools,
            Arc::new(tokio::sync::Mutex::new(MCPManager::new())),
            SemanticService::disabled(),
            event_tx,
        )
        .await;

        let tool_bodies = |n: usize| -> Vec<String> {
            fake.request(n)
                .unwrap_or_else(|| panic!("request {n} went to the provider"))
                .iter()
                .filter(|m| m.role == Role::Tool)
                .map(|m| m.content.clone())
                .collect()
        };

        // Second step: the only result so far is the one just handed back, so
        // it is still whole even though the window is already over the trigger.
        let second = tool_bodies(1);
        assert_eq!(second.len(), 1);
        assert!(
            !crate::context::prune::is_cleared(&second[0]),
            "the in-flight result must survive"
        );

        // Third step: the first result is settled now, and goes.
        let third = tool_bodies(2);
        assert_eq!(third.len(), 2);
        assert!(
            crate::context::prune::is_cleared(&third[0]),
            "the older result should be a marker by now, got {} chars",
            third[0].chars().count()
        );
        assert_eq!(third[1], "h".repeat(30_000), "the newest one is untouched");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Same turn, but the provider keeps the history on its side: clearing a
    /// local message would change nothing that is ever sent again, so rung 1
    /// must not run at all (`.docs/context-compaction.md` §2.1). The window is
    /// sized to land between the two triggers — over rung 1's, under rung 2's,
    /// which does clear for these providers before resetting the session.
    #[tokio::test]
    async fn rung_one_does_nothing_when_the_provider_keeps_the_history() {
        let call = r#"<tool_use><name>huge</name><arguments>{}</arguments></tool_use>"#;
        let dir = std::env::temp_dir().join(format!("pooprusteek-prune-{}", uuid::Uuid::new_v4()));
        let fake = Arc::new(
            FakeProvider::with_responses(vec![
                call.to_string(),
                call.to_string(),
                "Done.".to_string(),
            ])
            .server_side_history(),
        );
        let provider: Arc<dyn LLMProvider> = Arc::clone(&fake) as Arc<dyn LLMProvider>;
        let tools = Arc::new(ToolRegistry::new());
        tools.register(Arc::new(HugeTool));
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();

        run_agent_loop(
            TurnSpec {
                control: None,
                conversation: ConversationId::next(),
                provider,
                messages: vec![ChatMessage::user("go")],
                system_prompt: "system".to_string(),
                model: "fake".to_string(),
                temperature: 0.0,
                max_tokens: 128,
                max_steps: 5,
                max_tools_per_step: 4,
                unattended: true,
                gate: crate::tools::gate::ToolGate::default(),
                tool_output_limit: 0,
                context: crate::context::ContextSpec {
                    auto_compact: true,
                    // usable = 25k against ~20k on the third step: 80%.
                    context_window: 28_000,
                    provider_window: Default::default(),
                    reserved_tokens: 3_000,
                    preserve_recent_tokens: 500,
                    spill_dir: dir.clone(),
                },
            },
            tools,
            Arc::new(tokio::sync::Mutex::new(MCPManager::new())),
            SemanticService::disabled(),
            event_tx,
        )
        .await;

        // The same third step that clears the older result for a local-history
        // provider: here both bodies reach the model whole.
        let third: Vec<String> = fake
            .request(2)
            .expect("request 2 went to the provider")
            .iter()
            .filter(|m| m.role == Role::Tool)
            .map(|m| m.content.clone())
            .collect();
        assert_eq!(third.len(), 2);
        assert_eq!(third[0], "h".repeat(30_000), "nothing may be cleared");
        assert_eq!(third[1], "h".repeat(30_000), "nothing may be cleared");

        let mut cleared_events = 0;
        while let Ok(ev) = event_rx.try_recv() {
            if matches!(
                ev,
                AppEvent::Agent {
                    event: AgentEvent::ToolOutputCleared { .. },
                    ..
                }
            ) {
                cleared_events += 1;
            }
        }
        assert_eq!(cleared_events, 0, "no ToolOutputCleared may be emitted");
        assert_eq!(fake.resets(), 0, "80% is below rung 2's trigger");
        assert!(!dir.exists(), "no spill file may be written");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Property: a result the model has not reacted to yet is never cleared,
    /// whatever the budget says — otherwise it gets a marker for what it just
    /// asked for (`.docs/context-compaction.md` §5.3).
    #[tokio::test]
    async fn a_tool_result_the_model_has_not_answered_yet_is_never_cleared() {
        let call = r#"<tool_use><name>huge</name><arguments>{}</arguments></tool_use>"#;
        let dir = std::env::temp_dir().join(format!("pooprusteek-prune-{}", uuid::Uuid::new_v4()));
        let fake = Arc::new(FakeProvider::with_responses(vec![
            call.to_string(),
            "Done.".to_string(),
        ]));
        let provider: Arc<dyn LLMProvider> = Arc::clone(&fake) as Arc<dyn LLMProvider>;
        let tools = Arc::new(ToolRegistry::new());
        tools.register(Arc::new(HugeTool));
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();

        run_agent_loop(
            TurnSpec {
                control: None,
                conversation: ConversationId::next(),
                provider,
                messages: vec![ChatMessage::user("go")],
                system_prompt: "system".to_string(),
                model: "fake".to_string(),
                temperature: 0.0,
                max_tokens: 128,
                max_steps: 5,
                max_tools_per_step: 4,
                unattended: true,
                gate: crate::tools::gate::ToolGate::default(),
                tool_output_limit: 0,
                context: crate::context::ContextSpec {
                    auto_compact: true,
                    context_window: 15_000,
                    provider_window: Default::default(),
                    reserved_tokens: 3_000,
                    // Absurdly low on purpose: only the tail guard can save it.
                    preserve_recent_tokens: 1,
                    spill_dir: dir.clone(),
                },
            },
            tools,
            Arc::new(tokio::sync::Mutex::new(MCPManager::new())),
            SemanticService::disabled(),
            event_tx,
        )
        .await;

        let request = fake
            .request(1)
            .expect("a second request after the tool ran");
        let tool_message = request
            .iter()
            .find(|m| m.role == Role::Tool)
            .expect("the tool result reaches the model");
        assert_eq!(
            tool_message.content,
            "h".repeat(30_000),
            "the model must see the result it just asked for, not a marker"
        );

        while let Ok(ev) = event_rx.try_recv() {
            assert!(
                !matches!(
                    ev,
                    AppEvent::Agent {
                        event: AgentEvent::ToolOutputCleared { .. },
                        ..
                    }
                ),
                "nothing was settled enough to clear"
            );
        }
        assert!(!dir.exists(), "nothing should have been spilled");
    }

    /// Rung 1 end to end: an old tool body reaches the provider as a marker,
    /// the recent one is untouched, the original text is on disk under the
    /// tool-call id, and the app is told so it can clear its own history.
    #[tokio::test]
    async fn old_tool_output_is_cleared_and_spilled_before_the_first_step() {
        let old_body = "o".repeat(30_000);
        let recent_body = "r".repeat(300);
        let dir = std::env::temp_dir().join(format!("pooprusteek-prune-{}", uuid::Uuid::new_v4()));

        let fake = Arc::new(FakeProvider::with_response("Done."));
        let provider: Arc<dyn LLMProvider> = Arc::clone(&fake) as Arc<dyn LLMProvider>;
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let cid = ConversationId::next();

        run_agent_loop(
            TurnSpec {
                control: None,
                conversation: cid,
                provider,
                // Ids deliberately unlike the message indices, so a spill named
                // after the index would not pass.
                messages: vec![
                    ChatMessage::user("go"),
                    ChatMessage::assistant("<tool_use>…</tool_use>"),
                    ChatMessage::tool("call/old..9", &old_body),
                    ChatMessage::assistant("<tool_use>…</tool_use>"),
                    ChatMessage::tool("call-new-8", &recent_body),
                ],
                system_prompt: "system".to_string(),
                model: "fake".to_string(),
                temperature: 0.0,
                max_tokens: 128,
                max_steps: 1,
                max_tools_per_step: 4,
                unattended: true,
                gate: crate::tools::gate::ToolGate::default(),
                tool_output_limit: 0,
                context: crate::context::ContextSpec {
                    auto_compact: true,
                    // usable = 12k against ~10k used: over the 70% trigger.
                    context_window: 15_000,
                    provider_window: Default::default(),
                    reserved_tokens: 3_000,
                    preserve_recent_tokens: 500,
                    spill_dir: dir.clone(),
                },
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(tokio::sync::Mutex::new(MCPManager::new())),
            SemanticService::disabled(),
            event_tx,
        )
        .await;

        let request = fake.request(0).expect("one request went to the provider");
        let tool_messages: Vec<&ChatMessage> =
            request.iter().filter(|m| m.role == Role::Tool).collect();
        assert_eq!(tool_messages.len(), 2);
        assert!(
            crate::context::prune::is_cleared(&tool_messages[0].content),
            "old body replaced by the marker, got {}",
            tool_messages[0].content
        );
        assert_eq!(
            tool_messages[1].content, recent_body,
            "the protected tail is untouched"
        );

        // Имя — из очищенного id вызова плюс индекс сообщения: id провайдера
        // между шагами повторяются, и без индекса два вывода легли бы в один
        // файл.
        let spilled = dir.join("call_old__9-2.txt");
        let on_disk = std::fs::read_to_string(&spilled)
            .unwrap_or_else(|e| panic!("spill at {}: {e}", spilled.display()));
        assert_eq!(on_disk, old_body);
        assert!(
            tool_messages[0].content.contains("call_old__9-2.txt"),
            "the marker names the spill path, got {}",
            tool_messages[0].content
        );

        // The app needs the same edit applied to its own history.
        let mut cleared_event = None;
        while let Ok(ev) = event_rx.try_recv() {
            if let AppEvent::Agent {
                conversation,
                event:
                    AgentEvent::ToolOutputCleared {
                        cleared,
                        freed_tokens,
                    },
            } = ev
            {
                assert_eq!(conversation, cid);
                assert!(freed_tokens > 0, "the freed estimate is reported");
                cleared_event = Some(cleared);
            }
        }
        let cleared = cleared_event.expect("ToolOutputCleared emitted");
        assert_eq!(cleared.len(), 1, "only the old result was cleared");
        assert_eq!(cleared[0].0, "call/old..9", "carries the raw tool-call id");
        assert_eq!(
            cleared[0].1, tool_messages[0].content,
            "the marker matches what the provider saw"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A spill that cannot be written leaves the body where it is. The marker
    /// would name a file that is not there, and the text is gone from the
    /// runner's history, the app's, and the saved session at once.
    #[tokio::test]
    async fn a_body_whose_spill_fails_is_never_replaced_by_a_marker() {
        let old_body = "o".repeat(30_000);
        // Unwritable in a portable way: the spill directory's parent is an
        // ordinary file, so `create_dir_all` cannot succeed on any platform.
        let blocker =
            std::env::temp_dir().join(format!("pooprusteek-blocked-{}", uuid::Uuid::new_v4()));
        std::fs::write(&blocker, b"not a directory").expect("the blocking file is created");
        let dir = blocker.join("spill");

        let fake = Arc::new(FakeProvider::with_response("Done."));
        let provider: Arc<dyn LLMProvider> = Arc::clone(&fake) as Arc<dyn LLMProvider>;
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();

        run_agent_loop(
            TurnSpec {
                control: None,
                conversation: ConversationId::next(),
                provider,
                messages: vec![
                    ChatMessage::user("go"),
                    ChatMessage::assistant("<tool_use>…</tool_use>"),
                    ChatMessage::tool("call-old-1", &old_body),
                    ChatMessage::assistant("<tool_use>…</tool_use>"),
                    ChatMessage::tool("call-new-2", &"r".repeat(300)),
                ],
                system_prompt: "system".to_string(),
                model: "fake".to_string(),
                temperature: 0.0,
                max_tokens: 128,
                max_steps: 1,
                max_tools_per_step: 4,
                unattended: true,
                gate: crate::tools::gate::ToolGate::default(),
                tool_output_limit: 0,
                context: crate::context::ContextSpec {
                    auto_compact: true,
                    // The same over-the-trigger window as the rung-1 test.
                    context_window: 15_000,
                    provider_window: Default::default(),
                    reserved_tokens: 3_000,
                    preserve_recent_tokens: 500,
                    spill_dir: dir.clone(),
                },
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(tokio::sync::Mutex::new(MCPManager::new())),
            SemanticService::disabled(),
            event_tx,
        )
        .await;

        let request = fake.request(0).expect("one request went to the provider");
        let tool_messages: Vec<&ChatMessage> =
            request.iter().filter(|m| m.role == Role::Tool).collect();
        assert_eq!(tool_messages.len(), 2);
        assert_eq!(
            tool_messages[0].content, old_body,
            "the body outlives a spill that could not be written"
        );
        while let Ok(ev) = event_rx.try_recv() {
            assert!(
                !matches!(
                    ev,
                    AppEvent::Agent {
                        event: AgentEvent::ToolOutputCleared { .. },
                        ..
                    }
                ),
                "the app must not be told to clear what is only in memory"
            );
        }
        assert!(!dir.exists(), "the spill directory could not be created");

        let _ = std::fs::remove_file(&blocker);
    }

    /// A history that is over rung 2's trigger: one old tool result, one
    /// in-flight one, and an assistant reply between them.
    fn overfull_history(user_body: &str, old_body: &str, recent_body: &str) -> Vec<ChatMessage> {
        vec![
            ChatMessage::user(user_body),
            ChatMessage::assistant("<tool_use>…</tool_use>"),
            ChatMessage::tool("call-old-1", old_body),
            ChatMessage::assistant("<tool_use>…</tool_use>"),
            ChatMessage::tool("call-new-2", recent_body),
        ]
    }

    /// Rung 2 end to end: over 90%, the server-side history is re-seeded — the
    /// bodies are cleared first (rung 1's edit, applied here because this is
    /// the moment it starts to count), then the session is dropped once and
    /// the app is told (`.docs/context-compaction.md` §2.1).
    #[tokio::test]
    async fn a_full_server_side_history_is_cleared_and_the_session_reset() {
        let dir = std::env::temp_dir().join(format!("pooprusteek-reset-{}", uuid::Uuid::new_v4()));
        let fake = Arc::new(FakeProvider::with_response("Done.").server_side_history());
        let provider: Arc<dyn LLMProvider> = Arc::clone(&fake) as Arc<dyn LLMProvider>;
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let cid = ConversationId::next();

        run_agent_loop(
            TurnSpec {
                control: None,
                conversation: cid,
                provider,
                messages: overfull_history("go", &"o".repeat(33_000), &"r".repeat(300)),
                system_prompt: "system".to_string(),
                model: "fake".to_string(),
                temperature: 0.0,
                max_tokens: 128,
                max_steps: 1,
                max_tools_per_step: 4,
                unattended: true,
                gate: crate::tools::gate::ToolGate::default(),
                tool_output_limit: 0,
                context: crate::context::ContextSpec {
                    auto_compact: true,
                    // usable = 12k against ~11.1k used: over the 90% trigger.
                    context_window: 15_000,
                    provider_window: Default::default(),
                    reserved_tokens: 3_000,
                    preserve_recent_tokens: 500,
                    spill_dir: dir.clone(),
                },
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(tokio::sync::Mutex::new(MCPManager::new())),
            SemanticService::disabled(),
            event_tx,
        )
        .await;

        let request = fake.request(0).expect("one request went to the provider");
        let tool_messages: Vec<&ChatMessage> =
            request.iter().filter(|m| m.role == Role::Tool).collect();
        assert_eq!(tool_messages.len(), 2);
        assert!(
            crate::context::prune::is_cleared(&tool_messages[0].content),
            "the settled body is cleared before the session is re-seeded"
        );
        assert_eq!(
            tool_messages[1].content,
            "r".repeat(300),
            "the in-flight tail survives rung 2 exactly as it survives rung 1"
        );
        assert_eq!(fake.resets(), 1, "the session is reset exactly once");

        let mut reset_event = None;
        while let Ok(ev) = event_rx.try_recv() {
            if let AppEvent::Agent {
                conversation,
                event:
                    AgentEvent::SessionReset {
                        before_tokens,
                        after_tokens,
                    },
            } = ev
            {
                assert_eq!(conversation, cid);
                reset_event = Some((before_tokens, after_tokens));
            }
        }
        let (before, after) = reset_event.expect("SessionReset emitted");
        assert!(
            after < before,
            "the fresh session is re-seeded with less than the old one held: {after} vs {before}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Step 4 of rung 2: when even the cleared history would not fit, a reset
    /// would only re-send something oversized, so it does not happen — and
    /// nothing is cleared either. For a provider that keeps the history, a body
    /// cleared without a re-seed never goes on the wire again: it is pure loss,
    /// and the app applies the same edit to the session it saves. Here the bulk
    /// is a user message, which no rung below 3 can touch.
    #[tokio::test]
    async fn no_session_reset_when_the_cleared_history_still_overflows() {
        let dir = std::env::temp_dir().join(format!("pooprusteek-reset-{}", uuid::Uuid::new_v4()));
        let fake = Arc::new(FakeProvider::with_response("Done.").server_side_history());
        let provider: Arc<dyn LLMProvider> = Arc::clone(&fake) as Arc<dyn LLMProvider>;
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();

        run_agent_loop(
            TurnSpec {
                control: None,
                conversation: ConversationId::next(),
                provider,
                // 15k tokens of user text alone, against a 12k usable window.
                messages: overfull_history(&"u".repeat(45_000), &"o".repeat(30_000), "r"),
                system_prompt: "system".to_string(),
                model: "fake".to_string(),
                temperature: 0.0,
                max_tokens: 128,
                max_steps: 1,
                max_tools_per_step: 4,
                unattended: true,
                gate: crate::tools::gate::ToolGate::default(),
                tool_output_limit: 0,
                context: crate::context::ContextSpec {
                    auto_compact: true,
                    context_window: 15_000,
                    provider_window: Default::default(),
                    reserved_tokens: 3_000,
                    preserve_recent_tokens: 500,
                    spill_dir: dir.clone(),
                },
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(tokio::sync::Mutex::new(MCPManager::new())),
            SemanticService::disabled(),
            event_tx,
        )
        .await;

        let request = fake.request(0).expect("one request went to the provider");
        let old = request
            .iter()
            .find(|m| m.role == Role::Tool)
            .expect("the old tool result is still in the history");
        assert_eq!(
            old.content,
            "o".repeat(30_000),
            "a refused re-seed must not cost a single body"
        );
        assert_eq!(
            fake.resets(),
            0,
            "a re-seed that does not fit is worse than no re-seed"
        );
        while let Ok(ev) = event_rx.try_recv() {
            assert!(
                !matches!(
                    ev,
                    AppEvent::Agent {
                        event: AgentEvent::SessionReset { .. }
                            | AgentEvent::ToolOutputCleared { .. },
                        ..
                    }
                ),
                "nothing was reset or cleared, so nothing may be announced"
            );
        }
        assert!(!dir.exists(), "nothing may be spilled on the refusal path");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The refusal is decided once per turn, like every other skip: without a
    /// guard the estimate is redone — and its trace line repeated — on every
    /// step, since `session_reset_done` is only set by a reset that happened.
    #[tokio::test]
    async fn a_refused_session_reset_is_decided_once_per_turn() {
        let trace =
            std::env::temp_dir().join(format!("pooprusteek-trace-{}.log", uuid::Uuid::new_v4()));
        let dir = std::env::temp_dir().join(format!("pooprusteek-reset-{}", uuid::Uuid::new_v4()));
        crate::debug_log::configure(trace.clone(), crate::debug_log::Format::Human);
        crate::debug_log::set_enabled(true).expect("the trace sink opens");

        let call = r#"<tool_use><name>loud</name><arguments>{}</arguments></tool_use>"#;
        let fake = Arc::new(
            FakeProvider::with_responses(vec![
                call.to_string(),
                call.to_string(),
                "Done.".to_string(),
            ])
            .server_side_history(),
        );
        let provider: Arc<dyn LLMProvider> = Arc::clone(&fake) as Arc<dyn LLMProvider>;
        let tools = Arc::new(ToolRegistry::new());
        tools.register(Arc::new(LoudTool));
        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        let cid = ConversationId::next();

        run_agent_loop(
            TurnSpec {
                control: None,
                conversation: cid,
                provider,
                // The same history rung 2 refuses to re-seed, over three steps.
                messages: overfull_history(&"u".repeat(45_000), &"o".repeat(30_000), "r"),
                system_prompt: "system".to_string(),
                model: "fake".to_string(),
                temperature: 0.0,
                max_tokens: 128,
                max_steps: 5,
                max_tools_per_step: 4,
                unattended: true,
                gate: crate::tools::gate::ToolGate::default(),
                tool_output_limit: 0,
                context: crate::context::ContextSpec {
                    auto_compact: true,
                    context_window: 15_000,
                    provider_window: Default::default(),
                    reserved_tokens: 3_000,
                    preserve_recent_tokens: 500,
                    spill_dir: dir.clone(),
                },
            },
            tools,
            Arc::new(tokio::sync::Mutex::new(MCPManager::new())),
            SemanticService::disabled(),
            event_tx,
        )
        .await;
        crate::debug_log::set_enabled(false).expect("the trace is closed again");

        assert!(
            fake.request(2).is_some(),
            "the turn has to run more than one step for this to mean anything"
        );
        assert_eq!(fake.resets(), 0, "the re-seed is refused, not performed");
        assert!(
            trace.exists(),
            "the trace went elsewhere: the sink was already configured"
        );
        // The id makes the count immune to whatever else logs in parallel.
        let needle = format!("conversation={cid} reason=still_over_usable");
        let refusals = std::fs::read_to_string(&trace)
            .expect("the trace is readable")
            .lines()
            .filter(|line| line.contains(&needle))
            .count();
        assert_eq!(refusals, 1, "one refusal per turn, not one per step");

        let _ = std::fs::remove_file(&trace);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Rung 2 is only a lever for providers whose history lives upstream. A
    /// provider that is sent the whole array every step is compacted by rungs 1
    /// and 3 instead, and its session is never reset.
    #[tokio::test]
    async fn a_local_history_provider_never_resets_the_session() {
        let dir = std::env::temp_dir().join(format!("pooprusteek-reset-{}", uuid::Uuid::new_v4()));
        let fake = Arc::new(FakeProvider::with_response("Done."));
        let provider: Arc<dyn LLMProvider> = Arc::clone(&fake) as Arc<dyn LLMProvider>;
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();

        run_agent_loop(
            TurnSpec {
                control: None,
                conversation: ConversationId::next(),
                provider,
                // The same 92%-full history that resets a server-side session.
                messages: overfull_history("go", &"o".repeat(33_000), &"r".repeat(300)),
                system_prompt: "system".to_string(),
                model: "fake".to_string(),
                temperature: 0.0,
                max_tokens: 128,
                max_steps: 1,
                max_tools_per_step: 4,
                unattended: true,
                gate: crate::tools::gate::ToolGate::default(),
                tool_output_limit: 0,
                context: crate::context::ContextSpec {
                    auto_compact: true,
                    context_window: 15_000,
                    provider_window: Default::default(),
                    reserved_tokens: 3_000,
                    preserve_recent_tokens: 500,
                    spill_dir: dir.clone(),
                },
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(tokio::sync::Mutex::new(MCPManager::new())),
            SemanticService::disabled(),
            event_tx,
        )
        .await;

        assert_eq!(fake.resets(), 0, "rung 2 is not for this provider");
        while let Ok(ev) = event_rx.try_recv() {
            assert!(!matches!(
                ev,
                AppEvent::Agent {
                    event: AgentEvent::SessionReset { .. },
                    ..
                }
            ));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// One turn against a provider that reports its own session tally, with a
    /// `ContextSpec` that leaves `usable` at 12k.
    async fn turn_with_session_tokens(
        fake: &Arc<FakeProvider>,
        messages: Vec<ChatMessage>,
    ) -> (ConversationId, mpsc::UnboundedReceiver<AppEvent>) {
        let dir = std::env::temp_dir().join(format!("pooprusteek-tally-{}", uuid::Uuid::new_v4()));
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let cid = ConversationId::next();

        run_agent_loop(
            TurnSpec {
                control: None,
                conversation: cid,
                provider: Arc::clone(fake) as Arc<dyn LLMProvider>,
                messages,
                system_prompt: "system".to_string(),
                model: "fake".to_string(),
                temperature: 0.0,
                max_tokens: 128,
                max_steps: 1,
                max_tools_per_step: 4,
                unattended: true,
                gate: crate::tools::gate::ToolGate::default(),
                tool_output_limit: 0,
                context: crate::context::ContextSpec {
                    auto_compact: true,
                    context_window: 15_000,
                    provider_window: Default::default(),
                    reserved_tokens: 3_000,
                    preserve_recent_tokens: 500,
                    spill_dir: dir.clone(),
                },
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(tokio::sync::Mutex::new(MCPManager::new())),
            SemanticService::disabled(),
            event_tx,
        )
        .await;

        let _ = std::fs::remove_dir_all(&dir);
        (cid, event_rx)
    }

    fn reported_usage(event_rx: &mut mpsc::UnboundedReceiver<AppEvent>) -> Option<u32> {
        let mut used_reported = None;
        while let Ok(ev) = event_rx.try_recv() {
            if let AppEvent::Agent {
                event: AgentEvent::ContextUsage(used),
                ..
            } = ev
            {
                used_reported = Some(used);
            }
        }
        used_reported
    }

    /// The live defect: after a session reset the server holds only the
    /// re-seed, but the local history is as long as ever. Measured locally,
    /// the meter reads full again on the very next turn and the session is
    /// reset every turn. A provider that reports its own tally is believed.
    #[tokio::test]
    async fn a_reported_session_tally_outranks_the_local_history() {
        let fake = Arc::new(
            FakeProvider::with_response("Done.")
                .server_side_history()
                // The freshly re-seeded session: 8% of the 12k usable window,
                // while the local history below is over 90% of it.
                .with_session_tokens(1_000),
        );

        let (_, mut event_rx) =
            turn_with_session_tokens(&fake, overfull_history("go", &"o".repeat(33_000), "r")).await;

        assert_eq!(
            fake.resets(),
            0,
            "the session the provider actually holds is nearly empty"
        );
        assert_eq!(
            reported_usage(&mut event_rx),
            Some(1_000),
            "the status bar is fed the same number the rungs judged"
        );
    }

    /// And the other direction: a short local history does not excuse a
    /// session the provider says is full.
    #[tokio::test]
    async fn a_full_reported_tally_resets_even_with_a_short_local_history() {
        let fake = Arc::new(
            FakeProvider::with_response("Done.")
                .server_side_history()
                // 95% of the 12k usable window, against ~2 tokens of history.
                .with_session_tokens(11_500),
        );

        let (cid, mut event_rx) =
            turn_with_session_tokens(&fake, vec![ChatMessage::user("go")]).await;

        assert_eq!(fake.resets(), 1, "rung 2 acted on the provider's number");
        let mut reset_event = None;
        while let Ok(ev) = event_rx.try_recv() {
            if let AppEvent::Agent {
                conversation,
                event: AgentEvent::SessionReset { before_tokens, .. },
            } = ev
            {
                assert_eq!(conversation, cid);
                reset_event = Some(before_tokens);
            }
        }
        assert_eq!(
            reset_event,
            Some(11_500),
            "what was reset is what the provider reported holding"
        );
    }

    /// Табло без серверной истории — не размер того, что уходит на провод:
    /// такой провайдер меряется по локальной истории, как раньше.
    #[tokio::test]
    async fn a_tally_counts_only_for_a_provider_that_keeps_the_history() {
        let fake = Arc::new(FakeProvider::with_response("Done.").with_session_tokens(1_000));

        let (_, mut event_rx) =
            turn_with_session_tokens(&fake, vec![ChatMessage::user("go")]).await;

        let used = reported_usage(&mut event_rx).expect("usage is reported");
        assert!(
            used < 1_000,
            "the wire size is the local history, not a tally of no session: {used}"
        );
    }

    /// Взвод таймера — сквозной путь: разбор вызова, ветка `timer`, запись
    /// в хранилище того самого реестра, который держит и приложение.
    #[tokio::test]
    async fn a_timer_call_lands_in_the_registry_store() {
        let call = r#"<tool_use><name>timer</name><arguments>{"action":"set","after":"10m","note":"check the build","wake":true}</arguments></tool_use>"#;
        let provider: Arc<dyn LLMProvider> = Arc::new(FakeProvider::with_responses(vec![
            call.to_string(),
            "Timer is set.".to_string(),
        ]));
        let tools = Arc::new(ToolRegistry::new());
        let cid = ConversationId::next();

        run_timer_turn(provider, Arc::clone(&tools), cid, false).await;

        let pending = tools.timers().list(Some(cid.0));
        assert_eq!(pending.len(), 1, "the call must leave one armed timer");
        assert_eq!(pending[0].note, "check the build");
        assert!(pending[0].wake, "wake=true must survive the round trip");
    }

    /// Фоновому ходу таймеры недоступны: его беседа исчезает вместе с
    /// ответом, и таймер осиротел бы по построению.
    #[tokio::test]
    async fn a_background_turn_cannot_arm_a_timer() {
        let call = r#"<tool_use><name>timer</name><arguments>{"action":"set","after":"10m","note":"later"}</arguments></tool_use>"#;
        let provider: Arc<dyn LLMProvider> = Arc::new(FakeProvider::with_responses(vec![
            call.to_string(),
            "Cannot.".to_string(),
        ]));
        let tools = Arc::new(ToolRegistry::new());
        let cid = ConversationId::next();

        run_timer_turn(provider, Arc::clone(&tools), cid, true).await;

        assert!(tools.timers().list(None).is_empty());
    }

    /// Один ход поверх переданного реестра — хранилище таймеров живёт
    /// именно в нём, поэтому реестр должен пережить прогон.
    async fn run_timer_turn(
        provider: Arc<dyn LLMProvider>,
        tools: Arc<ToolRegistry>,
        conversation: ConversationId,
        unattended: bool,
    ) {
        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        run_agent_loop(
            TurnSpec {
                control: None,
                conversation,
                provider,
                messages: vec![ChatMessage::user("remind me")],
                system_prompt: "system".to_string(),
                model: "fake".to_string(),
                temperature: 0.0,
                max_tokens: 128,
                max_steps: 4,
                max_tools_per_step: 4,
                unattended,
                gate: crate::tools::gate::ToolGate::default(),
                tool_output_limit: 0,
                context: crate::context::ContextSpec::default(),
            },
            tools,
            Arc::new(tokio::sync::Mutex::new(MCPManager::new())),
            SemanticService::disabled(),
            event_tx,
        )
        .await;
    }
}
