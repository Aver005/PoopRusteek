//! Request-body construction for the DeepSeek completion endpoint, and the
//! SSE event parsing helpers that turn one `data: ...` line into an optional
//! text chunk plus an optional `parent_message_id` update.

use super::DeepseekProvider;
use super::http::Resend;

/// Сколько ждать решения PoW. Обычно это десятки миллисекунд.
const POW_SOLVE_LIMIT: std::time::Duration = std::time::Duration::from_secs(60);
use super::http::{ApiRefusal, api_refusal};
use crate::debug_log;
use crate::error::{AppError, AppResult};
use crate::provider::failure::{FailureClass, ProviderFailure};
use crate::provider::prompt;
use crate::provider::{ChatMessage, CompletionRequest, Role};
use reqwest::{Response, header::HeaderValue};
use serde_json::{Value, json};

const CREATE_POW_URL: &str = "https://chat.deepseek.com/api/v0/chat/create_pow_challenge";
const COMPLETION_URL: &str = "https://chat.deepseek.com/api/v0/chat/completion";
/// Кнопка «Продолжить» веб-чата: сервер дописывает свой оборванный ответ.
/// Запрос снят с живого клиента 2026-09-29: без PoW, тело — ниже.
const CONTINUE_URL: &str = "https://chat.deepseek.com/api/v0/chat/continue";
/// История одной сессии. `chat/history` (POST) снесли: CloudFront отдаёт на
/// него оболочку сайта с 200 OK, а не 404, — живая замена рядом и берёт
/// сессию параметром запроса.
const SESSION_HISTORY_URL: &str = "https://chat.deepseek.com/api/v0/chat/history_messages";
const ORIGIN: &str = "https://chat.deepseek.com";

/// Путь, на который выписывается PoW: подпись задачи включает его, и решение
/// для `chat/completion` сервер на `file/upload_file` не примет.
pub(super) fn pow_target_path(url: &str) -> &str {
    url.strip_prefix(ORIGIN).unwrap_or(url)
}

const COMPLETION_REFUSED: &str = "Chat completion refused";

pub(super) fn completion_refused(message: &str) -> AppError {
    AppError::Provider(format!("{COMPLETION_REFUSED}: {message}"))
}

/// Конверт отказа, пришедший строкой потока: без `data:`, целиком JSON.
pub(super) fn refusal_in_line(line: &str) -> Option<AppError> {
    let trimmed = line.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let payload: Value = serde_json::from_str(trimmed).ok()?;
    completion_refusal(&payload)
}

/// Отказ ответа из конверта. Мьют — отказ аккаунта, а не запроса: шлюз уводит
/// следующие запросы на другой аккаунт, а не повторяет на этом.
fn completion_refusal(payload: &Value) -> Option<AppError> {
    let refusal = api_refusal(payload)?;
    let muted = matches!(refusal, ApiRefusal::Business(_))
        && payload["data"]["biz_code"].as_i64() == Some(super::client::MUTED);
    if !muted {
        return Some(completion_refused(refusal.message()));
    }
    Some(AppError::Upstream(Box::new(ProviderFailure {
        class: FailureClass::AccountBlocked,
        status: None,
        message: format!(
            "{COMPLETION_REFUSED}: {} — {}",
            refusal.message(),
            super::client::MUTED_HINT
        ),
        limits: None,
    })))
}

/// Тело `chat/completion` с ключами в порядке сайта (веб 2.10.2, снято 2026-12-16).
#[derive(Debug, serde::Serialize)]
pub(super) struct CompletionBody<'a> {
    chat_session_id: &'a str,
    parent_message_id: Option<i64>,
    model_type: Option<&'static str>,
    pub(super) prompt: String,
    ref_file_ids: &'a [String],
    thinking_enabled: bool,
    search_enabled: bool,
    action: Option<&'static str>,
    preempt: bool,
    /// Отпечаток Shumei считает только JS сайта; не дождавшись его, сайт шлёт `null`.
    shumei_device_id: Option<&'static str>,
}

/// Пути вложений по порядку, без повторов: один файл дважды — одна загрузка.
fn attachment_paths(messages: &[ChatMessage]) -> Vec<String> {
    let mut paths: Vec<String> = Vec::new();
    for path in messages.iter().flat_map(|m| &m.attachments) {
        if !paths.contains(path) {
            paths.push(path.clone());
        }
    }
    paths
}

pub(super) enum PathSegment<'a> {
    Key(&'a str),
    Index(usize),
}

impl DeepseekProvider {
    /// Обычные заголовки плюс решённый PoW для запроса на `url`.
    pub(super) async fn pow_headers(&self, url: &str) -> AppResult<reqwest::header::HeaderMap> {
        let mut headers = self.auth_headers()?;
        self.hif.insert(&self.client, &mut headers).await;
        let pow_b64 = self.solve_pow_challenge(pow_target_path(url)).await?;
        headers.insert(
            "x-ds-pow-response",
            HeaderValue::from_str(&pow_b64).map_err(|e| AppError::Provider(e.to_string()))?,
        );
        Ok(headers)
    }

    async fn solve_pow_challenge(&self, target_path: &str) -> AppResult<String> {
        let body = json!({ "target_path": target_path });
        let headers = self.auth_headers()?;
        let response = self
            .send_json_request(
                "pow.challenge.request",
                CREATE_POW_URL,
                &headers,
                &body,
                Resend::Safe,
            )
            .await?;

        let status = response.status();
        if !status.is_success() {
            return Err(Self::read_error_response(
                "pow.challenge.request",
                response,
                "PoW challenge HTTP",
            )
            .await);
        }

        let raw_text = response.text().await.map_err(|error| {
            debug_log::log(
                "pow.challenge.read_body",
                format!("failed to read challenge response body: {error}"),
            );
            AppError::Http(error)
        })?;
        debug_log::log(
            "pow.challenge.raw_body",
            format!("len={} body={}", raw_text.len(), raw_text),
        );
        let parse_error = |error: serde_json::Error| {
            debug_log::log(
                "pow.challenge.parse",
                format!("failed to parse challenge response json: {error}; raw={raw_text}"),
            );
            AppError::Json(error)
        };
        let payload: Value = serde_json::from_str(&raw_text).map_err(parse_error)?;
        // Отказ приходит с 200 OK и без `biz_data` — без этой проверки вместо
        // причины (например, 40005) пользователь видел «missing field biz_data».
        if let Some(refusal) = api_refusal(&payload) {
            return Err(AppError::Provider(format!(
                "PoW challenge refused: {}",
                refusal.message()
            )));
        }
        let raw: super::pow::PowChallengeResponse =
            serde_json::from_value(payload).map_err(parse_error)?;
        debug_log::log_json("pow.challenge.response", &raw);
        let challenge = raw.data.biz_data.challenge;
        // The solve is a synchronous CPU-bound wasm hash loop (tens to
        // hundreds of ms) — run it on the blocking pool so it can't stall
        // the async workers that drive the UI and other conversations.
        // Срок: сложность назначает сервер, а поток решения не отменить.
        let solve = tokio::task::spawn_blocking(move || super::pow::solve_pow(&challenge));
        let solution = tokio::time::timeout(POW_SOLVE_LIMIT, solve)
            .await
            .map_err(|_| {
                AppError::Provider(format!(
                    "the PoW challenge was not solved within {}s",
                    POW_SOLVE_LIMIT.as_secs()
                ))
            })?
            .map_err(|e| AppError::Provider(crate::util::join_error_text("the PoW solver", &e)))?
            .ok_or_else(|| AppError::Provider("Failed to solve PoW challenge".to_string()))?;
        debug_log::log_json("pow.challenge.solution", &solution);
        super::pow::encode_solution(&solution)
    }

    /// Попросить сервер дописать оборванный ответ `message_id`. Отвечает тем же
    /// потоком, что и completion, но начинает его снимком всего ответа.
    pub(super) async fn send_continue(
        &self,
        session_id: &str,
        message_id: i64,
    ) -> AppResult<Response> {
        let mut headers = self.auth_headers()?;
        super::client::insert_session_referer(&mut headers, session_id);
        let body = json!({
            "chat_session_id": session_id,
            "message_id": message_id,
            "fallback_to_resume": true,
        });
        let response = self
            .send_json_request(
                "completion.continue",
                CONTINUE_URL,
                &headers,
                &body,
                Resend::ConnectOnly,
            )
            .await?;
        if !response.status().is_success() {
            return Err(Self::read_error_response(
                "completion.continue",
                response,
                "Continue failed",
            )
            .await);
        }
        if super::http::is_json_response(&response) {
            return Err(Self::read_completion_refusal(response).await);
        }
        Ok(response)
    }

    pub(super) async fn read_completion_refusal(response: Response) -> AppError {
        match Self::read_json::<Value>("completion.request", response, COMPLETION_REFUSED).await {
            Ok(payload) => completion_refusal(&payload).unwrap_or_else(|| {
                completion_refused("the endpoint answered JSON instead of an event stream")
            }),
            Err(error) => error,
        }
    }

    pub(super) fn build_body<'a>(
        &self,
        request: &CompletionRequest,
        prompt: String,
        session: &'a super::session::SessionSnapshot,
        ref_file_ids: &'a [String],
    ) -> CompletionBody<'a> {
        let mode = super::mode::DeepseekMode::from_model(&request.model);
        CompletionBody {
            chat_session_id: &session.session_id,
            parent_message_id: session.parent_message_id,
            model_type: mode.wire_model_type(session.parent_message_id),
            prompt,
            ref_file_ids,
            thinking_enabled: mode.thinking,
            search_enabled: mode.search,
            action: None,
            preempt: false,
            shumei_device_id: None,
        }
    }

    pub(super) async fn send_request(
        &self,
        request: &CompletionRequest,
    ) -> AppResult<(Response, String)> {
        let (system_prompt, mut non_system_messages) =
            prompt::split_system_prompt(&request.messages);
        let should_reset = {
            let state = self.session()?;
            state.system_sent_for_session
                && prompt::is_first_conversational_send(&non_system_messages)
        };

        let session = self.ensure_session(should_reset).await?;
        let delivery = self.session()?.plan_system_delivery(&system_prompt);
        let delivery_trace = format!("{delivery:?}");
        let attached = self
            .attach_files(&attachment_paths(prompt::tail(&non_system_messages)))
            .await;
        if let Some(note) = attached.failure_note() {
            non_system_messages.push(ChatMessage::system(&note));
        }
        let files = attached.ready;
        let ref_file_ids: Vec<String> = files.iter().map(|f| f.id.clone()).collect();
        let prompt = prompt::build_prompt(&non_system_messages, &system_prompt, delivery);
        // Counted from the prompt that is really sent — for a continuing
        // session that is only the tail, not the whole local history. Файлы
        // сервер считает сам, и они ложатся в тот же контекст.
        let prompt_tokens = crate::context::budget_tokens(&prompt).saturating_add(
            crate::context::budget_tokens_for_counted(files.iter().map(|f| f.tokens).sum()),
        );
        let body = self.build_body(request, prompt, &session, &ref_file_ids);
        debug_log::log_json(
            "completion.context",
            &json!({
                "request_model": request.model,
                "provider_model": self.model,
                "temperature": request.temperature,
                "max_tokens": request.max_tokens,
                "message_count": request.messages.len(),
                "session_id": session.session_id,
                "parent_message_id": session.parent_message_id,
                "system_sent_for_session": session.system_sent_for_session,
                "system_delivery": delivery_trace,
                "ref_file_ids": ref_file_ids,
                "should_reset": should_reset,
                "prompt_preview": body.prompt,
            }),
        );
        let mut headers = self.pow_headers(COMPLETION_URL).await?;
        super::client::insert_session_referer(&mut headers, &session.session_id);

        let response = self
            .send_json_request(
                "completion.request",
                COMPLETION_URL,
                &headers,
                &body,
                Resend::ConnectOnly,
            )
            .await?;

        let status = response.status();
        if !status.is_success() {
            return Err(Self::read_error_response(
                "completion.request",
                response,
                "Chat completion failed",
            )
            .await);
        }
        // Отказ приходит с 200 OK и JSON вместо потока. Поток такую строку
        // пропускает как незнакомую, и ход кончался пустым «успехом».
        if super::http::is_json_response(&response) {
            return Err(Self::read_completion_refusal(response).await);
        }
        // Страница WAF/капчи с 200 OK читалась бы как пустой ответ модели — и
        // ещё два PoW+POST впустую.
        if super::http::is_html_response(&response) {
            return Err(Self::read_error_response(
                "completion.request",
                response,
                "Chat completion was blocked",
            )
            .await);
        }
        self.add_session_tokens(prompt_tokens);

        Ok((response, session.session_id))
    }

    /// `data.biz_data` ответа истории. Отдельно от разбора реплик, потому что
    /// проверке живости сами реплики не нужны — ей важно лишь, что именно
    /// API ответил про **эту** сессию.
    pub(super) async fn fetch_remote_history_biz(
        &self,
        session_id: &str,
    ) -> Result<Value, HistoryError> {
        let url = reqwest::Url::parse_with_params(
            SESSION_HISTORY_URL,
            &[("chat_session_id", session_id)],
        )
        .map_err(|error| {
            HistoryError::Unusable(AppError::Provider(format!(
                "bad session id {session_id}: {error}"
            )))
        })?;
        let mut headers = self.auth_headers().map_err(HistoryError::Unusable)?;
        super::client::insert_session_referer(&mut headers, session_id);
        let response = self
            .send_get_request("session.history.request", url.as_str(), &headers)
            .await
            .map_err(HistoryError::Unusable)?;
        if !response.status().is_success() {
            return Err(HistoryError::Unusable(
                Self::read_error_response(
                    "session.history.request",
                    response,
                    "Session history failed",
                )
                .await,
            ));
        }
        let payload: Value = Self::read_json(
            "session.history.request",
            response,
            "Session history failed",
        )
        .await
        .map_err(HistoryError::Unusable)?;
        // Отказ приезжает с HTTP 200 внутри конверта, и он двух видов.
        // Деловой («invalid chat session id») — ответ про саму сессию;
        // внешний (протухший токен, лимит) про неё не говорит ничего.
        match api_refusal(&payload) {
            Some(ApiRefusal::Business(message)) => Err(HistoryError::SessionRefused(message)),
            Some(ApiRefusal::Transport(message)) => Err(HistoryError::Unusable(
                AppError::Provider(format!("Session history failed: {message}")),
            )),
            None => Ok(payload["data"]["biz_data"].clone()),
        }
    }

    pub(super) async fn fetch_remote_history(
        &self,
        session_id: &str,
    ) -> AppResult<Vec<ChatMessage>> {
        let biz_data = self.fetch_remote_history_biz(session_id).await?;
        Ok(history_messages(&biz_data))
    }
}

/// Почему история не пришла. Виды разделены, потому что решения по ним
/// разные: «API сказал, что такой сессии нет» вправе стереть связь с
/// серверным тредом, «дотянуться не удалось» — не вправе.
#[derive(Debug)]
pub(super) enum HistoryError {
    /// Конверт отказал деловым кодом: сессии нет, или она не наша.
    SessionRefused(String),
    /// Сеть, не-2xx, HTML вместо JSON, протухший токен — состояние сессии
    /// осталось неизвестным.
    Unusable(AppError),
}

impl From<HistoryError> for AppError {
    fn from(error: HistoryError) -> Self {
        match error {
            HistoryError::SessionRefused(message) => {
                AppError::Provider(format!("Session history failed: {message}"))
            }
            HistoryError::Unusable(error) => error,
        }
    }
}

/// Реплики из `biz_data`. Имя массива у эндпоинта своё (`chat_messages`), но
/// опираться на одно имя дорого: прошлый разбор молча отдавал пустую историю,
/// когда endpoint сменили. Поэтому берётся первый непустой массив из
/// известных, а промах записывается в журнал вместе с ключами ответа.
fn history_messages(biz_data: &Value) -> Vec<ChatMessage> {
    const KEYS: [&str; 3] = ["chat_messages", "messages", "items"];
    let items = KEYS
        .iter()
        .find_map(|key| biz_data[key].as_array())
        .cloned()
        .unwrap_or_default();
    if items.is_empty() {
        debug_log::log(
            "session.history.request",
            format!(
                "no known message array in the response; biz_data keys: {}",
                biz_data
                    .as_object()
                    .map(|map| map.keys().cloned().collect::<Vec<_>>().join(", "))
                    .unwrap_or_else(|| "not an object".to_string())
            ),
        );
    }

    let mut messages = Vec::new();
    for item in &items {
        let role = match item["role"].as_str().unwrap_or_default() {
            "USER" | "user" => Role::User,
            "ASSISTANT" | "assistant" => Role::Assistant,
            _ => continue,
        };
        messages.push(ChatMessage {
            // Метки времени в этом ответе нет — оставляем пустой.
            created_at: String::new(),
            ..ChatMessage::new(role, &message_text(item))
        });
    }
    messages
}

/// Текст реплики: строковый `content`, а если его нет — склейка фрагментов
/// (`fragments[].content`), которыми отвечает нынешний эндпоинт. Рассуждения
/// (`THINK`) — не реплика.
fn message_text(item: &Value) -> String {
    if let Some(text) = item["content"].as_str() {
        return text.to_string();
    }
    let Some(fragments) = item["fragments"].as_array() else {
        return String::new();
    };
    fragments
        .iter()
        .filter(|fragment| fragment["type"].as_str() != Some("THINK"))
        .filter_map(|fragment| {
            fragment["content"]
                .as_str()
                .or_else(|| fragment["text"].as_str())
        })
        .collect::<Vec<_>>()
        .join("")
}

pub(super) fn get_value_by_path<'a>(
    value: &'a Value,
    path: &[PathSegment<'_>],
) -> Option<&'a Value> {
    let mut current = value;
    for segment in path {
        current = match segment {
            PathSegment::Key(key) => current.get(*key)?,
            PathSegment::Index(index) => current.get(*index)?,
        };
    }
    Some(current)
}

fn to_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        Value::Array(items) => items.iter().map(to_text).collect::<Vec<_>>().join(""),
        Value::Object(_) => {
            let from_text = value.get("text").map(to_text).unwrap_or_default();
            if !from_text.is_empty() {
                return from_text;
            }
            value.get("content").map(to_text).unwrap_or_default()
        }
        _ => String::new(),
    }
}

fn extract_response_fragments_content(response_node: &Value) -> String {
    let Some(fragments) = response_node.get("fragments").and_then(Value::as_array) else {
        return String::new();
    };

    fragments
        .iter()
        .filter_map(|fragment| fragment.get("content").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("")
}

pub(super) fn extract_text_from_event(event: &Value) -> String {
    if let Some(object) = event.as_object()
        && let Some(event_v) = object.get("v")
    {
        let patch_path = object.get("p").and_then(Value::as_str);
        let operation = object.get("o").and_then(Value::as_str);

        if let Some(text) = event_v.as_str() {
            if text == "FINISHED" {
                return String::new();
            }
            if let Some(path) = patch_path
                && !path.contains("/content")
            {
                return String::new();
            }
            if let Some(op) = operation
                && op != "APPEND"
                && op != "SET"
            {
                return String::new();
            }
            return text.to_string();
        }

        if event_v.is_object() {
            let from_response =
                extract_response_fragments_content(event_v.get("response").unwrap_or(&Value::Null));
            if !from_response.is_empty() {
                return from_response;
            }
        }
    }

    let paths = [
        [
            PathSegment::Key("choices"),
            PathSegment::Index(0),
            PathSegment::Key("delta"),
            PathSegment::Key("content"),
        ]
        .as_slice(),
        [
            PathSegment::Key("choices"),
            PathSegment::Index(0),
            PathSegment::Key("delta"),
            PathSegment::Key("reasoning_content"),
        ]
        .as_slice(),
        [
            PathSegment::Key("choices"),
            PathSegment::Index(0),
            PathSegment::Key("message"),
            PathSegment::Key("content"),
        ]
        .as_slice(),
        [
            PathSegment::Key("choices"),
            PathSegment::Index(0),
            PathSegment::Key("text"),
        ]
        .as_slice(),
        [
            PathSegment::Key("data"),
            PathSegment::Key("choices"),
            PathSegment::Index(0),
            PathSegment::Key("delta"),
            PathSegment::Key("content"),
        ]
        .as_slice(),
        [
            PathSegment::Key("data"),
            PathSegment::Key("choices"),
            PathSegment::Index(0),
            PathSegment::Key("message"),
            PathSegment::Key("content"),
        ]
        .as_slice(),
        [
            PathSegment::Key("data"),
            PathSegment::Key("message"),
            PathSegment::Key("content"),
        ]
        .as_slice(),
        [PathSegment::Key("delta"), PathSegment::Key("content")].as_slice(),
        [PathSegment::Key("message"), PathSegment::Key("content")].as_slice(),
    ];

    for path in paths {
        if let Some(value) = get_value_by_path(event, path) {
            let text = to_text(value);
            if !text.is_empty() {
                return text;
            }
        }
    }

    String::new()
}

pub(super) fn normalize_event_payload(payload: Value) -> Value {
    let mut current = payload;

    for _ in 0..3 {
        let Some(text) = current.as_str() else {
            return current;
        };

        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Value::String(String::new());
        }

        let may_be_json = (trimmed.starts_with('{') && trimmed.ends_with('}'))
            || (trimmed.starts_with('[') && trimmed.ends_with(']'))
            || (trimmed.starts_with('"') && trimmed.ends_with('"'));
        if !may_be_json {
            return Value::String(trimmed.to_string());
        }

        match serde_json::from_str::<Value>(trimmed) {
            Ok(parsed) => current = parsed,
            Err(_) => return Value::String(trimmed.to_string()),
        }
    }

    current
}

pub(super) fn extract_parent_message_id(event: &Value) -> Option<i64> {
    let paths = [
        [PathSegment::Key("response_message_id")].as_slice(),
        [PathSegment::Key("parent_message_id")].as_slice(),
        [PathSegment::Key("message_id")].as_slice(),
        [PathSegment::Key("id")].as_slice(),
        [
            PathSegment::Key("v"),
            PathSegment::Key("response"),
            PathSegment::Key("message_id"),
        ]
        .as_slice(),
        [
            PathSegment::Key("v"),
            PathSegment::Key("response"),
            PathSegment::Key("parent_id"),
        ]
        .as_slice(),
        [
            PathSegment::Key("data"),
            PathSegment::Key("parent_message_id"),
        ]
        .as_slice(),
        [PathSegment::Key("data"), PathSegment::Key("message_id")].as_slice(),
        [
            PathSegment::Key("choices"),
            PathSegment::Index(0),
            PathSegment::Key("message"),
            PathSegment::Key("id"),
        ]
        .as_slice(),
        [
            PathSegment::Key("choices"),
            PathSegment::Index(0),
            PathSegment::Key("message_id"),
        ]
        .as_slice(),
    ];

    for path in paths {
        if let Some(value) = get_value_by_path(event, path) {
            if let Some(number) = value.as_i64() {
                return Some(number);
            }
            if let Some(text) = value.as_str()
                && let Ok(parsed) = text.parse::<i64>()
            {
                return Some(parsed);
            }
        }
    }

    None
}

/// Фрагмент ответа веба: рассуждение (`THINK`) или всё остальное.
pub(super) struct Fragment {
    pub think: bool,
    pub content: String,
}

/// Новые фрагменты: снимок ответа (`v.response.fragments`) или дописанные
/// (`p: response/fragments`, `v: [...]`). Второе раньше не разбиралось вовсе,
/// и первый кусок нового фрагмента терялся.
fn new_fragments(event: &Value) -> Option<Vec<Fragment>> {
    let object = event.as_object()?;
    let value = object.get("v")?;
    let list = match object.get("p").and_then(Value::as_str) {
        Some("response/fragments") => value.as_array()?,
        None => value.get("response")?.get("fragments")?.as_array()?,
        Some(_) => return None,
    };
    Some(
        list.iter()
            .map(|fragment| Fragment {
                think: fragment.get("type").and_then(Value::as_str) == Some("THINK"),
                content: fragment
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            })
            .collect(),
    )
}

/// Рассуждения веба уходят в `<thinking>`, чтобы разбор не исполнил набросок
/// вызова. Копятся до первого фрагмента ответа: не дождались — это ответ.
#[derive(Default)]
pub(super) struct ThinkRouter {
    thinking: bool,
    held: String,
    /// Рассуждение переросло потолок: дальше оно не копится.
    clipped: bool,
}

/// Потолок накопленного рассуждения — тот же, что у всего потока хода.
const MAX_HELD_BYTES: usize = crate::agent::stream::MAX_STREAM_BYTES;

impl ThinkRouter {
    /// Текст события для вызывающего; пустой, пока копится рассуждение.
    pub(super) fn route(&mut self, event: &StreamEvent) -> String {
        let mut out = String::new();
        for fragment in &event.fragments {
            if fragment.think {
                self.thinking = true;
                self.hold(&fragment.content);
            } else {
                self.release(&mut out);
                out.push_str(&fragment.content);
            }
        }
        if let Some(text) = &event.text {
            if self.thinking {
                self.hold(text);
            } else {
                out.push_str(text);
            }
        }
        out
    }

    /// Копить рассуждение, но не дальше [`MAX_HELD_BYTES`]: зациклившаяся
    /// модель иначе съела бы память, ничего не отдав наружу.
    fn hold(&mut self, text: &str) {
        let room = MAX_HELD_BYTES.saturating_sub(self.held.len());
        let kept = crate::util::truncate_at_char_boundary(text, room);
        self.held.push_str(kept);
        if kept.len() < text.len() && !std::mem::replace(&mut self.clipped, true) {
            self.held.push_str("\n[reasoning cut: too long]");
        }
    }

    fn release(&mut self, out: &mut String) {
        if !std::mem::take(&mut self.thinking) {
            return;
        }
        // Закрывающий тег или `<tool_use>` внутри рассуждения рвали бы блок.
        self.clipped = false;
        let held = std::mem::take(&mut self.held)
            .replace("</think", "</ think")
            .replace("<tool_use>", "< tool_use>");
        out.push_str("<thinking>");
        out.push_str(&held);
        out.push_str("</thinking>\n\n");
    }

    /// Конец потока. Фрагмента ответа так и не было — накопленное и есть
    /// ответ, как до разделения: потерять ответ хуже.
    pub(super) fn finish(&mut self) -> String {
        self.thinking = false;
        self.clipped = false;
        std::mem::take(&mut self.held)
    }
}

/// Поток продолжения открывается снимком всего ответа — уже отданное
/// отбрасывается, наружу идёт только новое.
pub(super) struct SnapshotSkip {
    delivered: String,
    seen: String,
    passed: bool,
}

impl SnapshotSkip {
    pub fn new(delivered: String) -> Self {
        Self {
            delivered,
            seen: String::new(),
            passed: false,
        }
    }

    /// Кусок потока продолжения → его ещё не отданная часть.
    pub fn push(&mut self, text: String) -> String {
        if self.passed {
            return text;
        }
        self.seen.push_str(&text);
        if self.seen.len() < self.delivered.len() && self.delivered.starts_with(&self.seen) {
            return String::new();
        }
        self.passed = true;
        if let Some(fresh) = self.seen.strip_prefix(self.delivered.as_str()) {
            return fresh.to_string();
        }
        // Снимок разошёлся с отданным: отдаём всё после общего начала.
        let common: usize = self
            .seen
            .chars()
            .zip(self.delivered.chars())
            .take_while(|(seen, delivered)| seen == delivered)
            .map(|(seen, _)| seen.len_utf8())
            .sum();
        debug_log::log(
            "completion.continue.snapshot_mismatch",
            format!(
                "delivered_bytes={} common_bytes={common}",
                self.delivered.len()
            ),
        );
        self.seen[common..].to_string()
    }
}

/// One recognized `data:` line from the completion SSE stream.
pub(super) struct StreamEvent {
    pub text: Option<String>,
    /// Новые фрагменты с типом; их текст не входит в `text`.
    pub fragments: Vec<Fragment>,
    pub parent_message_id: Option<i64>,
    /// The server explicitly marked the response complete: `[DONE]` or a
    /// FINISHED status patch.
    pub finished: bool,
    /// Ответ оборван лимитом вывода: `{"p":"response/status","v":"INCOMPLETE"}`.
    /// Проверено живьём 2026-09-29; поток после этого закрывается сам.
    pub incomplete: bool,
    /// The server reported a failure *inside* the stream rather than over
    /// HTTP status. Found by the harness: a rate-limited request answers 200
    /// OK and then sends
    /// `{"type":"error","content":"...","finish_reason":"rate_limit_reached"}`
    /// followed by a clean EOF. This frame used to match nothing, so it was
    /// logged as "skipped" and the turn ended as an empty *success* — an agent
    /// that silently did nothing while the provider had said exactly why.
    pub error: Option<StreamError>,
}

/// An in-stream error frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StreamError {
    /// The provider's own reason code, e.g. `rate_limit_reached`.
    pub finish_reason: Option<String>,
    /// Human-readable text, often localized (the rate-limit message is
    /// Chinese), so it is passed through rather than matched on.
    pub content: Option<String>,
}

impl StreamError {
    /// Message shown to the user and recorded in the trace. The provider's
    /// own text is kept verbatim (it is the ground truth, and localized), with
    /// an actionable line appended for the reason we can act on.
    pub fn message(&self) -> String {
        let detail = match (&self.finish_reason, &self.content) {
            (Some(reason), Some(content)) => format!("provider error ({reason}): {content}"),
            (Some(reason), None) => format!("provider error: {reason}"),
            (None, Some(content)) => format!("provider error: {content}"),
            (None, None) => "provider error (no detail given)".to_string(),
        };
        if self.is_rate_limit() {
            format!(
                "{detail} — too many requests; wait a moment, or raise `/rate` to throttle sends"
            )
        } else {
            detail
        }
    }

    /// Whether backing off is the right response. Retrying a rate limit
    /// immediately makes it worse.
    pub fn is_rate_limit(&self) -> bool {
        self.finish_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("rate_limit"))
    }
}

/// Recognize an in-stream error frame, whatever else the payload carries.
fn extract_stream_error(event: &Value) -> Option<StreamError> {
    let object = event.as_object()?;
    let is_error = object.get("type").and_then(Value::as_str) == Some("error")
        || object.get("finish_reason").and_then(Value::as_str) == Some("rate_limit_reached");
    if !is_error {
        return None;
    }
    Some(StreamError {
        finish_reason: object
            .get("finish_reason")
            .and_then(Value::as_str)
            .map(str::to_string),
        content: object
            .get("content")
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
            .map(str::to_string),
    })
}

/// True when a single patch object sets the response status to FINISHED,
/// e.g. `{"p":"response/status","v":"FINISHED"}` or a bare `{"v":"FINISHED"}`.
fn patch_signals_finished(patch: &Value) -> bool {
    let Some(object) = patch.as_object() else {
        return false;
    };
    if object.get("v").and_then(Value::as_str) != Some("FINISHED") {
        return false;
    }
    match object.get("p").and_then(Value::as_str) {
        Some(path) => path.ends_with("status"),
        None => true,
    }
}

/// True when an event marks the end of the response: a status patch, a
/// terminal `{"o":"BATCH","v":[patches...]}` containing one, or a full
/// response object whose `status` is FINISHED.
fn event_signals_finished(event: &Value) -> bool {
    if patch_signals_finished(event) {
        return true;
    }
    if let Some(object) = event.as_object()
        && object.get("o").and_then(Value::as_str) == Some("BATCH")
        && let Some(patches) = object.get("v").and_then(Value::as_array)
        && patches.iter().any(patch_signals_finished)
    {
        return true;
    }
    get_value_by_path(
        event,
        &[
            PathSegment::Key("v"),
            PathSegment::Key("response"),
            PathSegment::Key("status"),
        ],
    )
    .and_then(Value::as_str)
        == Some("FINISHED")
}

/// Статус INCOMPLETE — только по пути `…status`: голое `{"v":"INCOMPLETE"}`
/// было бы текстом ответа, дописанным к текущему фрагменту.
fn event_signals_incomplete(event: &Value) -> bool {
    let patch_is_incomplete = |patch: &Value| {
        patch.get("v").and_then(Value::as_str) == Some("INCOMPLETE")
            && patch
                .get("p")
                .and_then(Value::as_str)
                .is_some_and(|path| path.ends_with("status"))
    };
    if patch_is_incomplete(event) {
        return true;
    }
    event.get("o").and_then(Value::as_str) == Some("BATCH")
        && event
            .get("v")
            .and_then(Value::as_array)
            .is_some_and(|patches| patches.iter().any(patch_is_incomplete))
}

pub(super) fn process_stream_line(line: &str) -> Option<StreamEvent> {
    let payload = crate::provider::sse::sse_data_payload(line)?;
    if payload.is_empty() {
        return None;
    }
    if payload == "[DONE]" {
        return Some(StreamEvent {
            text: None,
            fragments: Vec::new(),
            parent_message_id: None,
            finished: true,
            incomplete: false,
            error: None,
        });
    }

    let parsed = serde_json::from_str::<Value>(payload)
        .unwrap_or_else(|_| Value::String(payload.to_string()));
    let normalized = normalize_event_payload(parsed.clone());
    let parent_message_id = if normalized.is_object() {
        extract_parent_message_id(&normalized)
    } else {
        None
    };
    let finished = event_signals_finished(&normalized);
    let incomplete = event_signals_incomplete(&normalized);

    // Текст новых фрагментов идёт с их типом, а не общей строкой.
    let fragments = new_fragments(&normalized);
    let mut text_chunk = String::new();
    if fragments.is_none() {
        text_chunk = extract_text_from_event(&normalized);
        if text_chunk.is_empty() {
            if let Some(text) = normalized.as_str() {
                text_chunk = text.to_string();
            } else if let Some(text) = parsed.as_str() {
                text_chunk = text.to_string();
            }
        }
    }

    // Checked before the "nothing recognized" bail-out below: an error frame
    // carries no text and no ids, so it would otherwise be dropped.
    let error = extract_stream_error(&normalized).or_else(|| extract_stream_error(&parsed));

    if text_chunk.is_empty()
        && fragments.is_none()
        && parent_message_id.is_none()
        && !finished
        && !incomplete
        && error.is_none()
    {
        return None;
    }

    Some(StreamEvent {
        text: if text_chunk.is_empty() {
            None
        } else {
            Some(text_chunk)
        },
        fragments: fragments.unwrap_or_default(),
        parent_message_id,
        finished,
        incomplete,
        error,
    })
}

#[cfg(test)]
mod tests {
    use super::{DeepseekProvider, ThinkRouter, process_stream_line, refusal_in_line};
    use crate::provider::deepseek::http::is_json_response;

    /// Строки потока через маршрутизатор рассуждений — то, что получит агент.
    /// События составлены по устройству протокола: живых трасс с THINK нет.
    fn routed(lines: &[&str]) -> String {
        let mut think = ThinkRouter::default();
        let mut out: String = lines
            .iter()
            .filter_map(|line| process_stream_line(line))
            .map(|event| think.route(&event))
            .collect();
        out.push_str(&think.finish());
        out
    }

    #[test]
    fn reasoning_is_wrapped_and_the_answer_streams_after_it() {
        let out = routed(&[
            r#"data: {"v":{"response":{"fragments":[{"id":1,"type":"THINK","content":"a"}]}}}"#,
            r#"data: {"p":"response/fragments/-1/content","o":"APPEND","v":"b <tool_use> </thinking>"}"#,
            r#"data: {"p":"response/fragments","o":"APPEND","v":[{"id":2,"type":"RESPONSE","content":"Hi"}]}"#,
            r#"data: {"v":" there"}"#,
        ]);
        assert_eq!(
            out,
            "<thinking>ab < tool_use> </ thinking></thinking>\n\nHi there"
        );
    }

    /// Зациклившееся рассуждение не копится без конца: потолок и одна пометка.
    #[test]
    fn runaway_reasoning_is_clipped_once() {
        let mut think = ThinkRouter::default();
        let start =
            r#"data: {"v":{"response":{"fragments":[{"id":1,"type":"THINK","content":""}]}}}"#;
        let more =
            r#"data: {"p":"response/fragments/-1/content","o":"APPEND","v":"xxxxxxxxxxxxxxxx"}"#;
        let start = process_stream_line(start).expect("start event");
        let more = process_stream_line(more).expect("append event");
        think.route(&start);
        for _ in 0..(super::MAX_HELD_BYTES / 16 + 10) {
            assert!(think.route(&more).is_empty());
        }
        let out = think.finish();
        assert!(out.len() <= super::MAX_HELD_BYTES + 64);
        assert_eq!(out.matches("[reasoning cut: too long]").count(), 1);
    }

    /// Ответа так и не было — накопленное отдаётся ответом, а не теряется.
    #[test]
    fn reasoning_without_an_answer_is_the_answer() {
        let out = routed(&[
            r#"data: {"v":{"response":{"fragments":[{"type":"THINK","content":"only"}]}}}"#,
            r#"data: {"v":" this"}"#,
        ]);
        assert_eq!(out, "only this");
    }

    /// Обычный режим без рассуждений не меняется.
    #[test]
    fn a_reply_without_reasoning_is_untouched() {
        let out = routed(&[
            r#"data: {"v":{"response":{"fragments":[{"type":"RESPONSE","content":"Hel"}]}}}"#,
            r#"data: {"p":"response/fragments/-1/content","o":"APPEND","v":"lo"}"#,
        ]);
        assert_eq!(out, "Hello");
    }

    fn response(content_type: &str, body: &'static str) -> reqwest::Response {
        reqwest::Response::from(
            hyper::Response::builder()
                .header("content-type", content_type)
                .body(body)
                .unwrap(),
        )
    }

    /// Ровно так completion отвечает старому клиенту (снято 2026-09-24):
    /// 200 OK, `application/json`, конверт вместо потока. Раньше ход кончался
    /// пустым «успехом».
    #[tokio::test]
    async fn a_json_body_in_place_of_a_stream_is_a_refusal() {
        let refused = response(
            "application/json",
            r#"{"code":40005,"msg":"CLIENT_VERSION_TOO_LOW","data":{"alt_app":{}}}"#,
        );
        assert!(is_json_response(&refused));
        let error = DeepseekProvider::read_completion_refusal(refused)
            .await
            .to_string();
        assert!(error.contains("Chat completion refused"), "{error}");
        assert!(
            error.contains("CLIENT_VERSION_TOO_LOW (code 40005)"),
            "{error}"
        );
        assert!(error.contains("client_version"), "{error}");
    }

    #[test]
    fn a_real_event_stream_is_not_taken_for_a_refusal() {
        assert!(!is_json_response(&response(
            "text/event-stream; charset=utf-8",
            "event: ready
"
        )));
    }

    /// Запасной путь, когда заголовок не помечен как JSON: конверт приходит
    /// строкой без `data:`. Обычные кадры потока отказом не считаются.
    #[test]
    fn a_refusal_line_is_told_apart_from_stream_frames() {
        let refusal = refusal_in_line(r#"{"code":40300,"msg":"MISSING_HEADER","data":null}"#);
        assert_eq!(
            refusal.map(|error| error.to_string()).as_deref(),
            Some("Provider error: Chat completion refused: MISSING_HEADER (code 40300)")
        );
        assert!(refusal_in_line(r#"data: {"code":40300,"msg":"x"}"#).is_none());
        assert!(refusal_in_line(r#"{"v":{"response":{"message_id":2}}}"#).is_none());
        assert!(refusal_in_line("event: close").is_none());
    }

    /// Мьют приходит с 200 OK; шлюзу нужен класс, иначе он повторит на том же аккаунте.
    #[test]
    fn a_muted_account_is_an_account_refusal() {
        let line = r#"{"code":0,"msg":"","data":{"biz_code":5,"biz_msg":"user is muted","biz_data":null}}"#;
        let error = refusal_in_line(line).expect("mute is a refusal");
        assert_eq!(
            error.failure_class(),
            Some(crate::provider::failure::FailureClass::AccountBlocked)
        );
        let text = error.to_string();
        assert!(text.contains("user is muted (biz_code 5)"), "{text}");
        assert!(text.contains("muted this account"), "{text}");
        let other = refusal_in_line(r#"{"code":0,"data":{"biz_code":1,"biz_msg":"x"}}"#).unwrap();
        assert_eq!(other.failure_class(), None);
    }

    /// The frame that made the harness's "agent silently did nothing" run
    /// explicable: HTTP 200, an error inside the stream, then a clean EOF.
    #[test]
    fn recognizes_the_rate_limit_error_frame() {
        let line = r#"data: {"type":"error","content":"消息发送过于频繁，请稍后重试","clear_response":true,"finish_reason":"rate_limit_reached"}"#;
        let event = process_stream_line(line).expect("error frame must be recognized, not skipped");
        let error = event.error.expect("frame carries an error");
        assert!(error.is_rate_limit());
        assert_eq!(error.finish_reason.as_deref(), Some("rate_limit_reached"));
        let message = error.message();
        assert!(message.contains("rate_limit_reached"), "{message}");
        assert!(message.contains("too many requests"), "{message}");
        // No text, so nothing must leak into the assistant's reply.
        assert!(event.text.is_none());
    }

    #[test]
    fn a_type_error_frame_without_a_reason_is_still_an_error() {
        let line = r#"data: {"type":"error","content":"something broke"}"#;
        let event = process_stream_line(line).expect("recognized");
        let error = event.error.expect("carries an error");
        assert!(!error.is_rate_limit());
        assert_eq!(error.message(), "provider error: something broke");
    }

    #[test]
    fn ordinary_content_frames_carry_no_error() {
        let line = r#"data: {"p":"response/content","o":"APPEND","v":"hello"}"#;
        let event = process_stream_line(line).expect("recognized");
        assert!(event.error.is_none());
        assert_eq!(event.text.as_deref(), Some("hello"));
    }

    use super::*;

    #[test]
    fn done_marker_finishes_with_or_without_space() {
        for line in ["data: [DONE]", "data:[DONE]"] {
            let event = process_stream_line(line).expect("[DONE] must be recognized");
            assert!(event.finished);
            assert!(event.text.is_none());
        }
    }

    /// Как у живого `continue`: снимок — прежний текст плюс начало нового.
    #[test]
    fn a_continuation_snapshot_is_not_delivered_twice() {
        let mut skip = super::SnapshotSkip::new("1\n2\n30".to_string());
        assert_eq!(skip.push("1\n2\n".to_string()), "");
        assert_eq!(skip.push("304".to_string()), "4");
        assert_eq!(skip.push("\n5".to_string()), "\n5");
    }

    #[test]
    fn a_diverging_snapshot_keeps_everything_after_the_common_start() {
        let mut skip = super::SnapshotSkip::new("abcdef".to_string());
        assert_eq!(skip.push("abXYZdefgh".to_string()), "XYZdefgh");
    }

    /// Строки дословно из живого прогона 2026-09-29, ответ упёрся в лимит.
    #[test]
    fn an_incomplete_status_is_recognized() {
        for line in [
            r#"data: {"p":"response/status","o":"SET","v":"INCOMPLETE"}"#,
            r#"data: {"p":"response","o":"BATCH","v":[{"p":"accumulated_token_usage","v":12931},{"p":"quasi_status","v":"INCOMPLETE"}]}"#,
        ] {
            let event = process_stream_line(line).expect("the status line must be recognized");
            assert!(event.incomplete, "{line}");
            assert!(!event.finished);
            assert_eq!(event.text, None);
        }
        // Слово в тексте ответа — не статус.
        let text = process_stream_line(r#"data: {"v":"INCOMPLETE"}"#).expect("text append");
        assert!(!text.incomplete);
    }

    #[test]
    fn status_finished_patch_finishes_without_text() {
        let event = process_stream_line(r#"data: {"p":"response/status","v":"FINISHED"}"#)
            .expect("status patch must be recognized");
        assert!(event.finished);
        assert!(event.text.is_none());
    }

    #[test]
    fn bare_finished_value_finishes() {
        let event = process_stream_line(r#"data: {"v":"FINISHED"}"#)
            .expect("bare FINISHED must be recognized");
        assert!(event.finished);
        assert!(event.text.is_none());
    }

    #[test]
    fn terminal_batch_patch_finishes() {
        let line = r#"data: {"p":"response","o":"BATCH","v":[{"p":"status","v":"FINISHED"},{"p":"accumulated_token_usage","v":42}]}"#;
        let event = process_stream_line(line).expect("terminal batch must be recognized");
        assert!(event.finished);
    }

    #[test]
    fn content_append_is_text_not_finish() {
        let event = process_stream_line(
            r#"data: {"p":"response/fragments/-1/content","o":"APPEND","v":"hello"}"#,
        )
        .expect("content append must be recognized");
        assert_eq!(event.text.as_deref(), Some("hello"));
        assert!(!event.finished);
    }

    #[test]
    fn bare_v_chunk_is_text() {
        let event = process_stream_line(r#"data: {"v":" Length"}"#).unwrap();
        assert_eq!(event.text.as_deref(), Some(" Length"));
        assert!(!event.finished);
    }

    #[test]
    fn metadata_line_yields_parent_id_only() {
        let event = process_stream_line(
            r#"data: {"request_message_id":23,"response_message_id":24,"model_type":"default"}"#,
        )
        .unwrap();
        assert_eq!(event.parent_message_id, Some(24));
        assert!(event.text.is_none());
        assert!(!event.finished);
    }

    #[test]
    fn non_data_lines_are_ignored() {
        assert!(process_stream_line(": keep-alive").is_none());
        assert!(process_stream_line("event: message").is_none());
        assert!(process_stream_line("").is_none());
    }

    /// Ответ нынешнего эндпоинта: реплики лежат в `chat_messages`, а текст
    /// ассистента приходит фрагментами, а не строкой.
    #[test]
    fn history_is_read_from_fragments_and_strings_alike() {
        let biz_data = serde_json::json!({
            "chat_messages": [
                { "role": "USER", "content": "first prompt" },
                {
                    "role": "ASSISTANT",
                    "fragments": [
                        { "type": "RESPONSE", "content": "first " },
                        { "type": "RESPONSE", "content": "answer" }
                    ]
                },
                { "role": "SYSTEM", "content": "ignored" }
            ]
        });

        let messages = history_messages(&biz_data);

        assert_eq!(messages.len(), 2, "{messages:?}");
        assert_eq!(messages[0].role, Role::User);
        assert_eq!(messages[0].content, "first prompt");
        assert_eq!(messages[1].role, Role::Assistant);
        assert_eq!(messages[1].content, "first answer");
    }

    /// Прежний ключ (`items`) читается тем же кодом: смена имени массива не
    /// должна снова оборачиваться молчаливо пустой историей.
    #[test]
    fn the_older_items_key_still_reads() {
        let biz_data = serde_json::json!({
            "items": [{ "role": "user", "content": "hi" }]
        });
        let messages = history_messages(&biz_data);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].content, "hi");
    }

    /// Неизвестная форма — пустой список, а не паника: разбор чужого API
    /// обязан деградировать (промах пишется в журнал).
    #[test]
    fn an_unknown_shape_yields_no_messages() {
        assert!(history_messages(&serde_json::json!({ "unexpected": 1 })).is_empty());
        assert!(history_messages(&Value::Null).is_empty());
    }

    /// Сессия едет параметром запроса, а не телом POST — и экранируется.
    #[test]
    fn the_session_id_travels_as_an_escaped_query_parameter() {
        let url =
            reqwest::Url::parse_with_params(SESSION_HISTORY_URL, &[("chat_session_id", "a b&c")])
                .unwrap();
        assert!(url.path().ends_with("/chat/history_messages"), "{url}");
        assert_eq!(url.query(), Some("chat_session_id=a+b%26c"), "{url}");
    }

    fn with_files(role: ChatMessage, files: &[&str]) -> ChatMessage {
        ChatMessage {
            attachments: files.iter().map(|f| f.to_string()).collect(),
            ..role
        }
    }

    /// Прикладываются файлы только нового ввода и без повторов: старое
    /// сообщение с пропавшим файлом не должно валить каждую отправку.
    #[test]
    fn only_tail_attachments_are_uploaded_once_each() {
        let messages = vec![
            with_files(ChatMessage::user("old"), &["old.pdf"]),
            ChatMessage::assistant("a"),
            with_files(ChatMessage::user("new"), &["a.pdf", "b.png", "a.pdf"]),
        ];
        let paths = attachment_paths(crate::provider::prompt::tail(&messages));
        assert_eq!(paths, vec!["a.pdf".to_string(), "b.png".to_string()]);
    }

    /// Подпись PoW включает путь: для загрузки нужен её собственный.
    #[test]
    fn pow_is_issued_for_the_endpoint_path() {
        assert_eq!(pow_target_path(COMPLETION_URL), "/api/v0/chat/completion");
        assert_eq!(
            pow_target_path("https://chat.deepseek.com/api/v0/file/upload_file"),
            "/api/v0/file/upload_file"
        );
    }

    #[test]
    fn uploaded_ids_ride_in_ref_file_ids() {
        let provider = DeepseekProvider::new(&crate::config::ProviderConfig::default(), 0, 0, 0)
            .expect("provider builds offline");
        let request = CompletionRequest {
            messages: Vec::new(),
            tools: Vec::new(),
            model: "deepseek-chat".to_string(),
            temperature: 0.7,
            max_tokens: 100,
            stream: true,
        };
        let session = super::super::session::SessionSnapshot {
            session_id: "s".to_string(),
            parent_message_id: None,
            system_sent_for_session: false,
        };
        let files = ["file-1".to_string()];
        let body = provider.build_body(&request, "hi".to_string(), &session, &files);
        let body = serde_json::to_value(&body).unwrap();
        assert_eq!(body["ref_file_ids"], serde_json::json!(["file-1"]));
    }

    /// Эталон — тело, снятое с chat.deepseek.com 2026-12-16 (id и текст подменены).
    #[test]
    fn the_completion_body_matches_the_site_byte_for_byte() {
        let provider = DeepseekProvider::new(&crate::config::ProviderConfig::default(), 0, 0, 0)
            .expect("provider builds offline");
        let request = CompletionRequest {
            messages: Vec::new(),
            tools: Vec::new(),
            model: "deepseek-chat-search".to_string(),
            temperature: 0.7,
            max_tokens: 100,
            stream: true,
        };
        let session = super::super::session::SessionSnapshot {
            session_id: "11111111-2222-3333-4444-555555555555".to_string(),
            parent_message_id: None,
            system_sent_for_session: false,
        };
        let body = provider.build_body(&request, "hi".to_string(), &session, &[]);
        let site = r#"{"chat_session_id":"11111111-2222-3333-4444-555555555555","parent_message_id":null,"model_type":"default","prompt":"hi","ref_file_ids":[],"thinking_enabled":false,"search_enabled":true,"action":null,"preempt":false,"shumei_device_id":null}"#;
        assert_eq!(serde_json::to_string(&body).unwrap(), site);
    }
}
