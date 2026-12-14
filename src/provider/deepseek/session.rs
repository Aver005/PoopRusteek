//! Server-side chat session lifecycle: creating a DeepSeek chat session,
//! reusing/resetting it across turns, and tracking the thread's
//! `parent_message_id` so replies stay attached to the right branch.

use super::DeepseekProvider;
use crate::debug_log;
use crate::error::{AppError, AppResult};
use crate::provider::prompt::{FileChanges, SystemDelivery};
use serde_json::{Value, json};

const CREATE_SESSION_URL: &str = "https://chat.deepseek.com/api/v0/chat_session/create";

#[derive(Debug)]
pub(super) struct SessionState {
    pub(super) session_id: Option<String>,
    pub(super) parent_message_id: Option<i64>,
    pub(super) system_sent_for_session: bool,
    /// Budget tokens this server-side session has been fed since it was
    /// minted. `None` = the session came from elsewhere (`adopt_session`), so
    /// what the server still holds is unknown.
    pub(super) session_tokens: Option<u32>,
    /// Системный промпт, который держит сервер. `None` у подхваченной сессии:
    /// какой он там, неизвестно, поэтому первая отправка досылает текущий.
    pub(super) held_system_prompt: Option<String>,
    /// Промпт отправки, ещё не подтверждённой сервером.
    pub(super) pending_system_prompt: Option<String>,
}

impl Default for SessionState {
    /// No session yet means nothing has been sent yet — zero, not unknown.
    /// Every reset path goes through here, which is what keeps the counter
    /// honest across `reset()`, `discard_remote_session()` and `fork()`.
    fn default() -> Self {
        Self {
            session_id: None,
            parent_message_id: None,
            system_sent_for_session: false,
            session_tokens: Some(0),
            held_system_prompt: None,
            pending_system_prompt: None,
        }
    }
}

impl SessionState {
    /// Как доставить `system_prompt` в эту отправку. Он же запоминается
    /// ожидающим: сервер держит его, только когда примет сообщение.
    pub(super) fn plan_system_delivery(&mut self, system_prompt: &str) -> SystemDelivery {
        let delivery = if !self.system_sent_for_session {
            SystemDelivery::Fresh
        } else if self.held_system_prompt.as_deref() == Some(system_prompt) {
            SystemDelivery::Held
        } else {
            SystemDelivery::Changed(FileChanges::between(
                self.held_system_prompt.as_deref(),
                system_prompt,
            ))
        };
        self.pending_system_prompt = Some(system_prompt.to_string());
        delivery
    }
}

#[derive(Debug, Clone)]
pub(super) struct RetryPoint {
    session_id: String,
    parent_message_id: Option<i64>,
    system_sent_for_session: bool,
    held_system_prompt: Option<String>,
    pending_system_prompt: Option<String>,
}

#[derive(Debug, Clone)]
pub(super) struct SessionSnapshot {
    pub(super) session_id: String,
    pub(super) parent_message_id: Option<i64>,
    pub(super) system_sent_for_session: bool,
}

impl DeepseekProvider {
    pub(super) async fn create_session(&self) -> AppResult<String> {
        let body = json!({ "character_id": Value::Null });
        let headers = self.auth_headers()?;
        let response = self
            .send_json_request(
                "session.create.request",
                CREATE_SESSION_URL,
                &headers,
                &body,
                // Повтор после 5xx оставлял в аккаунте лишние пустые чаты.
                super::http::Resend::ConnectOnly,
            )
            .await?;

        let status = response.status();
        if !status.is_success() {
            return Err(Self::read_error_response(
                "session.create.request",
                response,
                "Session creation failed",
            )
            .await);
        }

        let payload: Value = Self::read_json(
            "session.create.request",
            response,
            "Session creation failed",
        )
        .await?;
        debug_log::log_json("session.create.response", &payload);
        // Форма зависит от версии клиента: `2.5.0` вкладывает сессию в
        // `chat_session`, старые версии кладут её прямо в `biz_data`.
        let biz_data = &payload["data"]["biz_data"];
        let session_id = biz_data["chat_session"]["id"]
            .as_str()
            .or_else(|| biz_data["id"].as_str())
            .map(|id| id.to_string())
            .ok_or_else(|| AppError::Provider(session_create_error(&payload)))?;
        debug_log::log("session.create.success", format!("session_id={session_id}"));
        Ok(session_id)
    }

    pub(super) async fn ensure_session(&self, should_reset: bool) -> AppResult<SessionSnapshot> {
        {
            let state = self.session()?;

            if !should_reset && let Some(session_id) = &state.session_id {
                return Ok(SessionSnapshot {
                    session_id: session_id.clone(),
                    parent_message_id: state.parent_message_id,
                    system_sent_for_session: state.system_sent_for_session,
                });
            }
        }

        let session_id = self.create_session().await?;
        let mut state = self.session()?;
        state.session_id = Some(session_id.clone());
        state.parent_message_id = None;
        state.system_sent_for_session = false;
        state.held_system_prompt = None;
        // The server just forgot everything; so does the meter.
        state.session_tokens = Some(0);
        debug_log::log(
            "session.ensure",
            format!("initialized fresh session_id={session_id}, reset={should_reset}"),
        );

        Ok(SessionSnapshot {
            session_id,
            parent_message_id: None,
            system_sent_for_session: false,
        })
    }

    /// Add what was actually put on the wire to the current session's tally.
    /// A session whose size is unknown stays unknown — adding to a guess would
    /// invent a number the caller then trusts.
    pub(super) fn add_session_tokens(&self, tokens: u32) {
        if tokens == 0 {
            return;
        }
        if let Ok(mut state) = self.session_state.lock()
            && let Some(total) = state.session_tokens.as_mut()
        {
            *total = total.saturating_add(tokens);
        }
    }

    /// What this instance's live session has accumulated, in budget tokens.
    pub(super) fn session_tokens_used(&self) -> Option<u32> {
        self.session_state.lock().ok()?.session_tokens
    }

    /// Ветка до ответа: повтор после лимита должен уйти отсюда же.
    pub(super) fn retry_point(&self, session_id: &str) -> AppResult<RetryPoint> {
        let state = self.session()?;
        Ok(RetryPoint {
            session_id: session_id.to_string(),
            parent_message_id: state.parent_message_id,
            system_sent_for_session: state.system_sent_for_session,
            held_system_prompt: state.held_system_prompt.clone(),
            pending_system_prompt: state.pending_system_prompt.clone(),
        })
    }

    /// Поток успел отметить id отклонённого ответа родителем, а промпт — доставленным.
    /// Повтор с такой отметкой DeepSeek отвергает: `invalid message id (biz_code 26)`.
    pub(super) fn rewind_to(&self, point: &RetryPoint) -> AppResult<()> {
        let mut state = self.session()?;
        if state.session_id.as_deref() == Some(point.session_id.as_str()) {
            state.parent_message_id = point.parent_message_id;
            state.system_sent_for_session = point.system_sent_for_session;
            state.held_system_prompt = point.held_system_prompt.clone();
            state.pending_system_prompt = point.pending_system_prompt.clone();
        }
        Ok(())
    }

    pub(super) fn mark_session_after_success(
        &self,
        session_id: &str,
        parent_message_id: Option<i64>,
    ) -> AppResult<()> {
        let mut state = self.session()?;

        if state.session_id.as_deref() == Some(session_id) {
            state.system_sent_for_session = true;
            if let Some(sent) = state.pending_system_prompt.take() {
                state.held_system_prompt = Some(sent);
            }
            if parent_message_id.is_some() {
                state.parent_message_id = parent_message_id;
            }
        }

        Ok(())
    }
}

/// Причина отказа из конверта ответа, а не следствие.
///
/// DeepSeek отвечает HTTP 200 и кладёт ошибку внутрь тела (`code`/`msg`),
/// поэтому проверка статуса её пропускает. Без этого протухший токен
/// выглядел как «missing chat_session.id» — симптом вместо причины.
fn session_create_error(payload: &Value) -> String {
    let message = payload["msg"].as_str().unwrap_or_default().trim();
    match (payload["code"].as_i64(), message) {
        (Some(code), msg) if !msg.is_empty() => super::client::with_hint(
            format!("DeepSeek refused the session: {msg} (code {code})"),
            Some(code),
        ),
        (_, msg) if !msg.is_empty() => format!("DeepSeek refused the session: {msg}"),
        _ => "Invalid session payload: missing chat_session.id".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_expired_token_reports_the_reason_the_server_gave() {
        let payload = json!({
            "code": 40003,
            "msg": "Authorization Failed (invalid token)",
            "data": null
        });
        let message = session_create_error(&payload);
        assert!(
            message.contains("Authorization Failed (invalid token)"),
            "{message}"
        );
        assert!(message.contains("40003"), "{message}");
    }

    /// Ровно ответ со скрина друга: сырой код заменён объяснением, что делать.
    #[test]
    fn a_too_old_client_is_told_how_to_recover() {
        let payload = json!({
            "code": 40005,
            "msg": "CLIENT_VERSION_TOO_LOW",
            "data": { "alt_app": { "ios_app_id": null, "android_app_link": null } }
        });
        let message = session_create_error(&payload);
        assert!(
            message.contains("CLIENT_VERSION_TOO_LOW (code 40005)"),
            "{message}"
        );
        assert!(message.contains("client_version"), "{message}");
    }

    #[test]
    fn a_payload_without_a_message_keeps_the_structural_error() {
        let payload = json!({ "data": { "biz_data": {} } });
        assert_eq!(
            session_create_error(&payload),
            "Invalid session payload: missing chat_session.id"
        );
    }

    #[test]
    fn a_message_without_a_code_is_still_reported() {
        let payload = json!({ "msg": "service unavailable" });
        assert_eq!(
            session_create_error(&payload),
            "DeepSeek refused the session: service unavailable"
        );
    }
}
