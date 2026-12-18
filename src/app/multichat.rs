//! Multi-conversation management: `/btw` sidechats, sub-agents, and parallel
//! session switching. With the unified [`Conversations`](conversation::Conversations)
//! store there is no live/parked split — switching focus is just a focus change,
//! and every conversation (focused or not) is a full record.

use super::{App, conversation, generation};
use crate::app::events::AppEvent;
use crate::custom::agents::AgentDef;
use crate::error::AppResult;
use crate::gateway::handle::CallSource;
use crate::gateway::types::Role as ServiceRole;
use crate::provider::{ChatMessage, Role};
use crate::tools::gate::ToolGate;
use std::sync::Arc;

/// Сводку делает служебная модель, если роль настроена; иначе прежний провайдер
/// чата. Форк одноразовый в любом случае: серверная сессия беседы не пачкается.
fn summariser_for(
    gateway: &crate::gateway::handle::GatewayHandle,
    chat: &Arc<dyn crate::provider::LLMProvider>,
) -> Arc<dyn crate::provider::LLMProvider> {
    gateway
        .provider_for_role(ServiceRole::Summary, CallSource::Role(ServiceRole::Summary))
        .map_or_else(|| chat.fork(), |provider| provider.fork())
}

/// Fire-and-forget deletion of an ephemeral conversation's server-side
/// session — one-shot sidechat/sub-agent runs must not pile up junk chats on
/// the user's DeepSeek account. Detached: session cleanup must never block
/// the event loop, and a failure only means one leftover chat upstream.
fn discard_remote_session_of(conv: &conversation::Conversation) {
    if let Some(provider) = conv.provider.clone() {
        tokio::spawn(async move {
            if let Err(e) = provider.discard_remote_session().await {
                tracing::debug!("failed to delete ephemeral remote session: {e}");
            }
        });
    }
}

/// A short display title for a conversation: the service title when one arrived,
/// otherwise the opening of the first user message.
pub(crate) fn conversation_title(conv: &conversation::Conversation) -> String {
    let service = conv.title.trim();
    if !service.is_empty() {
        return service.to_string();
    }
    conv.messages
        .iter()
        .find(|m| m.role == Role::User)
        .map(|m| {
            m.content
                .chars()
                .take(40)
                .collect::<String>()
                .replace('\n', " ")
        })
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "(empty chat)".to_string())
}

impl App {
    /// Фоновый ход (`/btw`, суб-агент) на форке провайдера родителя. Его
    /// инструменты подтверждаются как обычно; итог уходит в родительский чат.
    pub(crate) async fn spawn_background_agent(
        &mut self,
        kind: conversation::ConversationKind,
        parent: conversation::ConversationId,
        title: String,
        prompt: String,
        agent: Option<AgentDef>,
        gate: ToolGate,
    ) -> AppResult<()> {
        // Провайдер того чата, что запросил: у параллельных чатов он бывает свой.
        let parent_provider = self
            .state
            .conversations
            .get(parent)
            .and_then(|conv| conv.provider.as_ref())
            .or(self.state.focused().provider.as_ref())
            .map(|provider| provider.fork());
        let Some(provider) = parent_provider else {
            self.note_to(
                parent,
                ChatMessage::system(&format!(
                    "⚠ Background agent '{title}' could not start: no provider is configured."
                )),
            );
            return Ok(());
        };

        let id = conversation::ConversationId::next();
        let session_id = crate::session::create_session_id();
        let messages = vec![ChatMessage::user(&prompt)];
        let system_prompt =
            super::system_prompt::build(self.prompt_inputs(provider.native_tools())).await;

        let mut generation = generation::GenerationState::default();
        generation.begin(std::time::Instant::now());

        let handle = self.runtime.spawn(
            super::runtime::TurnSpec::background(
                id,
                Arc::clone(&provider),
                &prompt,
                &system_prompt,
                &self.config,
                crate::context::ContextSpec::new(
                    &self.config.context,
                    self.state.provider_context_window,
                    &session_id,
                ),
            )
            .restricted(agent.as_ref(), &gate),
        );

        self.state
            .conversations
            .add_background(conversation::Conversation {
                id,
                kind,
                parent: Some(parent),
                title,
                title_requested: true,
                session_id,
                session_started_at: chrono::Utc::now().to_rfc3339(),
                messages,
                provider: Some(provider),
                generation,
                agent_task: Some(handle),
                tag: None,
                broken: false,
                context_used: 0,
                compact_mode: None,
                plan_mode: false,
                control: Default::default(),
                compacting: None,
                deferred: Vec::new(),
                fenced: false,
                current_tool: None,
                queued: std::collections::VecDeque::new(),
                queue_paused: false,
                preparing: None,
            });
        Ok(())
    }

    /// `/btw` — one-shot side-question whose answer flushes into the chat.
    pub(crate) async fn spawn_sidechat(&mut self, question: String) -> AppResult<()> {
        let parent = self.state.conversations.focused_id();
        self.spawn_background_agent(
            conversation::ConversationKind::Sidechat,
            parent,
            question.clone(),
            question.clone(),
            None,
            ToolGate::default().with_limits(self.state.profile.permissions().limits()),
        )
        .await?;
        let started = format!("◈ btw started — {question}");
        // Посреди хода заметка разорвала бы открытое сообщение: хватит строки состояния.
        if self.state.focused().is_busy() {
            self.state.status_message = started;
        } else {
            self.state
                .focused_mut()
                .messages
                .push(ChatMessage::system(&started));
        }
        Ok(())
    }

    /// Spawn a tracked background sub-agent (from the model's `task` tool or
    /// `/agent`). Its result is delivered into the spawning chat when done.
    pub(crate) async fn spawn_sub_agent(
        &mut self,
        parent: conversation::ConversationId,
        label: String,
        prompt: String,
        agent: Option<AgentDef>,
        gate: ToolGate,
    ) -> AppResult<()> {
        self.spawn_background_agent(
            conversation::ConversationKind::SubAgent,
            parent,
            label.clone(),
            prompt,
            agent,
            gate,
        )
        .await?;
        self.note_to(
            parent,
            ChatMessage::ui_system(&format!("🤖 sub-agent started — {label}")),
        );
        Ok(())
    }

    /// Stop a running background conversation (sidechat / sub-agent) by id.
    pub(crate) async fn stop_background(&mut self, target: conversation::ConversationId) {
        // Его запросы подтверждения уходят вместе с ним: иначе модалка висела
        // бы над задачей, которой нет, а «всегда» сохраняло бы правило зря.
        self.purge_interactions_for(target).await;
        self.state.background.shutdown_chat(target).await;
        if let Some(mut conv) = self.state.conversations.remove(target) {
            self.drop_timers_of(target);
            if let Some(handle) = conv.agent_task.take() {
                handle.abort();
            }
            discard_remote_session_of(&conv);
            let title = if conv.title.is_empty() {
                "(background agent)".to_string()
            } else {
                conv.title
            };
            // Родитель должен знать, что порученное ему не сделают.
            let parent = conv
                .parent
                .unwrap_or_else(|| self.state.conversations.focused_id());
            self.note_to(
                parent,
                ChatMessage::system(&format!(
                    "⏹ Background agent '{title}' was stopped by the user before it finished."
                )),
            );
        }
    }

    /// Заметка в чат `target`, отложенная до конца его хода. Нет такого чата —
    /// только строкой на экране: в чужую историю она не идёт.
    fn note_to(&mut self, target: conversation::ConversationId, note: ChatMessage) {
        match self.state.conversations.get_mut(target) {
            Some(conv) => conv.deliver_note(note),
            None => self
                .state
                .focused_mut()
                .messages
                .push(ChatMessage::ui_system(&note.content)),
        }
    }

    /// Remove a finished sidechat / sub-agent and flush its result (answer or
    /// error) into the chat that spawned it (or the focused chat).
    pub(crate) fn finish_background(
        &mut self,
        target: conversation::ConversationId,
        error: Option<String>,
    ) {
        let Some(conv) = self.state.conversations.remove(target) else {
            return;
        };
        self.drop_timers_of(target);
        discard_remote_session_of(&conv);
        let label = match conv.kind {
            conversation::ConversationKind::SubAgent => "🤖 sub-agent",
            _ => "◈ btw",
        };
        // Тот же итог, что у `task`: ответ и что сделано, или провал и последняя реплика.
        let last_text = conv
            .messages
            .iter()
            .rev()
            .find(|m| m.role == Role::Assistant && !m.content.trim().is_empty())
            .map(|m| m.content.trim().to_string())
            .unwrap_or_default();
        let ran: Vec<String> = conv
            .messages
            .iter()
            .filter(|m| m.role == Role::Tool && !m.tool_error)
            .filter_map(|m| m.name.clone())
            .collect();
        let end = match &error {
            Some(error) => Some(Err(error.as_str())),
            None if !last_text.is_empty() => Some(Ok(last_text.as_str())),
            None => None,
        };
        let block = crate::agent::sub_agent::background_block(
            label,
            &conv.title,
            &crate::agent::sub_agent::report(&conv.title, end, &last_text, &ran),
        );

        // В чат, который его запустил. Тот закрыт — только строкой на экране:
        // в историю чужого чата итог не идёт.
        let focused_id = self.state.conversations.focused_id();
        let parent = conv.parent.unwrap_or(focused_id);
        if parent != focused_id && self.state.conversations.get(parent).is_some() {
            self.state
                .focused_mut()
                .messages
                .push(ChatMessage::ui_system(&format!(
                    "{label} finished in another chat — {}",
                    conv.title
                )));
        }
        self.note_to(parent, ChatMessage::system(&block));
        if parent == focused_id {
            self.auto_save_session();
        }
    }

    /// Open a fresh parallel session and focus it; the current one keeps
    /// running in the background.
    pub(crate) fn new_conversation(&mut self) {
        if self.state.modal.is_some() {
            return;
        }
        let blank = self.blank_conversation();
        let has_provider = blank.provider.is_some();
        self.state.conversations.open(blank);
        self.state.scroll_offset = 0;
        self.state.status_message = if has_provider { "Ready" } else { "No provider" }.to_string();
        self.state.focused_mut().messages.push(ChatMessage::system(
            "New chat opened. /chats or Tab to switch between chats.",
        ));
    }

    /// Выйти на главную (Esc, Ctrl+C, `/home`): пустая беседа встаёт на место
    /// текущей. Та уже сохранена и открывается из `/resume`. `false` — нельзя.
    pub(crate) fn go_home(&mut self) -> bool {
        let old = self.state.conversations.focused_id();
        let busy = self.state.focused().generation.active
            || self.state.focused().agent_task.is_some()
            || self
                .state
                .conversations
                .iter()
                .any(|conv| conv.parent == Some(old) && conv.is_streaming());
        if busy {
            self.state.status_message =
                "This chat is still working: Esc stops it, then Esc again goes home".to_string();
            return false;
        }
        self.auto_save_session();
        let blank = self.blank_conversation();
        self.state.conversations.open(blank);
        self.state.conversations.remove(old);
        self.state.scroll_offset = 0;
        self.state.autocomplete = crate::app::AutocompleteState::default();
        self.state.status_message = "Ready".to_string();
        true
    }

    /// Пустая беседа со своим форком провайдера и новым id сессии.
    fn blank_conversation(&self) -> conversation::Conversation {
        let provider = self.state.focused().provider.as_ref().map(|p| p.fork());
        conversation::Conversation {
            id: conversation::ConversationId::next(),
            kind: conversation::ConversationKind::Session,
            parent: None,
            title: String::new(),
            title_requested: false,
            session_id: crate::session::create_session_id(),
            session_started_at: chrono::Utc::now().to_rfc3339(),
            messages: Vec::new(),
            provider,
            generation: generation::GenerationState::default(),
            agent_task: None,
            tag: None,
            broken: false,
            context_used: 0,
            compact_mode: None,
            plan_mode: false,
            control: Default::default(),
            compacting: None,
            deferred: Vec::new(),
            fenced: false,
            current_tool: None,
            queued: std::collections::VecDeque::new(),
            queue_paused: false,
            preparing: None,
        }
    }

    /// Switch focus to another conversation (its stream keeps running).
    pub(crate) fn switch_to(&mut self, target: conversation::ConversationId) {
        if target == self.state.conversations.focused_id()
            || self.state.modal.is_some()
            || !self.state.conversations.contains(target)
        {
            return;
        }
        self.state.conversations.set_focus(target);
        self.state.scroll_offset = 0;
        self.state.status_message = if self.state.focused().generation.active {
            "Thinking...".to_string()
        } else {
            "Ready".to_string()
        };
    }

    /// Cycle focus to the next (`+1`) / previous (`-1`) user chat by id order.
    /// Sidechats / sub-agents are excluded — same set as the `/chats` picker;
    /// they finalize-and-remove themselves, which focus must not race.
    pub(crate) fn cycle_focus(&mut self, dir: i64) {
        if self.state.modal.is_some() {
            return;
        }
        let ids = self.state.conversations.ordered_session_ids();
        if ids.len() <= 1 {
            return;
        }
        let focused = self.state.conversations.focused_id();
        let cur = ids.iter().position(|&i| i == focused).unwrap_or(0);
        let len = ids.len() as i64;
        let next = ids[(((cur as i64 + dir) % len + len) % len) as usize];
        self.switch_to(next);
    }

    /// Open the `/chats` picker listing parallel sessions (not sidechats /
    /// sub-agents); selecting one switches focus.
    pub(crate) async fn open_chats_picker(&mut self) {
        use crate::app::events::{Modal, PickerItem, PickerKind, PickerMode, PickerState};

        let focused = self.state.conversations.focused_id();
        let mut items: Vec<(conversation::ConversationId, PickerItem)> = Vec::new();
        for conv in self.state.conversations.iter() {
            // Sidechats / sub-agents live in `/agents`, not the chat switcher.
            if conv.kind == conversation::ConversationKind::Sidechat
                || conv.kind == conversation::ConversationKind::SubAgent
            {
                continue;
            }
            let marker = if conv.id == focused { "● " } else { "  " };
            let label = format!(
                "{marker}{}{}",
                conversation_title(conv),
                if conv.is_streaming() {
                    "  [streaming]"
                } else {
                    ""
                }
            );
            items.push((conv.id, PickerItem::new(label, conv.id.0.to_string())));
        }
        items.sort_by_key(|(id, _)| id.0);

        let picker = PickerState::new_with_kind(
            "Chats — Enter to switch",
            items.into_iter().map(|(_, item)| item).collect(),
            PickerMode::Single,
            PickerKind::Chats,
        );
        self.state.modal = Some(Modal::Picker(picker));
    }

    /// Open the `/agents` picker listing running background sub-agents and
    /// sidechats; selecting one stops it.
    pub(crate) async fn open_agents_picker(&mut self) {
        use crate::app::events::{Modal, PickerItem, PickerKind, PickerMode, PickerState};

        let items: Vec<PickerItem> = self
            .state
            .conversations
            .iter()
            .filter(|c| {
                c.kind == conversation::ConversationKind::SubAgent
                    || c.kind == conversation::ConversationKind::Sidechat
            })
            .map(|c| {
                let tag = match c.kind {
                    conversation::ConversationKind::SubAgent => "🤖",
                    _ => "◈",
                };
                let label = format!(
                    "{tag} {}{}",
                    if c.title.is_empty() {
                        "(agent)".to_string()
                    } else {
                        c.title.clone()
                    },
                    if c.is_streaming() {
                        "  [running]"
                    } else {
                        "  [done]"
                    }
                );
                PickerItem::new(label, c.id.0.to_string())
            })
            .collect();

        if items.is_empty() {
            self.state
                .focused_mut()
                .messages
                .push(ChatMessage::system("No background agents running."));
            return;
        }

        let picker = PickerState::new_with_kind(
            "Agents — Enter to stop",
            items,
            PickerMode::Single,
            PickerKind::Agents,
        );
        self.state.modal = Some(Modal::Picker(picker));
    }
}

impl App {
    /// `/compact [1|2|3]` — run rung 3 by hand. Spawned, never awaited on the
    /// event loop (invariant 1): summarising is one model call per chunk.
    pub(crate) fn spawn_compaction(&mut self, requested: Option<u8>) {
        let conversation = self.state.conversations.focused_id();
        let Some(chat) = self.state.conversations.get(conversation) else {
            return;
        };
        // Both refusals guard the same thing: the task rewrites a snapshot of
        // the history, so nothing else may be appending to it meanwhile.
        if chat.compacting.is_some() {
            self.state.status_message =
                "Already compacting this chat — wait for it to finish.".to_string();
            return;
        }
        if chat.is_streaming() {
            self.state.status_message =
                "Cannot compact while the chat is streaming — stop the turn or wait.".to_string();
            return;
        }
        let Some(provider) = chat.provider.clone() else {
            self.announce("No provider configured — cannot compact.");
            return;
        };
        let mode = crate::context::modes::CompactMode::from_number(
            requested
                .or(chat.compact_mode)
                .unwrap_or_else(|| self.config.context.effective_compact_mode()),
        );
        let messages = chat.messages.clone();
        let budget = crate::context::spec::budget_from_config(
            &self.config,
            self.state.provider_context_window,
        );
        // No window means no budget to plan against; mode 1 needs one to judge
        // whether the opening turn is small enough to keep.
        let usable = budget.usable().unwrap_or(0);
        let model = self.config.active_model().to_string();
        let event_tx = self.event_tx.clone();
        let snapshot_len = messages.len();
        // Служебная роль выбирается на цикле событий, зовёт модель — уже в фоне.
        let summariser = summariser_for(&self.gateway, &provider);
        self.state.status_message = format!("Compacting with mode {}…", mode.number());
        let handle = tokio::spawn(async move {
            // Summarise on a throwaway fork, never on the chat's own handle: a
            // DeepSeek provider would otherwise write the summariser prompt and
            // its reply into the live server branch the user can open in the
            // web UI.
            let outcome =
                crate::context::compact::compact(&summariser, &messages, mode, usable, &model)
                    .await;
            let _ = summariser.discard_remote_session().await;
            // A provider that keeps history server-side still holds the old,
            // uncompacted branch. Rewriting the local copy changes nothing until
            // the server is made to forget it, so re-seed from the summary.
            // Сброс не удался — сервер помнит несжатую ветку; молча сказать
            // «сжато» значило бы соврать о том, что увидит модель.
            let reset_failed = match &outcome {
                Ok(_) if provider.keeps_server_side_history() => {
                    provider.reset().await.err().map(|error| error.to_string())
                }
                _ => None,
            };
            let (messages, status) = match outcome {
                Ok(done) => (
                    Some(done.messages),
                    format!(
                        "Compacted with mode {}: ~{} tokens instead of ~{} ({} model call(s)){}",
                        mode.number(),
                        done.after_tokens,
                        done.before_tokens,
                        done.calls,
                        reset_failed.map_or_else(String::new, |error| format!(
                            " — but the server session could not be reset ({error}), so the model still sees the old history"
                        ))
                    ),
                ),
                Err(reason) => (None, reason),
            };
            let _ = event_tx.send(AppEvent::CompactFinished {
                conversation,
                messages,
                status,
            });
        });
        if let Some(target) = self.state.conversations.get_mut(conversation) {
            if let Some(number) = requested {
                target.compact_mode = Some(number);
            }
            target.begin_compaction(snapshot_len, std::time::Instant::now());
            // Kept so Ctrl+C / Esc can abort the run; that path clears the flag
            // itself, because an aborted task sends no `CompactFinished`.
            target.agent_task = Some(handle);
        }
    }
}

impl App {
    /// `/compact` закончил. Итог вклеивается, а не отбрасывается: выжимка уже
    /// оплачена, и дописать пришедшее следом ничего не теряет.
    pub(crate) fn on_compact_finished(
        &mut self,
        conversation: conversation::ConversationId,
        messages: Option<Vec<crate::provider::ChatMessage>>,
        status: String,
    ) {
        let mut status = status;
        let Some(target) = self.state.conversations.get_mut(conversation) else {
            return;
        };
        match (target.end_compaction(), messages) {
            (Some(base), Some(rebuilt)) => match target.swap_compacted(base, rebuilt) {
                Some(0) => {}
                Some(extra) => status = format!("{status}; kept {extra} newer message(s)"),
                None => {
                    status =
                        "Compaction dropped: this chat's history changed while it ran.".to_string();
                }
            },
            (Some(_), None) => {}
            // Флага нет — прогон отменили, его история заведомо устарела.
            (None, _) => status = "Compaction dropped: it was cancelled.".to_string(),
        }
        target.push_ui_note(ChatMessage::ui_system(&status));
        if conversation == self.state.conversations.focused_id() {
            self.state.status_message = status;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::handle::{DisabledGateway, GatewayHandle};
    use crate::gateway::testkit::{FakeBackend, rig};
    use crate::provider::fake::FakeProvider;

    const SUMMARY_RIG: &str = r#"
        [gateway]
        enabled = true

        [[accounts]]
        id = "cheap"
        provider = "custom"
        base_url = "http://cheap.invalid/v1"
        secret = "none"
        model = "cheap-model"

        [[routes]]
        id = "main"
        steps = [{ account = "cheap" }]

        [[routes]]
        id = "cheap"
        steps = [{ account = "cheap" }]

        [roles]
        main = "main"
        summary = "cheap"
    "#;

    /// Обе стороны: без роли сводку делает провайдер чата, с ролью — служебный.
    #[test]
    fn the_summary_role_takes_the_compaction_call_only_when_it_is_set() {
        let chat: Arc<dyn crate::provider::LLMProvider> =
            Arc::new(FakeProvider::with_response("сводка"));
        let off: GatewayHandle = Arc::new(DisabledGateway::new());
        assert_eq!(
            summariser_for(&off, &chat).model(),
            "fake",
            "a disabled gateway keeps the chat's own provider"
        );

        let rig = rig(SUMMARY_RIG, vec![("cheap", FakeBackend::new(vec![]))]);
        let on: GatewayHandle = Arc::new(rig.engine);
        assert_eq!(
            summariser_for(&on, &chat).model(),
            "auto/cheap",
            "the configured role serves the summary"
        );
    }
}
