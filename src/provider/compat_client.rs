//! Shared transport for every stateless "compat" provider (OpenAI-style,
//! Anthropic-style, Gemini).
//!
//! The three protocols differ only in wire details — endpoint shape, auth
//! headers, body tweaks, error envelope, SSE payload interpretation, model
//! list shape — so those live behind [`CompatProtocol`] as zero-sized
//! plug-ins, and everything an HTTP turn shares (client construction, the
//! request/error envelope, the SSE pump, `fork()`) lives once in
//! [`CompatClient`]. Before this module the whole transport was
//! copy-pasted per provider (~170 lines each, byte-identical apart from
//! the protocol hooks).
//!
//! Stateless by contract: these APIs carry the whole history in every
//! request, so there is no session id, no `parent_message_id` threading,
//! and `fork()` is a plain config copy. All session-related `LLMProvider`
//! methods keep their "unsupported" trait defaults.

use super::failure::{ProviderFailure, RateLimitHeaders};
use super::sse::{SseLineBuffer, sse_data_payload};
use super::{CompletionChunk, CompletionRequest, CompletionResponse, LLMProvider, Role};
use crate::config::ProviderEntry;
use crate::debug_log;
use crate::error::{AppError, AppResult};
use async_trait::async_trait;
use futures::StreamExt;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// What [`CompatProtocol::handle_sse_payload`] tells the pump to do after
/// interpreting one `data:` payload.
pub(crate) enum SseFlow {
    /// Keep reading the stream.
    Continue,
    /// Terminal payload seen — end the stream successfully.
    Done,
    /// Fatal in-stream error — abort with a provider error.
    Fail(String),
}

/// One wire protocol plugged into [`CompatClient`].
///
/// Implementations are zero-sized: every hook is an associated function
/// over plain data, so a protocol carries no state and costs nothing per
/// instance — the client's config (base URL, key, model) is passed in.
pub(crate) trait CompatProtocol: Send + Sync + 'static {
    /// `debug_log` event prefix (`{TAG}.request`, `{TAG}.error`).
    const LOG_TAG: &'static str;

    /// Completion endpoint. `model`/`stream` matter only to protocols that
    /// encode them in the URL (Gemini); the others ignore them.
    fn completions_url(base_url: &str, model: &str, stream: bool) -> String;

    /// Model-listing endpoint (`GET`).
    fn models_url(base_url: &str) -> String {
        format!("{base_url}/models")
    }

    /// Где искать окно модели: по умолчанию тот же каталог.
    fn window_url(base_url: &str, _model: &str) -> String {
        Self::models_url(base_url)
    }

    /// Протокол локальных серверов: окно ищется и у корня (llama.cpp, Ollama, LM Studio).
    const PROBES_LOCAL_SERVERS: bool = false;

    /// Attach auth (and any protocol-pinned headers) to a request.
    fn apply_headers(
        request: reqwest::RequestBuilder,
        api_key: Option<&str>,
    ) -> reqwest::RequestBuilder;

    /// Build the JSON body for a completion call.
    fn request_body(request: &CompletionRequest, model: &str, stream: bool) -> serde_json::Value;

    /// Pull the human-readable message out of an error response body, or
    /// `None` to fall back to the (truncated) raw body.
    fn error_message(body: &str) -> Option<String>;

    /// Parse a blocking completion response body.
    fn parse_response(body: &[u8]) -> AppResult<CompletionResponse>;

    /// Что протокол копит между событиями одного стрима: вызовы инструментов
    /// приходят кусками и отдаются наверх только целыми.
    type StreamState: Default + Send;

    /// Interpret one SSE `data:` payload: emit zero or more chunks through
    /// `emit` (Gemini's last payload carries text *and* the finish), then
    /// tell the pump how to proceed.
    fn handle_sse_payload(
        payload: &str,
        state: &mut Self::StreamState,
        emit: &mut dyn FnMut(CompletionChunk),
    ) -> SseFlow;

    /// Parse the model-listing response body into model ids.
    fn parse_models(body: &[u8]) -> AppResult<Vec<String>>;

    /// Заголовки лимитов ответа. У протокола без них — `None`.
    fn parse_limits(
        _headers: &reqwest::header::HeaderMap,
        _now: std::time::SystemTime,
    ) -> Option<RateLimitHeaders> {
        None
    }

    /// Попросить сервер прислать расход в потоке (OpenAI: `stream_options`).
    fn request_stream_usage(_body: &mut serde_json::Value) {}

    /// Мог ли отказ вызвать этот параметр: тогда запрос повторяется без него.
    fn may_reject_stream_usage(_class: &crate::provider::failure::FailureClass) -> bool {
        false
    }
}

/// Кусок потока не разобрался: это ошибка в конверте `{"error": …}` — конец
/// потока с её текстом, — или просто битый кусок, который пропускаем.
pub(crate) fn unparsed_payload(tag: &str, payload: &str, error: &str) -> SseFlow {
    if let Some(message) = envelope_error_message(payload) {
        return SseFlow::Fail(message);
    }
    debug_log::log(
        &format!("{tag}.stream.parse"),
        format!("skipping malformed chunk: {error}"),
    );
    SseFlow::Continue
}

/// `{"error": {"message": …}}` — the error envelope Anthropic and Google
/// happen to share, byte-identically parsed before this helper existed.
pub(crate) fn envelope_error_message(body: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|value| value["error"]["message"].as_str().map(str::to_string))
}

/// Collapse an internal message history into the strictly-alternating
/// `(role, text)` turn list the Anthropic and Gemini APIs both require:
/// `ui_only` chrome dropped, system messages collected separately, tool
/// results relabeled as user text (prompt-encoded tool protocol), and
/// consecutive same-role runs merged; a `(continue)` user opener is
/// inserted when the transcript would start on the model's side, which
/// both APIs reject. `assistant_role` is the protocol's name for the model
/// side (`"assistant"` / `"model"`) — the only thing that differed between
/// the two previously copy-pasted implementations.
pub(crate) fn merge_alternating_turns<'m>(
    request: &'m CompletionRequest,
    assistant_role: &'static str,
) -> (Vec<&'m str>, Vec<(&'static str, String)>) {
    let mut system_parts: Vec<&str> = Vec::new();
    let mut turns: Vec<(&'static str, String)> = Vec::new();

    for message in request.messages.iter().filter(|message| !message.ui_only) {
        let (role, text) = match message.role {
            // Системное в начале — system prompt; заметка посреди истории
            // остаётся на своём месте текстом.
            Role::System if turns.is_empty() => {
                system_parts.push(&message.content);
                continue;
            }
            Role::System => ("user", message.inline_note()),
            Role::User => ("user", message.content.clone()),
            Role::Assistant => (assistant_role, message.content.clone()),
            // Results go back as user text, labeled so the model can tell
            // them from the human.
            Role::Tool => (
                "user",
                format!("[tool result]\n{}", message.labelled_tool_output()),
            ),
        };
        if text.is_empty() {
            continue;
        }
        match turns.last_mut() {
            Some((last_role, buffer)) if *last_role == role => {
                buffer.push_str("\n\n");
                buffer.push_str(&text);
            }
            _ => turns.push((role, text)),
        }
    }

    if turns
        .first()
        .is_none_or(|(role, _)| *role == assistant_role)
    {
        turns.insert(0, ("user", "(continue)".to_string()));
    }

    (system_parts, turns)
}

/// The shared HTTP/SSE transport; `P` contributes only the wire details.
pub(crate) struct CompatClient<P: CompatProtocol> {
    client: reqwest::Client,
    /// Base URL without a trailing slash (usually `…/v1` / `…/v1beta`).
    base_url: String,
    api_key: Option<String>,
    model: String,
    /// Запись объявляет инструменты родным протоколом (`tools = "native"`).
    native_tools: bool,
    /// Запись просит отдавать модели её рассуждения обратно (`keep_reasoning = true`).
    keep_reasoning: bool,
    /// Окно, заданное в записи руками.
    pinned_window: Option<u32>,
    /// Заголовки лимитов последнего ответа; общие для форков одного аккаунта.
    limits: Arc<Mutex<Option<RateLimitHeaders>>>,
    /// Просить ли расход в потоке. Падает в `false`, когда сервер отверг параметр.
    stream_usage: Arc<AtomicBool>,
    _protocol: PhantomData<P>,
}

/// Ответ-редирект как отказ. Ключ лежит в заголовке запроса, поэтому на другой адрес мы за
/// сервером не идём: показываем, куда он зовёт, и просим поправить `base_url`.
fn redirect_failure(
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
) -> Option<ProviderFailure> {
    if !status.is_redirection() {
        return None;
    }
    let target = headers
        .get(reqwest::header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|raw| reqwest::Url::parse(raw).ok())
        .map(|url| match url.port() {
            Some(port) => format!("{}:{port}", url.host_str().unwrap_or("?")),
            None => url.host_str().unwrap_or("?").to_string(),
        })
        .unwrap_or_else(|| "another address".to_string());
    Some(ProviderFailure {
        class: crate::provider::failure::FailureClass::BadRequest,
        status: Some(status),
        message: format!(
            "the server redirected the request to {target}; redirects are not followed because the request carries an API key. Set the provider's base_url to the final address"
        ),
        limits: None,
    })
}

impl<P: CompatProtocol> CompatClient<P> {
    pub fn new(entry: &ProviderEntry) -> AppResult<Self> {
        // Same envelope as the DeepSeek client: fail fast on dead endpoints;
        // a stalled read is the provider's error, named before the idle guard.
        // Редиректы не следуем вовсе: ключ едет заголовком запроса (`x-api-key`, `x-goog-api-key`),
        // а `reqwest` при смене хоста снимает только Authorization. Ответ-редирект
        // становится понятной ошибкой (`redirect_failure`), ключ не уходит.
        let client = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            .read_timeout(crate::provider::provider_client_read_timeout())
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(AppError::Http)?;
        Ok(Self {
            client,
            base_url: entry.base_url.trim_end_matches('/').to_string(),
            api_key: entry.api_key.clone(),
            model: entry.model.clone(),
            native_tools: entry.tools == crate::config::ToolProtocol::Native,
            keep_reasoning: entry.keep_reasoning,
            pinned_window: entry
                .context_window
                .filter(|tokens| *tokens >= super::MIN_CONTEXT_WINDOW),
            limits: Arc::new(Mutex::new(None)),
            stream_usage: Arc::new(AtomicBool::new(true)),
            _protocol: PhantomData,
        })
    }

    /// Запомнить свежие заголовки лимитов (замок держится без `.await`).
    fn remember_limits(&self, limits: Option<RateLimitHeaders>) {
        if let Some(limits) = limits
            && let Ok(mut slot) = self.limits.lock()
        {
            *slot = Some(limits);
        }
    }

    async fn send(
        &self,
        request: &CompletionRequest,
        stream: bool,
    ) -> AppResult<reqwest::Response> {
        let url = P::completions_url(&self.base_url, &self.model, stream);
        let mut ask_usage = stream && self.stream_usage.load(Ordering::Relaxed);
        let mut retried_without_usage = false;
        loop {
            let mut body = P::request_body(request, &self.model, stream);
            if ask_usage {
                P::request_stream_usage(&mut body);
            }
            debug_log::log(
                &format!("{}.request", P::LOG_TAG),
                format!("url={url} stream={stream} model={}", self.model),
            );
            let response = P::apply_headers(self.client.post(&url), self.api_key.as_deref())
                .json(&body)
                .send()
                .await
                .map_err(AppError::Http)?;

            let status = response.status();
            let headers = response.headers().clone();
            if let Some(failure) = redirect_failure(status, &headers) {
                return Err(AppError::Upstream(Box::new(failure)));
            }
            let limits = P::parse_limits(&headers, std::time::SystemTime::now())
                .filter(|limits| !limits.is_empty());
            self.remember_limits(limits.clone());
            if status.is_success() {
                // Помогло только снятие параметра: больше его этому серверу не шлём.
                if retried_without_usage {
                    self.stream_usage.store(false, Ordering::Relaxed);
                }
                return Ok(response);
            }
            let text = response.text().await.unwrap_or_default();
            let message = P::error_message(&text)
                .unwrap_or_else(|| crate::util::truncate_at_char_boundary(&text, 300).to_string());
            debug_log::log(
                &format!("{}.error", P::LOG_TAG),
                format!("status={status} message={message}"),
            );
            let failure = ProviderFailure::from_response(status, &headers, &text, message, limits);
            // Текст отказа у шлюзов любой, поэтому решает повтор, а не поиск слов.
            if ask_usage && P::may_reject_stream_usage(&failure.class) {
                ask_usage = false;
                retried_without_usage = true;
                continue;
            }
            return Err(AppError::Upstream(Box::new(failure)));
        }
    }
}

/// Шаг запроса со сроком; тишина дольше срока — отказ класса `Timeout`, как у HTTP-клиента.
async fn within<T>(
    wait: std::time::Duration,
    step: impl std::future::Future<Output = AppResult<T>>,
) -> AppResult<T> {
    match tokio::time::timeout(wait, step).await {
        Ok(result) => result,
        Err(_) => Err(AppError::Upstream(Box::new(ProviderFailure {
            class: crate::provider::failure::FailureClass::Timeout,
            status: None,
            message: format!("the server sent nothing for {}s", wait.as_secs()),
            limits: None,
        }))),
    }
}

#[async_trait]
impl<P: CompatProtocol> LLMProvider for CompatClient<P> {
    async fn complete(&self, request: CompletionRequest) -> AppResult<CompletionResponse> {
        let wait = crate::provider::provider_first_read_timeout(&request);
        let body = within(wait, async {
            let response = self.send(&request, false).await?;
            response.bytes().await.map_err(AppError::Http)
        })
        .await?;
        P::parse_response(&body)
    }

    async fn complete_stream(
        &self,
        request: CompletionRequest,
        tx: tokio::sync::mpsc::UnboundedSender<CompletionChunk>,
    ) -> AppResult<()> {
        // До первого куска сервер читает промпт: ждём по его размеру, потом — обычный срок.
        let first_wait = crate::provider::provider_first_read_timeout(&request);
        let response = within(first_wait, self.send(&request, true)).await?;
        let mut stream = response.bytes_stream();
        let mut buffer = SseLineBuffer::new();
        let mut state = P::StreamState::default();
        let mut wait = first_wait;

        while let Some(piece) = within(wait, async { Ok(stream.next().await) }).await? {
            wait = crate::provider::provider_read_timeout();
            let piece = piece.map_err(AppError::Http)?;
            for line in buffer.push_bytes(&piece) {
                // Comments / `event:` lines carry nothing these protocols
                // need — every payload of interest arrives on a `data:` line.
                let Some(payload) = sse_data_payload(&line) else {
                    continue;
                };
                match P::handle_sse_payload(payload, &mut state, &mut |chunk| {
                    let _ = tx.send(chunk);
                }) {
                    SseFlow::Continue => {}
                    SseFlow::Done => return Ok(()),
                    SseFlow::Fail(message) => {
                        return Err(AppError::Upstream(Box::new(ProviderFailure::in_stream(
                            message,
                        ))));
                    }
                }
            }
        }
        // Stream ended without the protocol's terminal signal — the runner
        // treats a missing stop chunk as a provider error, which is exactly
        // right here too.
        Ok(())
    }

    async fn list_models(&self) -> AppResult<Vec<String>> {
        let response = P::apply_headers(
            self.client.get(P::models_url(&self.base_url)),
            self.api_key.as_deref(),
        )
        .timeout(crate::provider::provider_read_timeout())
        .send()
        .await
        .map_err(AppError::Http)?;
        let status = response.status();
        let headers = response.headers().clone();
        if let Some(failure) = redirect_failure(status, &headers) {
            return Err(AppError::Upstream(Box::new(failure)));
        }
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            let message =
                P::error_message(&text).unwrap_or_else(|| format!("GET /models failed: {status}"));
            return Err(AppError::Upstream(Box::new(
                ProviderFailure::from_response(status, &headers, &text, message, None),
            )));
        }
        let body = response.bytes().await.map_err(AppError::Http)?;
        P::parse_models(&body)
    }

    /// Окно из записи главнее всего; иначе опрос сервера (`window_probe`).
    async fn context_window(&self) -> Option<super::ContextWindow> {
        if let Some(tokens) = self.pinned_window {
            return Some(super::ContextWindow::pinned(tokens));
        }
        let auth = |request| P::apply_headers(request, self.api_key.as_deref());
        let probe = super::window_probe::Probe {
            client: &self.client,
            base_url: &self.base_url,
            model: &self.model,
            catalog_url: P::window_url(&self.base_url, &self.model),
            local_servers: P::PROBES_LOCAL_SERVERS,
            auth: &auth,
        };
        super::window_probe::probe(&probe)
            .await
            .map(super::ContextWindow::probed)
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn native_tools(&self) -> bool {
        self.native_tools
    }

    fn keeps_reasoning(&self) -> bool {
        self.keep_reasoning
    }

    fn rate_limits(&self) -> Option<RateLimitHeaders> {
        self.limits.lock().ok().and_then(|slot| slot.clone())
    }

    fn fork(&self) -> Arc<dyn LLMProvider> {
        // Stateless: a fork is just another handle onto the same endpoint.
        Arc::new(Self {
            client: self.client.clone(),
            base_url: self.base_url.clone(),
            api_key: self.api_key.clone(),
            model: self.model.clone(),
            native_tools: self.native_tools,
            keep_reasoning: self.keep_reasoning,
            pinned_window: self.pinned_window,
            limits: Arc::clone(&self.limits),
            stream_usage: Arc::clone(&self.stream_usage),
            _protocol: PhantomData,
        })
    }
}

#[cfg(test)]
mod stream_error_tests {
    use super::*;

    /// Свой срок вместо срока HTTP-клиента: отказ того же класса, шлюз решает так же.
    #[tokio::test]
    async fn a_silent_step_fails_as_a_timeout() {
        let wait = std::time::Duration::from_millis(20);
        let error = within(wait, std::future::pending::<AppResult<()>>())
            .await
            .unwrap_err();
        assert_eq!(
            error.failure_class(),
            Some(crate::provider::failure::FailureClass::Timeout)
        );
        assert!(within(wait, async { Ok(7) }).await.is_ok());
    }

    /// Ошибка внутри потока раньше пропускалась как битый кусок, и её текст
    /// оставался только в журнале.
    #[test]
    fn an_in_stream_error_ends_the_stream_with_its_text() {
        let flow = unparsed_payload(
            "openai_compat",
            r#"{"error":{"message":"quota exceeded"}}"#,
            "missing field",
        );
        assert!(matches!(flow, SseFlow::Fail(message) if message == "quota exceeded"));
        assert!(matches!(
            unparsed_payload("openai_compat", "{garbage", "eof"),
            SseFlow::Continue
        ));
    }
}
