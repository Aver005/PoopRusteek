//! Shared streaming collector for the main agent loop and headless
//! sub-agents. Owns the one tricky invariant both had copy-pasted: the
//! provider stream must run in its **own task** so the idle timeout races
//! the live network — awaiting `complete_stream` inline would buffer the
//! whole response before the first chunk was read (no visible streaming),
//! and a stalled connection (open socket, no bytes) would hang the turn
//! with the timeout never firing.
//!
//! The collector reports *what happened* ([`StreamEnd`]) and leaves the
//! interpretation to the caller: the main loop treats a completed-but-
//! stopless stream as a provider error (with a tool-call salvage path),
//! while a sub-agent deliberately does not.

use crate::provider::failure::FailureClass;
use crate::provider::{CompletionRequest, LLMProvider, ToolCall};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::mpsc;

/// How long a stream may stay silent before the turn is cancelled, unless
/// `[agent] stream_idle_timeout_secs` says otherwise.
pub const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(120);

/// The silence limit in force: a local model reading a long prompt sends
/// nothing for minutes, so the config may raise it for the whole process.
static IDLE_TIMEOUT_SECS: AtomicU64 = AtomicU64::new(STREAM_IDLE_TIMEOUT.as_secs());

/// Set the silence limit for this process. `0` keeps the current one.
pub fn set_idle_timeout(secs: u64) {
    if secs > 0 {
        IDLE_TIMEOUT_SECS.store(secs, Ordering::Relaxed);
    }
}

/// The silence limit every stream reader uses.
pub fn idle_timeout() -> Duration {
    Duration::from_secs(IDLE_TIMEOUT_SECS.load(Ordering::Relaxed))
}

/// Ожидание первого байта в новом чате: загрузка модели и короткий промпт.
pub const FIRST_TOKEN_BASE: Duration = Duration::from_secs(180);
/// Надбавка на каждую тысячу токенов промпта: чтение не медленнее 250 токенов в секунду.
pub const FIRST_TOKEN_PER_1K_TOKENS: Duration = Duration::from_secs(4);
/// Дольше этого первого байта не ждём, как бы ни был велик промпт.
pub const FIRST_TOKEN_CAP: Duration = Duration::from_secs(30 * 60);

/// Сколько ждать первого байта ответа на промпт такого размера. Пока сервер
/// читает промпт, он молчит; меньше обычного срока тишины не бывает.
pub fn first_token_timeout(prompt_tokens: u32) -> Duration {
    let reading = FIRST_TOKEN_PER_1K_TOKENS.mul_f64(f64::from(prompt_tokens) / 1000.0);
    (FIRST_TOKEN_BASE + reading)
        .min(FIRST_TOKEN_CAP)
        .max(idle_timeout())
}

/// Hard cap on the accumulated stream text. Real turns are bounded by
/// `max_tokens` (tens of KB); this only exists so a broken or hostile
/// provider looping forever can't grow the buffer without bound (the
/// foreground shell tool has the same kind of cap at 1 MiB).
pub const MAX_STREAM_BYTES: usize = 8 * 1024 * 1024;

/// Сколько ждать задачу стрима после терминального куска: ответ уже целиком
/// у нас, и шлюз, держащий соединение открытым, не должен вешать ход.
pub(crate) const AFTER_STOP_GRACE: Duration = Duration::from_secs(5);

/// Текст для человека и модели: сколько молчал поток.
pub fn idle_timeout_message() -> String {
    silence_message(idle_timeout())
}

/// То же для любого срока; `IdleTimeout` несёт свой.
pub fn silence_message(waited: Duration) -> String {
    format!("no data from the provider for {}s", waited.as_secs())
}

/// Текст ошибки: поток перерос [`MAX_STREAM_BYTES`] и оборван.
pub fn oversized_stream_message() -> String {
    format!(
        "stream exceeded {} MiB without finishing — aborted",
        MAX_STREAM_BYTES / (1024 * 1024)
    )
}

/// How the spawned `complete_stream` task ended.
pub enum StreamEnd {
    /// Ничего не пришло за отведённый срок (до первого байта — [`first_token_timeout`],
    /// потом [`idle_timeout`]); задача стрима снята. Внутри — сколько ждали.
    IdleTimeout(Duration),
    /// The provider task returned `Ok(())`. Note this alone does not mean a
    /// well-formed response — check [`StreamOutcome::got_stop`].
    Completed,
    /// The provider task returned an error (stringified).
    ProviderError(String),
    /// The spawned task itself failed to join (panic or external abort).
    TaskFailed(String),
}

pub struct StreamOutcome {
    /// Everything accumulated from the stream, tool-call syntax included.
    pub text: String,
    /// Whether any chunk carried a `finish_reason` — the provider's explicit
    /// end-of-turn marker, as opposed to the channel just closing. Any reason
    /// counts: `length` and `content_filter` end the turn just as definitely
    /// as `stop`, they just end it with something to say about it.
    pub got_stop: bool,
    /// Вызовы, пришедшие родным протоколом. Собирает их протокол — сюда они
    /// попадают только целыми.
    pub tool_calls: Vec<ToolCall>,
    /// Терминальная причина, как её назвал провайдер. `None` — стрим закрылся
    /// сам, без неё.
    pub stop_reason: Option<String>,
    pub end: StreamEnd,
    /// Тип отказа провайдера, если `end` — `ProviderError` и тип известен.
    pub failure: Option<StreamFailure>,
    /// Расход, который сообщил сервер; OpenAI шлёт его отдельным чанком после stop.
    pub usage: Option<crate::provider::Usage>,
}

/// Класс отказа и просьба подождать: то, что теряет `ProviderError(String)`.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamFailure {
    pub class: FailureClass,
    pub retry_after: Option<Duration>,
}

impl StreamFailure {
    fn of(error: &crate::error::AppError) -> Option<Self> {
        Some(Self {
            class: error.failure_class()?,
            retry_after: error.retry_after(),
        })
    }
}

/// Как понимать конец стрима. Что с этим делать — дело цикла: главный считает
/// обрыв без stop ошибкой (и пытается спасти вызов), суб-агент — нет.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamVerdict {
    /// Закрылся штатно, со stop-сигналом.
    Ok,
    /// Закрылся штатно, но не по своей воле: кончились токены (`length`),
    /// сработал фильтр. Ответ есть и он годен — просто неполный.
    Finished(String),
    /// Данных не было [`idle_timeout`].
    IdleTimeout,
    /// Закрылся чисто, но без stop — провайдер ушёл посреди ответа.
    ClosedWithoutStop,
    /// Провайдер или задача стрима отдали ошибку, и stop не пришёл.
    Failed(String),
}

impl StreamOutcome {
    /// Свести `end` и `got_stop` в один разбор. Оба цикла читали эти два
    /// поля вручную и по-разному раскладывали одни и те же четыре случая.
    pub fn verdict(&self) -> StreamVerdict {
        match &self.end {
            StreamEnd::IdleTimeout(_) => StreamVerdict::IdleTimeout,
            // Терминальная причина пришла — значит ответ дописан, а ошибка
            // догнала уже после. `tool_calls`/`tool_use` — такой же штатный
            // конец, как `stop`: так OpenAI и Anthropic заканчивают ход с
            // вызовом инструмента. Обрыв — только `length` и фильтры: текст
            // сохраняем, но говорим о нём.
            _ if self.got_stop => match self.stop_reason.as_deref() {
                Some("stop" | "tool_calls" | "tool_use") | None => StreamVerdict::Ok,
                Some(other) => StreamVerdict::Finished(other.to_string()),
            },
            StreamEnd::Completed => StreamVerdict::ClosedWithoutStop,
            StreamEnd::ProviderError(error) => StreamVerdict::Failed(error.clone()),
            StreamEnd::TaskFailed(error) => StreamVerdict::Failed(error.clone()),
        }
    }
}

/// Run `provider.complete_stream(request)` to completion, accumulating the
/// streamed text. `on_progress` is invoked with the full accumulated text
/// after every non-empty chunk — the main loop derives visible deltas from
/// it; headless callers pass a no-op closure.
pub async fn collect_stream(
    provider: &Arc<dyn LLMProvider>,
    request: CompletionRequest,
    on_progress: impl FnMut(&str),
) -> StreamOutcome {
    let waits = Waits {
        first: first_token_timeout(request.estimated_prompt_tokens()),
        idle: idle_timeout(),
        after_stop: AFTER_STOP_GRACE,
    };
    collect(provider, request, on_progress, waits).await
}

/// Сроки одного стрима: до первого куска, между кусками и после stop.
#[derive(Clone, Copy)]
struct Waits {
    first: Duration,
    idle: Duration,
    after_stop: Duration,
}

async fn collect(
    provider: &Arc<dyn LLMProvider>,
    request: CompletionRequest,
    mut on_progress: impl FnMut(&str),
    waits: Waits,
) -> StreamOutcome {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let stream_provider = Arc::clone(provider);
    // Гард, а не голый хэндл: отменённый ход роняет этот future, и задача
    // стрима умирает с ним, а не дочитывает ответ сиротой. Ранние `return` тоже.
    // Отдельная задача теряет чат хода; шлюзу он нужен, чтобы положить шов в свой чат.
    let chat = crate::gateway::handle::current_chat();
    let mut stream_task = crate::util::AbortOnDrop::spawn(async move {
        let call = stream_provider.complete_stream(request, tx);
        match chat {
            Some(chat) => crate::gateway::handle::with_chat(chat, call).await,
            None => call.await,
        }
    });

    let mut text = String::new();
    let mut got_stop = false;
    let mut stop_reason: Option<String> = None;
    let mut tool_calls: Vec<ToolCall> = Vec::new();
    // Аргументы вызовов считаются в тот же потолок, что и текст: иначе
    // сломанный эндпоинт мог бы лить их без границы.
    let mut tool_call_bytes = 0usize;
    let mut usage = None;
    let mut heard = false;
    loop {
        let wait = if heard { waits.idle } else { waits.first };
        match tokio::time::timeout(wait, rx.recv()).await {
            Err(_) => {
                return StreamOutcome {
                    text,
                    got_stop,
                    tool_calls,
                    stop_reason,
                    end: StreamEnd::IdleTimeout(wait),
                    failure: None,
                    usage,
                };
            }
            Ok(None) => break,
            Ok(Some(chunk)) => {
                heard = true;
                if chunk.usage.is_some() {
                    usage = chunk.usage;
                }
                if !chunk.content.is_empty() {
                    text.push_str(&chunk.content);
                    if text.len() > MAX_STREAM_BYTES {
                        return StreamOutcome {
                            text,
                            got_stop,
                            tool_calls,
                            stop_reason,
                            end: StreamEnd::ProviderError(oversized_stream_message()),
                            failure: None,
                            usage,
                        };
                    }
                    on_progress(&text);
                }
                if !chunk.tool_calls.is_empty() {
                    tool_call_bytes += chunk
                        .tool_calls
                        .iter()
                        .map(|call| call.arguments.to_string().len())
                        .sum::<usize>();
                    tool_calls.extend(chunk.tool_calls);
                    if tool_call_bytes > MAX_STREAM_BYTES {
                        // Вызовы выбрасываем: иначе ветка спасения в цикле
                        // взяла бы ровно тот аргумент, который мы только что
                        // признали безразмерным, и исполнила бы его.
                        return StreamOutcome {
                            text,
                            got_stop,
                            tool_calls: Vec::new(),
                            stop_reason,
                            end: StreamEnd::ProviderError(format!(
                                "tool-call arguments exceeded {} MiB — aborted",
                                MAX_STREAM_BYTES / (1024 * 1024)
                            )),
                            failure: None,
                            usage,
                        };
                    }
                }
                // Любая причина завершает ход: `length` и `content_filter`
                // — такой же конец, как `stop`, и терять из-за них уже
                // полученный текст незачем.
                if let Some(reason) = chunk.finish_reason {
                    got_stop = true;
                    stop_reason = Some(reason);
                    break;
                }
            }
        }
    }

    // A closed channel without a "stop" chunk usually means the provider
    // bailed mid-stream — the task's own result says how.
    // После stop ответ уже собран: зависшую задачу погасит гард.
    let joined = if got_stop {
        tokio::time::timeout(waits.after_stop, &mut stream_task)
            .await
            .ok()
    } else {
        Some((&mut stream_task).await)
    };
    // Задача дописала канал до конца: чанк расхода после stop лежит в нём.
    while let Ok(chunk) = rx.try_recv() {
        if chunk.usage.is_some() {
            usage = chunk.usage;
        }
    }
    let failure = match &joined {
        Some(Ok(Err(error))) => StreamFailure::of(error),
        _ => None,
    };
    let end = match joined {
        None | Some(Ok(Ok(()))) => StreamEnd::Completed,
        Some(Ok(Err(error))) => StreamEnd::ProviderError(error.to_string()),
        Some(Err(join_error)) => StreamEnd::TaskFailed(crate::util::join_error_text(
            "the provider stream",
            &join_error,
        )),
    };
    StreamOutcome {
        text,
        got_stop,
        tool_calls,
        stop_reason,
        end,
        failure,
        usage,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{ChatMessage, fake::FakeProvider};

    fn request() -> CompletionRequest {
        CompletionRequest {
            messages: vec![ChatMessage::user("hi")],
            tools: Vec::new(),
            model: "fake".to_string(),
            temperature: 0.0,
            max_tokens: 128,
            stream: true,
        }
    }

    #[tokio::test]
    async fn collects_full_text_and_stop() {
        let provider: Arc<dyn LLMProvider> =
            Arc::new(FakeProvider::with_response("Hello, world!").chunked(3));
        let mut progress_calls = 0usize;
        let outcome = collect_stream(&provider, request(), |_| progress_calls += 1).await;

        assert_eq!(outcome.text, "Hello, world!");
        assert!(outcome.got_stop);
        assert!(matches!(outcome.end, StreamEnd::Completed));
        assert_eq!(progress_calls, 3, "one progress call per non-empty chunk");
    }

    #[tokio::test]
    async fn abrupt_eof_reports_completed_without_stop() {
        // The channel closing without a stop chunk is NOT an error at this
        // layer — callers decide (the main loop treats it as one, a
        // sub-agent doesn't).
        let provider: Arc<dyn LLMProvider> =
            Arc::new(FakeProvider::with_response("partial").abrupt_eof());
        let outcome = collect_stream(&provider, request(), |_| {}).await;

        assert_eq!(outcome.text, "partial");
        assert!(!outcome.got_stop);
        assert!(matches!(outcome.end, StreamEnd::Completed));
    }

    /// Шлёт целый ответ со stop и держит соединение открытым навсегда, как
    /// шлюз, ждущий хвост usage.
    struct HangsAfterStop;

    #[async_trait::async_trait]
    impl LLMProvider for HangsAfterStop {
        async fn complete(
            &self,
            _request: CompletionRequest,
        ) -> crate::error::AppResult<crate::provider::CompletionResponse> {
            unreachable!("collect_stream streams")
        }

        async fn complete_stream(
            &self,
            _request: CompletionRequest,
            tx: mpsc::UnboundedSender<crate::provider::CompletionChunk>,
        ) -> crate::error::AppResult<()> {
            let _ = tx.send(crate::provider::CompletionChunk {
                content: "done".to_string(),
                tool_calls: Vec::new(),
                finish_reason: Some("stop".to_string()),
                usage: None,
            });
            std::future::pending().await
        }

        fn model(&self) -> &str {
            "hangs"
        }

        fn fork(&self) -> Arc<dyn LLMProvider> {
            Arc::new(HangsAfterStop)
        }
    }

    /// Ответ получен целиком — висящее после stop соединение не держит ход.
    #[tokio::test]
    async fn a_connection_left_open_after_stop_does_not_hang_the_step() {
        let provider: Arc<dyn LLMProvider> = Arc::new(HangsAfterStop);
        let waits = Waits {
            first: STREAM_IDLE_TIMEOUT,
            idle: STREAM_IDLE_TIMEOUT,
            after_stop: Duration::from_millis(50),
        };
        let outcome = tokio::time::timeout(
            Duration::from_secs(10),
            collect(&provider, request(), |_| {}, waits),
        )
        .await
        .expect("collect_stream must not wait forever after a stop chunk");
        assert_eq!(outcome.text, "done");
        assert_eq!(outcome.verdict(), StreamVerdict::Ok);
    }

    /// Как OpenAI: расход приходит отдельным чанком уже после stop.
    struct UsageAfterStop;

    #[async_trait::async_trait]
    impl LLMProvider for UsageAfterStop {
        async fn complete(
            &self,
            _request: CompletionRequest,
        ) -> crate::error::AppResult<crate::provider::CompletionResponse> {
            unreachable!("collect_stream streams")
        }

        async fn complete_stream(
            &self,
            _request: CompletionRequest,
            tx: mpsc::UnboundedSender<crate::provider::CompletionChunk>,
        ) -> crate::error::AppResult<()> {
            let _ = tx.send(crate::provider::CompletionChunk {
                content: "done".to_string(),
                finish_reason: Some("stop".to_string()),
                ..Default::default()
            });
            let _ = tx.send(crate::provider::CompletionChunk {
                usage: Some(crate::provider::Usage {
                    prompt_tokens: 900,
                    completion_tokens: 100,
                    total_tokens: 1000,
                    ..Default::default()
                }),
                ..Default::default()
            });
            Ok(())
        }

        fn model(&self) -> &str {
            "usage-after-stop"
        }

        fn fork(&self) -> Arc<dyn LLMProvider> {
            Arc::new(UsageAfterStop)
        }
    }

    #[tokio::test]
    async fn usage_sent_after_the_stop_chunk_is_kept() {
        let provider: Arc<dyn LLMProvider> = Arc::new(UsageAfterStop);
        let outcome = collect_stream(&provider, request(), |_| {}).await;
        assert_eq!(outcome.text, "done");
        assert_eq!(outcome.usage.map(|usage| usage.prompt_tokens), Some(900));
    }

    /// Говорит, какой чат видит задача стрима.
    struct ReportsItsChat;

    #[async_trait::async_trait]
    impl LLMProvider for ReportsItsChat {
        async fn complete(
            &self,
            _request: CompletionRequest,
        ) -> crate::error::AppResult<crate::provider::CompletionResponse> {
            unreachable!("collect_stream streams")
        }

        async fn complete_stream(
            &self,
            _request: CompletionRequest,
            tx: mpsc::UnboundedSender<crate::provider::CompletionChunk>,
        ) -> crate::error::AppResult<()> {
            let seen = crate::gateway::handle::current_chat();
            let _ = tx.send(crate::provider::CompletionChunk {
                content: format!("{seen:?}"),
                tool_calls: Vec::new(),
                finish_reason: Some("stop".to_string()),
                usage: None,
            });
            Ok(())
        }

        fn model(&self) -> &str {
            "reports"
        }

        fn fork(&self) -> Arc<dyn LLMProvider> {
            Arc::new(ReportsItsChat)
        }
    }

    #[tokio::test]
    async fn the_stream_task_keeps_the_chat_of_its_turn() {
        let provider: Arc<dyn LLMProvider> = Arc::new(ReportsItsChat);
        let inside =
            crate::gateway::handle::with_chat(7, collect_stream(&provider, request(), |_| {}))
                .await;
        assert_eq!(inside.text, "Some(7)", "the chat id crosses the spawn");
        let outside = collect_stream(&provider, request(), |_| {}).await;
        assert_eq!(outside.text, "None", "no turn, no chat");
    }

    #[test]
    fn the_first_token_wait_grows_with_the_prompt_and_stops_at_the_cap() {
        assert_eq!(first_token_timeout(0), Duration::from_secs(180));
        assert_eq!(first_token_timeout(10_000), Duration::from_secs(220));
        assert_eq!(first_token_timeout(150_000), Duration::from_secs(780));
        assert_eq!(first_token_timeout(5_000_000), FIRST_TOKEN_CAP);
    }

    /// Молчит `pause`, потом шлёт кусок; `again` — ещё одна пауза и второй кусок.
    struct Slow {
        pause: Duration,
        again: Option<Duration>,
    }

    #[async_trait::async_trait]
    impl LLMProvider for Slow {
        async fn complete(
            &self,
            _request: CompletionRequest,
        ) -> crate::error::AppResult<crate::provider::CompletionResponse> {
            unreachable!("collect_stream streams")
        }

        async fn complete_stream(
            &self,
            _request: CompletionRequest,
            tx: mpsc::UnboundedSender<crate::provider::CompletionChunk>,
        ) -> crate::error::AppResult<()> {
            tokio::time::sleep(self.pause).await;
            let chunk = |text: &str, stop: bool| crate::provider::CompletionChunk {
                content: text.to_string(),
                finish_reason: stop.then(|| "stop".to_string()),
                ..Default::default()
            };
            let Some(again) = self.again else {
                let _ = tx.send(chunk("first", true));
                return Ok(());
            };
            let _ = tx.send(chunk("first", false));
            tokio::time::sleep(again).await;
            let _ = tx.send(chunk(" second", true));
            Ok(())
        }

        fn model(&self) -> &str {
            "slow"
        }

        fn fork(&self) -> Arc<dyn LLMProvider> {
            Arc::new(Slow {
                pause: self.pause,
                again: self.again,
            })
        }
    }

    fn short_waits() -> Waits {
        Waits {
            first: Duration::from_millis(600),
            idle: Duration::from_millis(150),
            after_stop: Duration::from_millis(50),
        }
    }

    /// Сервер читает длинный промпт дольше обычной тишины — первый байт всё равно ждём.
    #[tokio::test]
    async fn silence_before_the_first_chunk_gets_the_longer_wait() {
        let provider: Arc<dyn LLMProvider> = Arc::new(Slow {
            pause: Duration::from_millis(350),
            again: None,
        });
        let outcome = collect(&provider, request(), |_| {}, short_waits()).await;
        assert_eq!(outcome.verdict(), StreamVerdict::Ok);
        assert_eq!(outcome.text, "first");
    }

    #[tokio::test]
    async fn after_the_first_chunk_the_usual_silence_limit_applies() {
        let provider: Arc<dyn LLMProvider> = Arc::new(Slow {
            pause: Duration::ZERO,
            again: Some(Duration::from_millis(350)),
        });
        let outcome = collect(&provider, request(), |_| {}, short_waits()).await;
        assert!(matches!(
            outcome.end,
            StreamEnd::IdleTimeout(waited) if waited == Duration::from_millis(150)
        ));
        assert_eq!(outcome.text, "first");
    }

    #[tokio::test]
    async fn a_server_silent_past_the_first_wait_times_out_naming_it() {
        let provider: Arc<dyn LLMProvider> = Arc::new(Slow {
            pause: Duration::from_secs(5),
            again: None,
        });
        let outcome = collect(&provider, request(), |_| {}, short_waits()).await;
        assert!(matches!(
            outcome.end,
            StreamEnd::IdleTimeout(waited) if waited == Duration::from_millis(600)
        ));
    }

    #[tokio::test]
    async fn oversized_stream_is_aborted() {
        let provider: Arc<dyn LLMProvider> = Arc::new(FakeProvider::with_response(
            "x".repeat(MAX_STREAM_BYTES + 1),
        ));
        let outcome = collect_stream(&provider, request(), |_| {}).await;

        assert!(!outcome.got_stop);
        match outcome.end {
            StreamEnd::ProviderError(message) => {
                assert!(
                    message.contains("exceeded"),
                    "unexpected message: {message}"
                );
            }
            _ => panic!("oversized stream must surface as a provider error"),
        }
    }
}
