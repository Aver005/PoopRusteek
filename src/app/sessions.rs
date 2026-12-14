//! Session lifecycle controller: `/load` (local + remote fetch + remote-link
//! aliveness), broken-session recovery, the `/delete` flow, and per-turn
//! auto-save. All network work is spawned off the event loop and reports
//! back through `AppEvent`s (`SessionFetched`, `SessionAvailabilityChecked`,
//! `RemoteSessionsListed`, `SessionsDeleted`).

use super::events::{AppEvent, Modal};
use super::{App, conversation, events};
use crate::provider::ChatMessage;
use crate::session;
use std::sync::Arc;

impl App {
    /// Открыть сессию: файл читается в фоне (инвариант 1), применяет его
    /// `on_local_session_read`. Новое открытие отменяет ещё не прочитанное.
    pub(super) fn handle_load_session(&mut self, session_id: &str) {
        self.state.session_load += 1;
        let generation = self.state.session_load;
        let conversation = self.state.conversations.focused_id();
        let session_id = session_id.to_string();
        let config = self.config.clone();
        let event_tx = self.event_tx.clone();
        self.state.status_message = format!("Opening session {session_id}...");
        tokio::task::spawn_blocking(move || {
            let result = session::load_local(&session_id, &config).map_err(|e| e.to_string());
            let queued = session::read_queued(&session_id);
            let _ = event_tx.send(AppEvent::LocalSessionRead {
                conversation,
                generation,
                session_id,
                result,
                queued,
            });
        });
    }

    pub(super) async fn on_local_session_read(
        &mut self,
        conversation: conversation::ConversationId,
        generation: u64,
        session_id: &str,
        result: Result<session::Session, String>,
        queued: Vec<conversation::QueuedMessage>,
    ) {
        // Пока файл читался, открыли другую сессию или ушли в другой чат.
        if generation != self.state.session_load
            || conversation != self.state.conversations.focused_id()
        {
            return;
        }
        match result {
            Ok(s) => {
                self.state.focused_mut().messages = s.messages.clone();
                // Заметки старого чата в загруженную сессию не попадают.
                self.state.focused_mut().deferred.clear();
                self.state.attached_files.clear();
                self.state.focused_mut().session_id = s.id.clone();
                self.state.focused_mut().tag = s.tag.clone();
                self.state.focused_mut().broken = s.broken;
                // Загруженный чат уже назван: второй раз модель его не называет.
                self.state.focused_mut().title = s.title.clone().unwrap_or_default();
                self.state.focused_mut().title_requested =
                    !s.title.as_deref().unwrap_or("").trim().is_empty();
                self.state.scroll_offset = 0;
                self.state.input.buffer.clear();
                self.state.input.cursor = 0;
                self.state.input.selection_anchor = None;
                self.state.autocomplete = Default::default();
                self.state.restore_queued_to_input();
                let unsent = self.restore_saved_queue(&s.id, queued);
                self.state.focused_mut().generation.active = false;
                let aborted = self.state.conversations.focused_id();
                self.abort_turn_of(aborted);
                self.purge_interactions_for(aborted).await;

                let count = s.messages.len();
                self.state.status_message =
                    format!("Loaded local session {session_id} ({count} messages)");
                if unsent > 0 {
                    self.state.status_message +=
                        &format!(", {unsent} unsent message(s) back in the input");
                }

                if s.broken {
                    self.state.focused_mut().messages.push(ChatMessage::system(
                        "This session's remote DeepSeek link was already found unreachable — \
                        a fresh remote session will be created and your full local history \
                        sent as context with your next message.",
                    ));
                }

                let provider = self.state.focused().provider.clone();
                let conversation = self.state.conversations.focused_id();
                if let (Some(provider), Some(route)) = (&provider, &s.route_state) {
                    provider.seed_route_state(route.clone());
                }

                match (provider, s.provider_session_id.clone()) {
                    (Some(provider), Some(remote_id)) => {
                        // Verify off the event loop: a slow/hung network check
                        // here must not freeze the whole TUI. `s` (messages +
                        // metadata) rides along so the result handler can
                        // persist a "confirmed broken" session without
                        // re-reading the file.
                        let parent_message_id = s.provider_parent_message_id;
                        let event_tx = self.event_tx.clone();
                        tokio::spawn(async move {
                            let liveness = provider.check_session(&remote_id).await;
                            let _ = event_tx.send(AppEvent::SessionAvailabilityChecked {
                                conversation,
                                session: s,
                                remote_id,
                                parent_message_id,
                                liveness,
                            });
                        });
                    }
                    (Some(provider), None) => {
                        // No remote link to verify (never established, or
                        // already cleared by an earlier broken-session
                        // recovery) — just ensure a clean slate so the next
                        // message starts a fresh remote session with local
                        // history replayed as one prompt (default behavior).
                        let _ = provider.reset().await;
                    }
                    (None, _) => {}
                }
            }
            Err(_) => {
                let remote_provider = self.state.focused().provider.clone();
                if let Some(provider) = remote_provider {
                    // Fetch off the event loop — a slow network here used to
                    // freeze the whole TUI until the response (or timeout).
                    let conversation = self.state.conversations.focused_id();
                    let sid = session_id.to_string();
                    let event_tx = self.event_tx.clone();
                    self.state.status_message = format!("Fetching remote session {session_id}...");
                    tokio::spawn(async move {
                        let result = provider
                            .fetch_remote_session_messages(&sid)
                            .await
                            .map_err(|e| e.to_string());
                        let _ = event_tx.send(AppEvent::SessionFetched {
                            conversation,
                            session_id: sid,
                            result,
                        });
                    });
                } else {
                    self.state
                        .focused_mut()
                        .messages
                        .push(ChatMessage::system(&format!(
                            "Session {session_id} not found locally"
                        )));
                }
            }
        }
    }

    /// Apply the result of a background aliveness check (started by
    /// `handle_load_session`) of a local session's linked remote DeepSeek
    /// session.
    pub(super) async fn apply_session_availability(
        &mut self,
        conversation: conversation::ConversationId,
        session: session::Session,
        remote_id: String,
        parent_message_id: Option<i64>,
        liveness: crate::provider::SessionLiveness,
    ) {
        use crate::provider::SessionLiveness;

        let Some(conv) = self.state.conversations.get(conversation) else {
            return;
        };
        // The user loaded a different session (or this one again) while the
        // check was in flight — the result no longer applies.
        if conv.session_id != session.id {
            return;
        }
        let provider = conv.provider.clone();

        if liveness == SessionLiveness::Alive {
            if let Some(provider) = provider {
                let _ = provider.adopt_session(&remote_id, parent_message_id).await;
            }
            return;
        }

        // Either way the next message starts a fresh remote thread with local
        // history replayed into it — that part never depended on knowing why.
        if let Some(provider) = provider {
            let _ = provider.reset().await;
        }

        match liveness {
            // The API answered about this session and refused it. Only now is
            // the stored link known to be worthless, so only now may it be
            // erased.
            SessionLiveness::Gone(_) => self.finalize_broken_session(conversation, session),
            // The check never happened (network, an expired token, a changed
            // wire format). Writing `broken` and wiping the provider ids here
            // would destroy a healthy link on the strength of an unrelated
            // failure — which is exactly what a dead endpoint once did to
            // every `/load` (see BUGS.md). Say so and keep the file intact.
            SessionLiveness::Unknown(reason) => {
                self.state.status_message =
                    format!("Could not check this session's remote link: {reason}");
                self.state
                    .focused_mut()
                    .messages
                    .push(ChatMessage::system(&format!(
                        "The remote link for this session could not be verified ({reason}). Your next message starts a fresh remote session with the full local history as context; the saved link on disk is left untouched."
                    )));
            }
            SessionLiveness::Alive => {}
        }
    }

    /// Flag a session's remote link as confirmed dead: persist `broken` +
    /// a cleared provider identity to disk, mirror it on the live
    /// `Conversation`, and notify the user. Shared by the "just discovered
    /// broken" path (`apply_session_availability`) — there's no "already
    /// known broken" path calling this because `handle_load_session` skips
    /// the network check entirely once a session has no remote id left to
    /// verify.
    fn finalize_broken_session(
        &mut self,
        conversation: conversation::ConversationId,
        mut session: session::Session,
    ) {
        session.broken = true;
        session.provider_session_id = None;
        session.provider_parent_message_id = None;
        if let Err(e) = session::save_local(&session, &self.config) {
            tracing::warn!("Failed to persist broken-session flag: {e}");
        }

        let Some(conv) = self.state.conversations.get_mut(conversation) else {
            return;
        };
        if conv.session_id != session.id {
            return;
        }
        conv.broken = true;
        conv.messages.push(ChatMessage::system(
            "This session's remote DeepSeek link is no longer reachable — a fresh remote \
            session will be created and your full local history sent as context with your \
            next message.",
        ));
    }

    /// Apply a remote-session fetch result delivered by `SessionFetched`.
    pub(super) async fn apply_fetched_session(
        &mut self,
        conversation: conversation::ConversationId,
        session_id: &str,
        result: Result<Vec<ChatMessage>, String>,
    ) {
        let messages = match result {
            Ok(m) if m.is_empty() => {
                if let Some(conv) = self.state.conversations.get_mut(conversation) {
                    conv.messages.push(ChatMessage::system(&format!(
                        "Remote session {session_id} has no messages"
                    )));
                }
                return;
            }
            Ok(m) => m,
            Err(e) => {
                if let Some(conv) = self.state.conversations.get_mut(conversation) {
                    conv.messages.push(ChatMessage::system(&format!(
                        "Session {session_id} not found locally and remote fetch failed: {e}"
                    )));
                }
                return;
            }
        };

        let provider = self
            .state
            .conversations
            .get(conversation)
            .and_then(|c| c.provider.clone());
        if self.state.conversations.get(conversation).is_none() {
            return;
        }
        // Поздние события оборванного хода не должны лечь в импорт.
        self.abort_turn_of(conversation);
        self.purge_interactions_for(conversation).await;
        let Some(conv) = self.state.conversations.get_mut(conversation) else {
            return;
        };
        conv.messages = messages;
        conv.deferred.clear();
        conv.session_id = session_id.to_string();
        // A freshly imported remote session has no known-broken history and
        // (see the save below) no locally-confirmed provider identity yet.
        conv.tag = None;
        conv.broken = false;
        conv.generation.active = false;
        let count = conv.messages.len();
        let title = session::derive_title(&conv.messages);
        let snapshot = conv.messages.clone();

        if conversation == self.state.conversations.focused_id() {
            self.state.scroll_offset = 0;
            self.state.input.buffer.clear();
            self.state.input.cursor = 0;
            self.state.input.selection_anchor = None;
            self.state.autocomplete = Default::default();
            self.state.restore_queued_to_input();
        }
        if let Some(provider) = provider {
            // Local session-state reset only — no network.
            let _ = provider.reset().await;
        }

        let now = session::timestamp_now();
        if let Err(e) = session::save_local(
            &session::Session {
                version: session::SESSION_VERSION,
                id: session_id.to_string(),
                created_at: now.clone(),
                updated_at: now,
                workspace_root: std::env::current_dir()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string(),
                model_type: self.config.provider.model.clone(),
                messages: snapshot,
                tag: None,
                title: None,
                // Not wired to resume yet: `fetch_remote_history` (the only
                // existing endpoint for this path) doesn't parse a message id
                // out of `chat/history`'s items, so there's no reliable
                // `parent_message_id` to adopt. Falls back to the default
                // fresh-session behavior (full local history replayed as one
                // prompt on the next message) — same as any other session
                // with no known provider identity.
                provider_session_id: None,
                provider_parent_message_id: None,
                broken: false,
                route_state: None,
            },
            &self.config,
        ) {
            tracing::warn!("Failed to save imported session: {e}");
        }
        self.state.status_message =
            format!("Imported remote session {session_id}: {title} ({count} msgs)");
    }

    /// Open the `/delete` picker. Local sessions seed the list synchronously
    /// (fast disk scan); the remote list arrives via `RemoteSessionsListed`
    /// from a spawned fetch so the event loop never waits on the network.
    pub(super) fn open_delete_sessions(
        &mut self,
        scope: events::SessionScope,
        session_id: Option<String>,
    ) {
        use events::{DeleteEntry, DeleteSessionsState, DeleteStage, RemoteListStatus};

        let provider = self.state.focused().provider.clone();

        // Direct-id form (`/delete <id>`): jump straight to confirmation.
        if let Some(id) = session_id {
            let entry = DeleteEntry {
                id: id.clone(),
                title: id.clone(),
                local: crate::session::local_exists(&id),
                // Unknown without a fetch — assume deletable remotely when a
                // provider exists; a "not found" upstream is reported softly.
                remote: provider.is_some(),
                updated_at: String::new(),
            };
            let mut st = DeleteSessionsState::new(
                vec![entry],
                scope,
                if provider.is_some() {
                    RemoteListStatus::Ready
                } else {
                    RemoteListStatus::NoProvider
                },
            );
            st.confirm_ids = vec![id];
            st.stage = DeleteStage::Confirming;
            self.state.modal = Some(Modal::DeleteSessions(st));
            return;
        }

        let entries: Vec<DeleteEntry> = crate::session::list_sessions()
            .unwrap_or_default()
            .into_iter()
            .map(|s| DeleteEntry {
                id: s.id,
                title: s.title,
                local: true,
                remote: false,
                updated_at: s.updated_at,
            })
            .collect();

        let remote_status = match &provider {
            Some(provider) => {
                let provider = Arc::clone(provider);
                let event_tx = self.event_tx.clone();
                tokio::spawn(async move {
                    let result = provider
                        .list_remote_sessions()
                        .await
                        .map_err(|e| e.to_string());
                    let _ = event_tx.send(AppEvent::RemoteSessionsListed { result });
                });
                RemoteListStatus::Loading
            }
            None => RemoteListStatus::NoProvider,
        };

        self.state.modal = Some(Modal::DeleteSessions(DeleteSessionsState::new(
            entries,
            scope,
            remote_status,
        )));
    }

    /// Perform a confirmed `/delete`. Local files are removed synchronously
    /// (fast fs ops); remote deletions run in a spawned batch that reports
    /// back via `SessionsDeleted`. The scope decides WHERE ids are deleted:
    /// `All` = both copies, `Local` = disk only, `Remote` = account only.
    pub(super) async fn execute_delete_sessions(
        &mut self,
        ids: Vec<String>,
        scope: events::SessionScope,
        entries: Vec<events::DeleteEntry>,
    ) {
        use events::SessionScope as Scope;

        let mut deleted = 0usize;
        let mut failed: Vec<String> = Vec::new();
        let mut remote_ids: Vec<String> = Vec::new();
        let mut touched_focused = false;

        for id in &ids {
            let entry = entries.iter().find(|e| &e.id == id);
            let (has_local, has_remote) =
                entry.map(|e| (e.local, e.remote)).unwrap_or((true, true));

            if matches!(scope, Scope::All | Scope::Local) && has_local {
                match crate::session::delete_local(id, &self.config) {
                    Ok(true) => deleted += 1,
                    Ok(false) => {}
                    Err(e) => failed.push(format!("{id} (local: {e})")),
                }
            }
            if matches!(scope, Scope::All | Scope::Remote) && has_remote {
                remote_ids.push(id.clone());
            }
            if self.state.focused().session_id == *id {
                touched_focused = true;
            }
        }

        // The focused chat's session was among the targets — reset the
        // provider's threading so the next message starts a clean session
        // instead of posting onto a deleted remote thread.
        if touched_focused && let Some(provider) = self.state.focused().provider.clone() {
            let _ = provider.reset().await;
        }

        if remote_ids.is_empty() {
            let _ = self
                .event_tx
                .send(AppEvent::SessionsDeleted { deleted, failed });
            return;
        }

        let provider = self.state.focused().provider.clone();
        let event_tx = self.event_tx.clone();
        tokio::spawn(async move {
            let mut deleted = deleted;
            let mut failed = failed;
            match provider {
                Some(provider) => {
                    for id in remote_ids {
                        match provider.delete_remote_session_by_id(&id).await {
                            Ok(()) => deleted += 1,
                            Err(e) => failed.push(format!("{id} (remote: {e})")),
                        }
                    }
                }
                None => failed.push("remote deletion unavailable: no provider".to_string()),
            }
            let _ = event_tx.send(AppEvent::SessionsDeleted { deleted, failed });
        });
    }

    pub(super) fn auto_save_session(&mut self) {
        let conv = self.state.focused();
        if conv.messages.is_empty() {
            return;
        }

        // A provider that currently reports an identity just completed a
        // turn successfully — that's live proof the remote link works again,
        // so a previously-broken conversation is un-flagged here rather than
        // staying permanently yellow after it's actually recovered.
        //
        // No identity is **not** the opposite claim: it means this turn never
        // established a session (it failed, or the provider was reset), and
        // `RemoteLink::Unknown` leaves whatever is on disk alone. Writing the
        // absence through erased the link of healthy sessions — one turn on
        // an expired token was enough.
        let remote = session::RemoteLink::from_identity(
            conv.provider.as_ref().and_then(|p| p.session_identity()),
        );
        let broken = if remote.is_established() {
            false
        } else {
            conv.broken
        };
        let meta = session::SessionMeta {
            tag: conv.tag.clone(),
            broken,
            remote,
            route: conv.provider.as_ref().and_then(|p| p.route_state()),
            // Заголовок модели переживает сохранение, которое о нём не знает.
            title: (!conv.title.trim().is_empty()).then(|| conv.title.clone()),
        };

        // Snapshot everything now and hand the write (plus the follow-up
        // semantic indexing on success) to the persist worker — the full
        // pretty-JSON rewrite grows with conversation length and used to
        // block the event loop at the end of every turn. FIFO ordering on
        // the worker guarantees a later turn's save lands after this one.
        self.persister
            .enqueue(super::persist::PersistJob::SaveSession {
                session_id: conv.session_id.clone(),
                created_at: session::timestamp_now(),
                messages: conv.messages.clone(),
                config: Box::new(self.config.clone()),
                workspace_path: self.state.workspace_path.clone(),
                meta: Box::new(meta),
            });
        self.state.focused_mut().broken = broken;
    }
}

impl App {
    /// `AppEvent::SessionsDeleted` — summarize the `/delete` outcome:
    /// failures are enumerated in the chat line, the status line stays short.
    pub(crate) fn on_sessions_deleted(&mut self, deleted: usize, failed: Vec<String>) {
        let mut message = format!(
            "🗑 Deleted {deleted} session cop{}",
            if deleted == 1 { "y" } else { "ies" }
        );
        if !failed.is_empty() {
            message.push_str(&format!(
                "; {} failed:\n  {}",
                failed.len(),
                failed.join("\n  ")
            ));
        }
        self.state.status_message = if failed.is_empty() {
            "Sessions deleted".to_string()
        } else {
            "Some session deletions failed".to_string()
        };
        self.state
            .focused_mut()
            .messages
            .push(ChatMessage::ui_system(&message));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::gateway::state::RouteState;
    use crate::gateway::testkit::{FakeBackend, TWO_ACCOUNTS, ask_with, rig};
    use crate::gateway::types::AccountId;
    use crate::provider::ToolCall;

    fn history() -> Vec<ChatMessage> {
        let mut assistant = ChatMessage::assistant("looking");
        assistant.tool_calls = vec![ToolCall {
            id: "call_1".into(),
            name: "read_file".into(),
            arguments: serde_json::json!({"path": "a.rs"}),
            provider_state: Some(serde_json::json!({"thoughtSignature": "sig"})),
        }];
        vec![
            ChatMessage::user("read it"),
            assistant,
            ChatMessage::tool("call_1", "contents"),
            ChatMessage::user("and now?"),
        ]
    }

    /// Файл сессии, написанный на аккаунте `origin` (без серверной ссылки, как у API-маршрута).
    fn save_from(origin: &str) -> String {
        let id = format!("gw-load-{origin}-{}", uuid::Uuid::new_v4().simple());
        let meta = session::SessionMeta {
            route: Some(RouteState {
                route: None,
                account: AccountId::parse(origin).unwrap(),
                model: format!("model-{origin}"),
            }),
            ..session::SessionMeta::default()
        };
        session::save_session(
            &id,
            "2026-01-01T00:00:00Z",
            &history(),
            &Config::default(),
            "/",
            &meta,
        )
        .expect("session saved");
        id
    }

    async fn test_app() -> App {
        let mut config = Config::default();
        config.semantic.enabled = false;
        config.update.auto = false;
        App::new(config).await.expect("the app starts")
    }

    /// `/load` целиком: фоновое чтение файла и применение его события.
    async fn load(app: &mut App, id: &str) {
        app.handle_load_session(id);
        loop {
            let event =
                tokio::time::timeout(std::time::Duration::from_secs(30), app.event_rx.recv())
                    .await
                    .expect("the session file is read")
                    .expect("the channel is open");
            if matches!(event, AppEvent::LocalSessionRead { .. }) {
                app.handle_event(event).await.unwrap();
                return;
            }
        }
    }

    fn forget(id: &str) {
        let _ = std::fs::remove_file(Config::sessions_dir().join(format!("{id}.json")));
    }

    /// Настоящий путь `/load`: подсказка о цели, затем `reset()` в ветке без серверной ссылки.
    /// На старом коде `reset` стирал подсказку, и второй аккаунт получал чужие id и подписи.
    #[tokio::test]
    async fn a_loaded_session_never_hands_foreign_calls_to_another_account() {
        let rig = rig(
            TWO_ACCOUNTS,
            vec![
                ("a", FakeBackend::new(vec![])),
                ("b", FakeBackend::new(vec![])),
            ],
        );
        let mut app = test_app().await;

        // История пришла с b, ход идёт на a: вызовы разворачиваются в текст.
        let from_b = save_from("b");
        let provider = rig.main();
        app.state.focused_mut().provider = Some(Arc::clone(&provider));
        load(&mut app, &from_b).await;
        let loaded = app.state.focused().messages.clone();
        assert_eq!(loaded.len(), 4, "the saved history came back");
        ask_with(&provider, loaded).await.0.unwrap();
        let seen = rig.fakes["a"].last_messages();
        forget(&from_b);
        assert!(seen[1].tool_calls.is_empty(), "no foreign ids reach a");
        assert!(seen[1].content.contains("<tool_use><name>read_file</name>"));
        assert_eq!(seen[2].content, "contents", "the result is not orphaned");

        // Обратная сторона: история с самого a остаётся родной.
        let from_a = save_from("a");
        let own = rig.main();
        app.state.focused_mut().provider = Some(Arc::clone(&own));
        load(&mut app, &from_a).await;
        let loaded = app.state.focused().messages.clone();
        ask_with(&own, loaded).await.0.unwrap();
        let seen = rig.fakes["a"].last_messages();
        forget(&from_a);
        assert_eq!(
            seen[1].tool_calls.len(),
            1,
            "a gets its own calls back untouched"
        );
    }
}
