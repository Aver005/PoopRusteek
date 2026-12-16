//! DeepSeek web-API provider.
//!
//! Talks to DeepSeek's reverse-engineered web API (cookie/token auth + local
//! SHA-3 proof-of-work) instead of an official LLM API. This module is split
//! by concern:
//! - `mod.rs` (this file): the `DeepseekProvider` type, construction/forking,
//!   and the `LLMProvider` trait impl.
//! - `client`: the client identity headers DeepSeek gates on, and hints
//!   for the refusal codes they trigger.
//! - `http`: transport plumbing (headers, redaction/debug logging, retry
//!   backoff, generic JSON/GET request senders, rate limiting).
//! - `session`: server-side chat session lifecycle (create/ensure/mark).
//! - `deletions`: deferred, batched deletion of ephemeral remote sessions.
//! - `waf` / `browser`: passing the AWS WAF check through an installed browser.
//! - `stream`: request-body building and SSE event parsing helpers.
//! - `endpoints`: the full reverse-engineered REST surface, including the
//!   large `#[expect(dead_code)]` collection of wrappers kept for parity with
//!   the upstream API but not yet driven by this TUI.
mod attachments;
mod browser;
mod client;
mod deletions;
mod endpoints;
mod hif;
mod http;
pub mod mode;
mod session;
mod stream;
mod waf;

use super::*;
use crate::config::ProviderConfig;
use crate::debug_log;
use crate::error::{AppError, AppResult};
use async_trait::async_trait;
use futures::StreamExt;
use reqwest::Client;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use session::SessionState;

pub use browser::{BrowserLogin, LOGIN_WAIT, login as login_in_browser};
pub use deletions::flush as flush_pending_deletions;

pub struct DeepseekProvider {
    client: Client,
    token: String,
    client_version: reqwest::header::HeaderValue,
    /// `x-device-id`; `None` — не задан в конфиге или не UUID.
    device_id: Option<reqwest::header::HeaderValue>,
    model: String,
    temperature: f32,
    max_tokens: u32,
    session_state: Mutex<SessionState>,
    rate_limit_ms: u64,
    rate_limit_per_minute: u32,
    max_retries: i32,
    /// Общий для форков: лимит у DeepSeek на аккаунт, а не на чат.
    limiter: Arc<http::RateLimiter>,
    /// Общий для форков: загрузка файла к сессии не привязана.
    uploads: Arc<attachments::UploadCache>,
    /// Общий для форков: значения `hif` от аккаунта не зависят.
    hif: Arc<hif::HifCache>,
    /// Общая для всех провайдеров с этим токеном, см. [`http::generation_gate`].
    generations: Arc<tokio::sync::Semaphore>,
}

impl DeepseekProvider {
    /// Взять состояние сессии под замок. Отравленный замок — ошибка
    /// провайдера, а не паника: семь мест повторяли это дословно.
    fn session(&self) -> AppResult<std::sync::MutexGuard<'_, SessionState>> {
        self.session_state
            .lock()
            .map_err(|_| AppError::Provider("Session state lock poisoned".to_string()))
    }

    pub fn new(
        config: &ProviderConfig,
        rate_limit_ms: u64,
        rate_limit_per_minute: u32,
        max_retries: i32,
    ) -> AppResult<Self> {
        // `read_timeout` (not `timeout`) so a stalled connection errors out
        // while a healthy long-lived SSE stream keeps flowing: it bounds the
        // gap *between* bytes, not the whole request. Короче сторожа простоя
        // хода: тогда причину назовёт провайдер, а не «нет данных 120 с».
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(crate::provider::provider_read_timeout())
            .build()?;

        let provider = Self {
            client,
            token: config.token.clone(),
            client_version: client::client_version(config.client_version.as_deref()),
            device_id: client::device_id(config.device_id.as_deref()),
            model: config.model.clone(),
            temperature: config.temperature,
            max_tokens: config.max_tokens,
            session_state: Mutex::new(SessionState::default()),
            rate_limit_ms,
            rate_limit_per_minute,
            max_retries,
            limiter: Arc::default(),
            uploads: Arc::default(),
            hif: Arc::default(),
            generations: http::generation_gate(&config.token),
        };

        debug_log::log(
            "provider.new",
            format!(
                "DeepSeek provider created; model={}, temperature={}, max_tokens={}, token_present={}",
                provider.model,
                provider.temperature,
                provider.max_tokens,
                !provider.token.is_empty()
            ),
        );

        Ok(provider)
    }

    /// Concrete fork: shares the reqwest client (connection pool is internally
    /// Arc'd) and all config, but starts from a clean session so the fork
    /// threads its own conversation. Kept concrete (not just the trait method)
    /// so tests can inspect the resulting session state.
    fn fork_session(&self) -> DeepseekProvider {
        DeepseekProvider {
            client: self.client.clone(),
            token: self.token.clone(),
            client_version: self.client_version.clone(),
            device_id: self.device_id.clone(),
            model: self.model.clone(),
            temperature: self.temperature,
            max_tokens: self.max_tokens,
            session_state: Mutex::new(SessionState::default()),
            rate_limit_ms: self.rate_limit_ms,
            rate_limit_per_minute: self.rate_limit_per_minute,
            max_retries: self.max_retries,
            limiter: Arc::clone(&self.limiter),
            uploads: Arc::clone(&self.uploads),
            hif: Arc::clone(&self.hif),
            generations: Arc::clone(&self.generations),
        }
    }

    /// Drive one completion request's SSE stream to the end, handing every
    /// text fragment to `on_text`. Owns everything `complete` and
    /// `complete_stream` used to duplicate verbatim: read-error session
    /// persistence, parent-id capture (persisted immediately so a cut
    /// stream keeps the thread id), the explicit finish signal, and
    /// DeepSeek's clean-EOF-means-stop convention. `log_tag` keeps the two
    /// callers' historical debug-event names apart
    /// (`completion.collect.*` / `completion.stream.*`).
    /// Send one completion and retry it when the provider answers 200 OK and
    /// then reports a rate limit inside the stream.
    ///
    /// The HTTP retry loop in `http.rs` cannot cover this: it only sees the
    /// status line, which is a perfectly good 200. Retrying is only safe while
    /// nothing has been emitted yet — past that point a retry would duplicate
    /// text the caller already streamed — so [`drive_completion_once`] only
    /// reports [`AppError::RateLimited`] when it produced no output.
    async fn drive_completion(
        &self,
        request: &CompletionRequest,
        log_tag: &str,
        own_wait: &OwnWait,
        mut on_text: impl FnMut(String) + Send,
    ) -> AppResult<Ending> {
        // Место держится весь ответ, с повторами и дописыванием: это одна генерация.
        if self.generations.available_permits() == 0 {
            debug_log::log(
                &format!("completion.{log_tag}.queued"),
                "another generation is running on this account",
            );
        }
        let _generation = own_wait
            .during(Arc::clone(&self.generations).acquire_owned())
            .await
            .map_err(|_| AppError::Provider("generation queue closed".to_string()))?;
        // Even with retries disabled, one wait-and-retry is worth it: a rate
        // limit is transient by definition.
        let max_attempts = http::attempts_for(self.max_retries).max(2);
        let mut attempt = 0usize;
        loop {
            match self
                .drive_completion_once(request, log_tag, own_wait, &mut on_text)
                .await
            {
                Err(AppError::RateLimited(message)) if attempt + 1 < max_attempts => {
                    attempt += 1;
                    let wait = Self::retry_backoff(attempt);
                    debug_log::log(
                        &format!("completion.{log_tag}.rate_limit_retry"),
                        format!(
                            "attempt={attempt}/{max_attempts} wait_ms={} reason={message}",
                            wait.as_millis()
                        ),
                    );
                    tracing::warn!("rate limited, retry {attempt}/{max_attempts} in {wait:?}");
                    own_wait.during(tokio::time::sleep(wait)).await;
                }
                // Лимит остаётся лимитом и снаружи: `/serve` отдаёт его как 429.
                other => return other,
            }
        }
    }

    /// Wrapper that books the reply into the session tally on every exit
    /// path: a torn stream still left its text in the server's branch.
    async fn drive_completion_once(
        &self,
        request: &CompletionRequest,
        log_tag: &str,
        own_wait: &OwnWait,
        on_text: &mut (impl FnMut(String) + Send),
    ) -> AppResult<Ending> {
        let mut reply_chars = 0usize;
        let result = self
            .stream_completion_once(request, log_tag, own_wait, on_text, &mut reply_chars)
            .await;
        self.add_session_tokens(crate::context::budget_tokens_for_chars(reply_chars));
        result
    }

    async fn stream_completion_once(
        &self,
        request: &CompletionRequest,
        log_tag: &str,
        own_wait: &OwnWait,
        on_text: &mut (impl FnMut(String) + Send),
        reply_chars: &mut usize,
    ) -> AppResult<Ending> {
        let (response, session_id) = own_wait.during(self.send_request(request)).await?;
        let retry_point = self.retry_point(&session_id)?;
        // Всё отданное наружу: продолжение начинается с его повтора.
        let mut delivered = String::new();
        let first = {
            let mut forward = |text: String| {
                delivered.push_str(&text);
                on_text(text);
            };
            self.read_reply(
                response,
                &session_id,
                None,
                log_tag,
                &mut forward,
                reply_chars,
            )
            .await
        };
        let mut read = match first {
            Err(AppError::RateLimited(message)) => {
                self.rewind_to(&retry_point)?;
                debug_log::log(
                    &format!("completion.{log_tag}.rewound"),
                    format!("parent_message_id={:?}", self.session()?.parent_message_id),
                );
                return Err(AppError::RateLimited(message));
            }
            other => other?,
        };
        // Лимит вывода — не конец: сервер дописывает свой ответ сам, одним
        // сообщением и без PoW. Не вышло — `length` уходит наверх, там
        // продолжат промптом.
        let mut continues = 0;
        while read.ending == Ending::Length && continues < MAX_NATIVE_CONTINUES {
            let Some(message_id) = read.message_id else {
                break;
            };
            continues += 1;
            let response = match own_wait
                .during(self.send_continue(&session_id, message_id))
                .await
            {
                Ok(response) => response,
                Err(error) => {
                    debug_log::log(
                        &format!("completion.{log_tag}.continue_failed"),
                        format!("attempt={continues} message_id={message_id} error={error}"),
                    );
                    break;
                }
            };
            debug_log::log(
                &format!("completion.{log_tag}.continue"),
                format!("attempt={continues}/{MAX_NATIVE_CONTINUES} message_id={message_id}"),
            );
            let mut skip = stream::SnapshotSkip::new(delivered.clone());
            // Снимок не считается в расход сессии: он уже посчитан.
            let mut snapshot_chars = 0usize;
            let mut forward = |text: String| {
                let fresh = skip.push(text);
                *reply_chars += fresh.chars().count();
                delivered.push_str(&fresh);
                on_text(fresh);
            };
            read = self
                .read_reply(
                    response,
                    &session_id,
                    Some(message_id),
                    log_tag,
                    &mut forward,
                    &mut snapshot_chars,
                )
                .await
                // Текст уже ушёл наружу: повтор всего запроса задвоил бы его.
                .map_err(|error| match error {
                    AppError::RateLimited(message) => AppError::Provider(message),
                    other => other,
                })?;
        }
        Ok(read.ending)
    }

    /// Прочитать поток ответа до конца. `parent_message_id` — id, известный до
    /// потока (у продолжения это сам дописываемый ответ).
    async fn read_reply(
        &self,
        response: reqwest::Response,
        session_id: &str,
        mut parent_message_id: Option<i64>,
        log_tag: &str,
        on_text: &mut (impl FnMut(String) + Send),
        reply_chars: &mut usize,
    ) -> AppResult<ReplyRead> {
        let session_id = session_id.to_string();
        let mut stream = response.bytes_stream();
        let mut sse = super::sse::SseLineBuffer::new();
        let mut text_bytes = 0usize;
        let mut think = stream::ThinkRouter::default();
        let mut ending = Ending::Stop;

        while let Some(chunk) = stream.next().await {
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(error) => {
                    // The server already advanced this session's message
                    // tree; persist the id we have so the next message
                    // threads onto it instead of forking onto an invisible
                    // branch.
                    let _ = self.mark_session_after_success(&session_id, parent_message_id);
                    debug_log::log(
                        &format!("completion.{log_tag}.error"),
                        format!(
                            "stream_read_error={error} parent_message_id={parent_message_id:?}"
                        ),
                    );
                    return Err(error.into());
                }
            };

            for line in sse.push_bytes(&chunk) {
                let Some(event) = stream::process_stream_line(&line) else {
                    // Отказ без метки JSON в заголовке: строка без `data:`.
                    if let Some(refusal) = stream::refusal_in_line(&line) {
                        return Err(refusal);
                    }
                    // Unrecognized lines are logged so protocol changes stay
                    // visible instead of silently dropping server events.
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        debug_log::log(&format!("completion.{log_tag}.skipped"), trimmed);
                    }
                    continue;
                };

                debug_log::log(&format!("completion.{log_tag}.line"), line.trim());

                // An in-stream error must not be mistaken for a normal end of
                // response. The server answers 200 OK, sends this frame, then
                // closes cleanly; treating that EOF as a stop turned an
                // explicit "rate limit reached" into an empty, silent success.
                if let Some(stream_error) = &event.error {
                    // Повтор после лимита идёт с той же точки сессии: отметка
                    // сдвинула бы родителя и пометила промпт отправленным.
                    let retryable = stream_error.is_rate_limit() && text_bytes == 0;
                    if !retryable {
                        let _ = self.mark_session_after_success(&session_id, parent_message_id);
                    }
                    debug_log::log(
                        &format!("completion.{log_tag}.provider_error"),
                        format!(
                            "finish_reason={:?} rate_limit={} text_bytes={text_bytes} content={:?}",
                            stream_error.finish_reason,
                            stream_error.is_rate_limit(),
                            stream_error.content
                        ),
                    );
                    // Retryable only before any text reached the caller;
                    // otherwise a retry would duplicate what was streamed.
                    if retryable {
                        return Err(AppError::RateLimited(stream_error.message()));
                    }
                    return Err(AppError::Provider(stream_error.message()));
                }

                if event.parent_message_id.is_some() {
                    parent_message_id = event.parent_message_id;
                    debug_log::log(
                        &format!("completion.{log_tag}.parent"),
                        format!("parent_message_id={:?}", parent_message_id),
                    );
                    // Persist immediately — if the stream is cut after this,
                    // the thread id is already saved.
                    let _ = self.mark_session_after_success(&session_id, parent_message_id);
                }
                if event.incomplete {
                    ending = Ending::Length;
                    debug_log::log(
                        &format!("completion.{log_tag}.incomplete"),
                        format!("output limit reached text_bytes={text_bytes}"),
                    );
                }
                let text = think.route(&event);
                if !text.is_empty() {
                    debug_log::log(
                        &format!("completion.{log_tag}.chunk"),
                        format!("text_chunk={}", text),
                    );
                    text_bytes += text.len();
                    *reply_chars += text.chars().count();
                    on_text(text);
                } else if event.text.is_some() || !event.fragments.is_empty() {
                    // Рассуждение копится: пустой кусок держит таймаут простоя.
                    on_text(String::new());
                }
                if event.finished {
                    debug_log::log(
                        &format!("completion.{log_tag}.done"),
                        "received explicit finish signal",
                    );
                    flush_thinking(&mut think, on_text, reply_chars);
                    self.mark_session_after_success(&session_id, parent_message_id)?;
                    return Ok(ReplyRead {
                        ending,
                        message_id: parent_message_id,
                    });
                }
            }
        }

        // JSON-отказ приходит одной строкой без перевода строки и остаётся в буфере.
        if let Some(refusal) = sse.finish().as_deref().and_then(stream::refusal_in_line) {
            return Err(refusal);
        }
        flush_thinking(&mut think, on_text, reply_chars);
        self.mark_session_after_success(&session_id, parent_message_id)?;
        // DeepSeek's web endpoint routinely finishes a response by just
        // closing the connection — no `data: [DONE]`, no status event. A
        // cleanly terminated chunked body is a deliberate server-side close,
        // so treat it as a normal stop; a severed connection surfaces as a
        // read error in the loop above, never as clean EOF.
        debug_log::log(
            &format!("completion.{log_tag}.eof"),
            format!(
                "clean EOF treated as {}. session_id={session_id} parent_message_id={parent_message_id:?} text_bytes={text_bytes}",
                ending.finish_reason()
            ),
        );
        Ok(ReplyRead {
            ending,
            message_id: parent_message_id,
        })
    }
}

/// Как часто слать пустой кусок, пока провайдер ждёт сам себя.
const PULSE_EVERY: Duration = Duration::from_secs(20);

/// Дольше этого пульс не держит ход: бесконечные повторы при
/// `max_retries = -1` всё равно кончатся сторожем простоя.
const PULSE_LIMIT: Duration = Duration::from_secs(600);

/// Поднят, пока провайдер ждёт сам себя: сессия, PoW, файлы, ограничитель,
/// пауза перед повтором. Чтение ответа сюда не входит — его стережёт сторож.
#[derive(Default)]
struct OwnWait(std::sync::atomic::AtomicBool);

impl OwnWait {
    async fn during<T>(&self, work: impl std::future::Future<Output = T>) -> T {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
        let out = work.await;
        self.0.store(false, std::sync::atomic::Ordering::Relaxed);
        out
    }

    fn active(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// Пустой кусок раз в [`PULSE_EVERY`], пока поднят `own_wait`, но не дольше
/// [`PULSE_LIMIT`]. Кончается, только когда получателя больше нет.
async fn pulse(tx: &tokio::sync::mpsc::UnboundedSender<CompletionChunk>, own_wait: &OwnWait) {
    let mut tick = tokio::time::interval(PULSE_EVERY);
    tick.tick().await;
    let started = tokio::time::Instant::now();
    loop {
        tick.tick().await;
        if tx.is_closed() {
            return;
        }
        if !own_wait.active() || started.elapsed() >= PULSE_LIMIT {
            continue;
        }
        let beat = CompletionChunk {
            content: String::new(),
            tool_calls: Vec::new(),
            finish_reason: None,
            usage: None,
        };
        if tx.send(beat).is_err() {
            return;
        }
    }
}

/// Сколько раз подряд просить сервер дописать ответ.
const MAX_NATIVE_CONTINUES: u32 = 3;

/// Итог чтения одного потока.
struct ReplyRead {
    ending: Ending,
    /// Id ответа ассистента — его и просят продолжить.
    message_id: Option<i64>,
}

/// Чем кончился ответ.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ending {
    Stop,
    /// Сервер отметил ответ `INCOMPLETE`: упёрся в лимит вывода.
    Length,
}

impl Ending {
    fn finish_reason(self) -> &'static str {
        match self {
            Ending::Stop => "stop",
            Ending::Length => "length",
        }
    }
}

/// Конец потока: рассуждение, так и не сменившееся ответом, отдать ответом.
fn flush_thinking(
    think: &mut stream::ThinkRouter,
    on_text: &mut (impl FnMut(String) + Send),
    reply_chars: &mut usize,
) {
    let rest = think.finish();
    if !rest.is_empty() {
        *reply_chars += rest.chars().count();
        on_text(rest);
    }
}

#[async_trait]
impl LLMProvider for DeepseekProvider {
    async fn list_models(&self) -> AppResult<Vec<String>> {
        // У веб-API нет списка моделей: режимы собираются из id (см. `mode`).
        Ok(mode::LISTED_MODELS
            .iter()
            .map(|id| id.to_string())
            .collect())
    }

    async fn complete(&self, request: CompletionRequest) -> AppResult<CompletionResponse> {
        let mut content = String::new();
        let ending = self
            .drive_completion(&request, "collect", &OwnWait::default(), |text| {
                content.push_str(&text)
            })
            .await?;
        // Ошибки уже ушли наверх; остаётся штатный конец или обрыв по лимиту.
        Ok(CompletionResponse {
            content,
            finish_reason: Some(ending.finish_reason().to_string()),
            usage: None,
        })
    }

    async fn complete_stream(
        &self,
        request: CompletionRequest,
        tx: tokio::sync::mpsc::UnboundedSender<CompletionChunk>,
    ) -> AppResult<()> {
        let own_wait = OwnWait::default();
        let drive = self.drive_completion(&request, "stream", &own_wait, |text| {
            let _ = tx.send(CompletionChunk {
                content: text,
                tool_calls: Vec::new(),
                finish_reason: None,
                usage: None,
            });
        });
        // Пульс бьёт только в наших ожиданиях: тишину в ответе ловит сторож.
        let ending = tokio::select! {
            biased;
            ending = drive => ending?,
            () = pulse(&tx, &own_wait) => return Ok(()),
        };
        // A read error has already propagated above without a stop chunk,
        // which the runner treats as a failed turn.
        let _ = tx.send(CompletionChunk {
            content: String::new(),
            tool_calls: Vec::new(),
            finish_reason: Some(ending.finish_reason().to_string()),
            usage: None,
        });
        Ok(())
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn accepts_attachment(&self, path: &std::path::Path) -> bool {
        attachments::uploadable(path)
    }

    fn keeps_server_side_history(&self) -> bool {
        // `build_prompt` sends only the tail after the last assistant message;
        // the branch itself lives on the server (`session.rs`).
        true
    }

    fn session_tokens(&self) -> Option<u32> {
        // What this session was actually fed, which after a reset is far less
        // than the local history — the number the compaction ladder needs.
        self.session_tokens_used()
    }

    fn fork(&self) -> Arc<dyn LLMProvider> {
        // A fork is still DeepSeek: fresh session, same server-side history.
        Arc::new(self.fork_session())
    }

    async fn reset(&self) -> AppResult<()> {
        let mut state = self.session()?;
        *state = SessionState::default();
        Ok(())
    }

    async fn discard_remote_session(&self) -> AppResult<()> {
        // Take the id and clear local state first — even if the delete call
        // fails, this instance must not keep threading onto the old session.
        let session_id = {
            let mut state = self.session()?;
            let id = state.session_id.take();
            *state = SessionState::default();
            id
        };
        if let Some(id) = session_id {
            deletions::enqueue(id, Arc::new(self.fork_session()));
        }
        Ok(())
    }

    async fn fetch_remote_session_messages(&self, session_id: &str) -> AppResult<Vec<ChatMessage>> {
        self.fetch_remote_history(session_id).await
    }

    fn session_identity(&self) -> Option<(String, Option<i64>)> {
        let state = self.session_state.lock().ok()?;
        state
            .session_id
            .clone()
            .map(|id| (id, state.parent_message_id))
    }

    async fn check_session(&self, session_id: &str) -> crate::provider::SessionLiveness {
        use crate::provider::SessionLiveness;
        // `chat/history_messages` is the cheapest existing endpoint that
        // touches a specific session id. Deliberately the *biz_data* call and
        // not `fetch_remote_history`: liveness must not hinge on the message
        // array being parsed, or a wire-shape change again reads as "the
        // session is gone" — which is exactly how the dead `chat/history`
        // presented (200 OK + the site's HTML shell, see BUGS.md).
        match self.fetch_remote_history_biz(session_id).await {
            Ok(_) => SessionLiveness::Alive,
            // The API answered about this very session and refused it
            // (`biz_code != 0`, e.g. "invalid chat session id"). Only this
            // branch is evidence that the session is gone.
            Err(stream::HistoryError::SessionRefused(reason)) => {
                debug_log::log(
                    "session.alive",
                    format!("session {session_id} refused by the API: {reason}"),
                );
                SessionLiveness::Gone(reason)
            }
            // Everything else — network, non-2xx, HTML, an expired token —
            // leaves the session's state unknown. Reporting "gone" here is
            // what wiped healthy links off disk.
            Err(error) => {
                let reason = AppError::from(error).to_string();
                debug_log::log(
                    "session.alive",
                    format!("session {session_id} could not be checked: {reason}"),
                );
                SessionLiveness::Unknown(reason)
            }
        }
    }

    async fn adopt_session(
        &self,
        session_id: &str,
        parent_message_id: Option<i64>,
    ) -> AppResult<()> {
        let mut state = self.session()?;
        state.session_id = Some(session_id.to_string());
        state.parent_message_id = parent_message_id;
        // The remote thread already has the system prompt/history from
        // whatever session created it — resending it would duplicate context.
        state.system_sent_for_session = true;
        // Какой промпт у той сессии, отсюда не узнать: первая отправка дошлёт текущий.
        state.held_system_prompt = None;
        state.pending_system_prompt = None;
        // How much that thread already holds is unknowable from here, so the
        // meter says so and callers fall back to the local history.
        state.session_tokens = None;
        debug_log::log(
            "session.adopt",
            format!("resumed session_id={session_id} parent_message_id={parent_message_id:?}"),
        );
        Ok(())
    }

    async fn list_remote_sessions(&self) -> AppResult<Vec<RemoteSessionInfo>> {
        let sessions = self.fetch_remote_sessions(None).await?;
        Ok(sessions
            .into_iter()
            .map(|s| {
                // The API reports epoch time; guard against seconds vs millis.
                let secs = if s.updated_at > 1_000_000_000_000 {
                    s.updated_at / 1000
                } else {
                    s.updated_at
                };
                RemoteSessionInfo {
                    id: s.id,
                    title: s.title.unwrap_or_else(|| "(untitled)".to_string()),
                    updated_at: chrono::DateTime::from_timestamp(secs, 0).map(|dt| dt.to_rfc3339()),
                }
            })
            .collect())
    }

    async fn delete_remote_session_by_id(&self, session_id: &str) -> AppResult<()> {
        self.delete_remote_session(session_id).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ProviderConfig, ProviderKind};
    use crate::provider::prompt::SystemDelivery;

    fn provider() -> DeepseekProvider {
        // Builds a reqwest client only — no network, no token needed.
        let config = ProviderConfig {
            kind: ProviderKind::Deepseek,
            token: String::new(),
            model: "deepseek-chat".to_string(),
            base_url: None,
            temperature: 0.0,
            max_tokens: 128,
            client_version: None,
            device_id: None,
        };
        DeepseekProvider::new(&config, 0, 0, 0).expect("client builds")
    }

    /// Лимит у DeepSeek на аккаунт: форк обязан стоять в той же очереди.
    #[test]
    fn forks_share_one_rate_limiter() {
        let parent = provider();
        let fork = parent.fork_session();
        assert!(Arc::ptr_eq(&parent.limiter, &fork.limiter));
    }

    /// Через настоящий `auth_headers`: тест поймает и выпавший вызов, и
    /// заголовок, перезаписанный позже.
    #[test]
    fn requests_carry_the_live_web_client_identity() {
        let headers = provider().auth_headers().unwrap();
        assert_eq!(headers["x-client-platform"], "web");
        assert_eq!(headers["x-client-version"], "2.10.2");
        assert!(headers.contains_key("x-client-timezone-offset"));
        assert!(!headers.contains_key("x-device-id"), "no device configured");
        assert_eq!(headers["x-client-bundle-id"], "com.deepseek.chat");
        assert_eq!(headers["x-client-locale"], "en_US");
        assert_eq!(headers["sec-fetch-site"], "same-origin");
        assert_eq!(headers["accept-encoding"], "gzip, deflate, br, zstd");
        assert!(headers.contains_key("sec-ch-ua"));
        // Chrome не шлёт ни того, ни другого: оба остались от клиента Android.
        assert!(!headers.contains_key("accept-charset"));
        assert!(!headers.contains_key("host"));
    }

    /// TUI, `/serve` и шлюз строят провайдеров порознь, а аккаунт у них один.
    #[test]
    fn providers_with_one_token_share_one_generation() {
        let config = |token: &str| ProviderConfig {
            token: token.to_string(),
            ..ProviderConfig::default()
        };
        let tui = DeepseekProvider::new(&config("gate-test-a"), 0, 0, 0).unwrap();
        let serve = DeepseekProvider::new(&config("gate-test-a"), 0, 0, 0).unwrap();
        let other = DeepseekProvider::new(&config("gate-test-b"), 0, 0, 0).unwrap();
        assert!(Arc::ptr_eq(&tui.generations, &serve.generations));
        assert!(Arc::ptr_eq(
            &tui.generations,
            &tui.fork_session().generations
        ));
        assert!(!Arc::ptr_eq(&tui.generations, &other.generations));
        assert_eq!(tui.generations.available_permits(), 1);
    }

    /// 2026-12-14: без устройства DeepSeek закрывал сессию владельца и в браузере.
    #[test]
    fn a_configured_device_reaches_every_request() {
        let config = ProviderConfig {
            device_id: Some(" 0f8fad5b-d9cb-469f-a165-70867728950e ".to_string()),
            ..ProviderConfig::default()
        };
        let provider = DeepseekProvider::new(&config, 0, 0, 0).unwrap();
        let headers = provider.fork_session().auth_headers().unwrap();
        assert_eq!(
            headers["x-device-id"],
            "0f8fad5b-d9cb-469f-a165-70867728950e"
        );
        assert_eq!(headers["x-device-model"], "");
    }

    #[test]
    fn a_device_id_that_is_not_a_uuid_is_not_sent() {
        let config = ProviderConfig {
            device_id: Some("my-laptop".to_string()),
            ..ProviderConfig::default()
        };
        let headers = DeepseekProvider::new(&config, 0, 0, 0)
            .unwrap()
            .auth_headers()
            .unwrap();
        assert!(!headers.contains_key("x-device-id"));
    }

    #[test]
    fn a_configured_client_version_reaches_the_wire() {
        let config = ProviderConfig {
            client_version: Some("2.7.3".to_string()),
            ..ProviderConfig::default()
        };
        let headers = DeepseekProvider::new(&config, 0, 0, 0)
            .unwrap()
            .auth_headers()
            .unwrap();
        assert_eq!(headers["x-client-version"], "2.7.3");
    }

    /// Живые прогоны 2026-12-14: лимит в потоке после события `parent`, повтор
    /// уходил с id отклонённого ответа и получал `invalid message id (biz_code 26)`.
    #[test]
    fn a_rate_limit_retry_starts_from_where_the_request_left() {
        let p = provider();
        {
            let mut s = p.session_state.lock().unwrap();
            s.session_id = Some("sess-1".to_string());
            s.parent_message_id = Some(2);
            s.system_sent_for_session = false;
            s.pending_system_prompt = Some("SYS".to_string());
        }
        let point = p.retry_point("sess-1").unwrap();
        // Поток успел прислать id нового ответа, затем — отказ по лимиту.
        p.mark_session_after_success("sess-1", Some(4)).unwrap();
        p.rewind_to(&point).unwrap();
        let s = p.session_state.lock().unwrap();
        assert_eq!(s.parent_message_id, Some(2));
        assert!(
            !s.system_sent_for_session,
            "the prompt never reached the model"
        );
        assert_eq!(s.pending_system_prompt.as_deref(), Some("SYS"));
        assert_eq!(s.held_system_prompt, None);
    }

    #[test]
    fn a_rewind_never_touches_a_different_session() {
        let p = provider();
        p.session_state.lock().unwrap().session_id = Some("old".to_string());
        let point = p.retry_point("old").unwrap();
        {
            let mut s = p.session_state.lock().unwrap();
            s.session_id = Some("new".to_string());
            s.parent_message_id = Some(9);
        }
        p.rewind_to(&point).unwrap();
        assert_eq!(p.session_state.lock().unwrap().parent_message_id, Some(9));
    }

    #[test]
    fn parent_id_persists_once_recorded_and_survives_empty_marks() {
        let p = provider();
        p.session_state.lock().unwrap().session_id = Some("sess-1".to_string());

        // A message id seen mid-stream is recorded immediately.
        p.mark_session_after_success("sess-1", Some(42)).unwrap();
        {
            let s = p.session_state.lock().unwrap();
            assert_eq!(s.parent_message_id, Some(42));
            assert!(s.system_sent_for_session);
        }

        // A later mark with no new id (clean end, or interrupted stream) must
        // NOT clobber the recorded thread id — this is exactly what keeps an
        // abnormally-ended turn from forking the conversation onto a branch the
        // web UI never shows.
        p.mark_session_after_success("sess-1", None).unwrap();
        assert_eq!(p.session_state.lock().unwrap().parent_message_id, Some(42));
    }

    #[test]
    fn fork_has_independent_session_state() {
        let parent = provider();
        parent.session_state.lock().unwrap().session_id = Some("parent-sess".to_string());
        parent
            .mark_session_after_success("parent-sess", Some(42))
            .unwrap();

        // The fork must NOT inherit the parent's session/thread id — otherwise
        // two parallel conversations would corrupt each other's message tree.
        let forked = parent.fork_session();
        {
            let s = forked.session_state.lock().unwrap();
            assert_eq!(s.session_id, None);
            assert_eq!(s.parent_message_id, None);
            assert!(!s.system_sent_for_session);
        }
        // And mutating the fork must not touch the parent.
        forked.session_state.lock().unwrap().session_id = Some("fork-sess".to_string());
        assert_eq!(
            parent.session_state.lock().unwrap().session_id.as_deref(),
            Some("parent-sess")
        );
    }

    #[test]
    fn mark_ignores_a_stale_session_id() {
        let p = provider();
        {
            let mut s = p.session_state.lock().unwrap();
            s.session_id = Some("current".to_string());
            s.parent_message_id = Some(7);
        }
        // A late event referring to a previous/reset session must not rewrite
        // the current session's thread id.
        p.mark_session_after_success("old-session", Some(999))
            .unwrap();
        assert_eq!(p.session_state.lock().unwrap().parent_message_id, Some(7));
    }

    #[test]
    fn session_identity_none_before_any_turn() {
        let p = provider();
        assert_eq!(p.session_identity(), None);
    }

    #[test]
    fn session_identity_reflects_live_session_state() {
        let p = provider();
        p.session_state.lock().unwrap().session_id = Some("sess-1".to_string());
        p.mark_session_after_success("sess-1", Some(42)).unwrap();
        assert_eq!(p.session_identity(), Some(("sess-1".to_string(), Some(42))));
    }

    #[tokio::test]
    async fn adopt_session_sets_identity_and_skips_resending_history() {
        let p = provider();
        p.adopt_session("resumed-sess", Some(17)).await.unwrap();
        let s = p.session_state.lock().unwrap();
        assert_eq!(s.session_id.as_deref(), Some("resumed-sess"));
        assert_eq!(s.parent_message_id, Some(17));
        // Must be true — otherwise the next turn would resend the system
        // prompt + local history into a thread that already has them.
        assert!(s.system_sent_for_session);
    }

    fn plan(p: &DeepseekProvider, system_prompt: &str) -> SystemDelivery {
        p.session_state
            .lock()
            .unwrap()
            .plan_system_delivery(system_prompt)
    }

    /// Скилл включили посреди беседы: сервер держит старый промпт, и новый
    /// уходит один раз. Тот же промпт не досылается повторно.
    #[test]
    fn a_changed_system_prompt_is_resent_once_the_server_holds_the_old_one() {
        let p = provider();
        p.session_state.lock().unwrap().session_id = Some("sess".to_string());
        assert_eq!(plan(&p, "A"), SystemDelivery::Fresh);
        p.mark_session_after_success("sess", Some(1)).unwrap();

        assert_eq!(plan(&p, "A"), SystemDelivery::Held, "unchanged: tail only");
        assert!(matches!(plan(&p, "B"), SystemDelivery::Changed(_)));
        p.mark_session_after_success("sess", Some(2)).unwrap();
        assert_eq!(plan(&p, "B"), SystemDelivery::Held, "delivered once");
    }

    /// Сервер не принял сообщение — значит, новой версии у него нет, и
    /// следующая отправка обязана повторить её.
    #[test]
    fn an_unconfirmed_update_is_not_counted_as_delivered() {
        let p = provider();
        p.session_state.lock().unwrap().session_id = Some("sess".to_string());
        plan(&p, "A");
        p.mark_session_after_success("sess", Some(1)).unwrap();

        assert!(matches!(plan(&p, "B"), SystemDelivery::Changed(_)));
        // Отправка упала до ответа сервера: mark не вызывался.
        assert!(matches!(plan(&p, "B"), SystemDelivery::Changed(_)));
    }

    /// У подхваченной сессии промпт неизвестен (скилл могли включить между
    /// запусками): первая отправка досылает текущий, дальше он известен.
    #[tokio::test]
    async fn an_adopted_session_resends_the_prompt_once() {
        let p = provider();
        p.adopt_session("resumed", Some(17)).await.unwrap();
        assert!(matches!(plan(&p, "A"), SystemDelivery::Changed(_)));
        p.mark_session_after_success("resumed", Some(18)).unwrap();
        assert_eq!(plan(&p, "A"), SystemDelivery::Held);
    }

    /// The counter's own arithmetic. The send path that feeds it needs the
    /// network, so what is checked here is the accounting, not the wiring.
    #[tokio::test]
    async fn the_session_tally_grows_with_what_is_sent_and_zeroes_on_reset() {
        let p = provider();
        assert_eq!(p.session_tokens(), Some(0), "nothing sent yet");

        p.add_session_tokens(crate::context::budget_tokens(&"x".repeat(300)));
        p.add_session_tokens(crate::context::budget_tokens(&"y".repeat(600)));
        assert_eq!(
            p.session_tokens(),
            Some(300),
            "100 for the prompt, 200 back"
        );

        p.reset().await.unwrap();
        assert_eq!(
            p.session_tokens(),
            Some(0),
            "a fresh session means the server forgot; so must the meter"
        );
    }

    #[test]
    fn a_fork_starts_its_tally_at_zero() {
        let parent = provider();
        parent.add_session_tokens(1_000);

        // A fork is a different session — it inherits nothing to account for.
        let forked = parent.fork_session();
        assert_eq!(forked.session_tokens(), Some(0));
        assert_eq!(
            parent.session_tokens(),
            Some(1_000),
            "and the parent's own tally is untouched"
        );
    }

    #[tokio::test]
    async fn an_adopted_session_reports_an_unknown_tally() {
        let p = provider();
        p.adopt_session("resumed-sess", Some(17)).await.unwrap();
        // Zero would claim the resumed thread is empty and keep rung 2 asleep
        // forever; `None` sends the caller back to the local history.
        assert_eq!(p.session_tokens(), None);
        p.add_session_tokens(500);
        assert_eq!(
            p.session_tokens(),
            None,
            "unknown plus a known send is still unknown"
        );
    }
}
