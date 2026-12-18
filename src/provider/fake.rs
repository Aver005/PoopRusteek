//! In-memory [`LLMProvider`] test double.
//!
//! This is the second adapter behind the provider seam: with a real
//! `DeepseekProvider` on one side and a `FakeProvider` on the other, the agent
//! loop can be exercised end-to-end without network, wasm proof-of-work, or a
//! DeepSeek token. Two adapters justify the seam.

use super::*;
use crate::error::AppResult;
use async_trait::async_trait;
use std::collections::VecDeque;
use std::sync::Mutex;
use tokio::sync::mpsc::UnboundedSender;

/// A scripted provider. Each `complete`/`complete_stream` call pops the next
/// queued response body; when the queue is empty it yields an empty body.
pub struct FakeProvider {
    model: String,
    responses: Mutex<VecDeque<String>>,
    /// Number of chunks each streamed body is split into (to exercise the
    /// runner's incremental delta handling). Always at least 1.
    chunk_count: usize,
    /// When true, `complete_stream` closes the channel without sending a final
    /// stop chunk, simulating a provider that ends the stream abruptly. The
    /// count is decremented per streamed call, so tests can model "fail once,
    /// recover next call" flows.
    abrupt_eof_remaining: Mutex<usize>,
    /// What `keeps_server_side_history` answers — lets a test model a provider
    /// whose history lives upstream (DeepSeek's web API).
    server_side_history: bool,
    /// What `session_tokens` answers. `None` is the default "no idea", which
    /// sends the agent loop back to counting the local history.
    session_tokens: Option<u32>,
    /// Every request the loop sent, in order. Lets a test assert on what the
    /// model actually received — the only way to observe history rewriting
    /// (tool-output caps, compaction) from outside the loop.
    seen_requests: Mutex<Vec<Vec<ChatMessage>>>,
    /// Имена инструментов, объявленных полем `tools`, по запросам.
    seen_tools: Mutex<Vec<Vec<String>>>,
    /// Что отвечает `native_tools`.
    native_tools: bool,
    /// How many times the loop asked for a fresh session (rung 2).
    resets: Mutex<usize>,
    /// Терминальная причина в последнем чанке. По умолчанию `stop`; тест
    /// ставит `length`, чтобы проверить обрезанный ответ.
    finish_reason: String,
    /// Родные вызовы первого ответа: уезжают в том же чанке, что и
    /// терминальная причина, — ровно так, как это делает настоящий протокол.
    /// Отдаются один раз, иначе ход не смог бы закончиться.
    tool_calls: Mutex<Vec<crate::provider::ToolCall>>,
    /// Сценарий для первого форка — так тест ведёт суб-агента.
    fork_responses: Mutex<Option<Vec<String>>>,
    /// Зовётся с номером запроса до ответа: так тест вмешивается посреди хода.
    on_request: Option<Box<dyn Fn(usize) + Send + Sync>>,
}

impl FakeProvider {
    /// One scripted response, streamed as a single chunk.
    pub fn with_response(text: impl Into<String>) -> Self {
        Self::with_responses(vec![text.into()])
    }

    /// A queue of scripted responses, consumed front-to-back across calls.
    pub fn with_responses(responses: Vec<String>) -> Self {
        Self {
            model: "fake".to_string(),
            responses: Mutex::new(responses.into_iter().collect()),
            chunk_count: 1,
            abrupt_eof_remaining: Mutex::new(0),
            fork_responses: Mutex::new(None),
            server_side_history: false,
            session_tokens: None,
            seen_requests: Mutex::new(Vec::new()),
            seen_tools: Mutex::new(Vec::new()),
            native_tools: false,
            resets: Mutex::new(0),
            finish_reason: "stop".to_string(),
            tool_calls: Mutex::new(Vec::new()),
            on_request: None,
        }
    }

    pub fn on_request(mut self, hook: impl Fn(usize) + Send + Sync + 'static) -> Self {
        self.on_request = Some(Box::new(hook));
        self
    }

    /// Ответить родными вызовами инструментов: они приходят вместе с
    /// терминальной причиной `tool_calls`, как у OpenAI.
    pub fn with_tool_calls(mut self, calls: Vec<crate::provider::ToolCall>) -> Self {
        self.tool_calls = Mutex::new(calls);
        self
    }

    /// Завершить стрим не `stop`, а другой причиной (`length`,
    /// `content_filter`) — так провайдер сообщает, что ответ обрезан.
    pub fn finish_reason(mut self, reason: &str) -> Self {
        self.finish_reason = reason.to_string();
        self
    }

    /// Split each streamed body into `n` chunks instead of one.
    pub fn chunked(mut self, n: usize) -> Self {
        self.chunk_count = n.max(1);
        self
    }

    /// Simulate a streaming provider that drops the channel without sending
    /// the terminal stop chunk.
    pub fn abrupt_eof(mut self) -> Self {
        *self.abrupt_eof_remaining.get_mut().unwrap() = 1;
        self
    }

    /// Report that the conversation history lives on the provider's side.
    /// Провайдер с родным протоколом вызовов.
    pub fn native_tools(mut self) -> Self {
        self.native_tools = true;
        self
    }

    /// Имена инструментов, объявленных полем `tools` в запросе `n`.
    pub fn declared_tools(&self, n: usize) -> Option<Vec<String>> {
        self.seen_tools.lock().unwrap().get(n).cloned()
    }

    /// Ответы первого форка (суб-агента).
    pub fn forks_with(self, responses: Vec<String>) -> Self {
        *self.fork_responses.lock().unwrap() = Some(responses);
        self
    }

    pub fn server_side_history(mut self) -> Self {
        self.server_side_history = true;
        self
    }

    /// Report a session tally of its own, as a server-side-history provider
    /// does — the number the compaction ladder must prefer over the local
    /// history.
    pub fn with_session_tokens(mut self, tokens: u32) -> Self {
        self.session_tokens = Some(tokens);
        self
    }

    /// The messages carried by the `n`-th request this provider received.
    pub fn request(&self, n: usize) -> Option<Vec<ChatMessage>> {
        self.seen_requests.lock().unwrap().get(n).cloned()
    }

    /// How many times `reset` was called — rung 2's only observable effect.
    pub fn resets(&self) -> usize {
        *self.resets.lock().unwrap()
    }

    fn record(&self, request: &CompletionRequest) {
        let index = {
            let mut seen = self.seen_requests.lock().unwrap();
            seen.push(request.messages.clone());
            seen.len() - 1
        };
        if let Some(hook) = &self.on_request {
            hook(index);
        }
        self.seen_tools
            .lock()
            .unwrap()
            .push(request.tools.iter().map(|tool| tool.name.clone()).collect());
    }

    fn next_body(&self) -> String {
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_default()
    }
}

#[async_trait]
impl LLMProvider for FakeProvider {
    async fn complete(&self, request: CompletionRequest) -> AppResult<CompletionResponse> {
        self.record(&request);
        Ok(CompletionResponse {
            content: self.next_body(),
            finish_reason: Some("stop".to_string()),
            usage: None,
        })
    }

    async fn complete_stream(
        &self,
        request: CompletionRequest,
        tx: UnboundedSender<CompletionChunk>,
    ) -> AppResult<()> {
        self.record(&request);
        let chars: Vec<char> = self.next_body().chars().collect();
        let per = chars.len().div_ceil(self.chunk_count).max(1);
        for piece in chars.chunks(per) {
            let _ = tx.send(CompletionChunk {
                content: piece.iter().collect(),
                tool_calls: Vec::new(),
                finish_reason: None,
                usage: None,
            });
        }
        let should_abrupt = {
            let mut remaining = self.abrupt_eof_remaining.lock().unwrap();
            if *remaining > 0 {
                *remaining -= 1;
                true
            } else {
                false
            }
        };
        if should_abrupt {
            return Ok(());
        }
        // Terminal chunk carries the stop signal, mirroring the real provider.
        // Вызовы отдаются один раз и вместе с `tool_calls` как причиной —
        // так заканчивает ход с инструментом настоящий OpenAI.
        let calls = std::mem::take(&mut *self.tool_calls.lock().unwrap());
        let reason = if calls.is_empty() {
            self.finish_reason.clone()
        } else {
            "tool_calls".to_string()
        };
        let _ = tx.send(CompletionChunk {
            content: String::new(),
            tool_calls: calls,
            finish_reason: Some(reason),
            usage: None,
        });
        Ok(())
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn keeps_server_side_history(&self) -> bool {
        self.server_side_history
    }

    fn native_tools(&self) -> bool {
        self.native_tools
    }

    fn session_tokens(&self) -> Option<u32> {
        self.session_tokens
    }

    async fn reset(&self) -> AppResult<()> {
        *self.resets.lock().unwrap() += 1;
        Ok(())
    }

    fn fork(&self) -> std::sync::Arc<dyn LLMProvider> {
        // A fork starts empty — tests script it independently of the parent —
        // but keeps the parent's wire behaviour.
        let scripted = self.fork_responses.lock().unwrap().take();
        let fork = FakeProvider::with_responses(scripted.unwrap_or_default());
        std::sync::Arc::new(if self.server_side_history {
            fork.server_side_history()
        } else {
            fork
        })
    }
}
