//! Duck.ai — бесплатный веб-чат DuckDuckGo: модели GPT, Claude, Mistral и
//! Gemma без аккаунта, без ключа и без cookie.
//!
//! Жёсткость не в авторизации, а в проверках: каждый запрос чата требует
//! заголовок `X-Vqd-Hash-1` с решённым JS-челленджем, а решается он только в
//! настоящем браузере. [`jsa`] хранит один токен на процесс и обновляет его по
//! отказу; [`client`] говорит с API по HTTP. Инструменты — либо промптовый
//! путь (умолчание, как у всех записей `/providers`), либо родной: список
//! инструментов едет заголовком `x-duckai-client-tools`, вызовы приходят
//! событиями `tool-invocation`.

pub mod client;
mod jsa;

use crate::config::{ProviderEntry, ToolProtocol};
use crate::error::{AppError, AppResult};
use crate::provider::failure::{FailureClass, ProviderFailure, RateLimitHeaders};
use crate::provider::{
    CompletionChunk, CompletionRequest, CompletionResponse, LLMProvider, Role, ToolCall,
};
use client::{CHAT_PATH, DEFAULT_MODEL, KNOWN_MODELS, chat_body, chat_headers};
use reqwest::Client;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc::UnboundedSender;

/// Один провайдер на запись `/providers` с `protocol = "duck"`.
#[derive(Clone)]
pub struct DuckProvider {
    client: Client,
    base_url: String,
    model: String,
    native_tools: bool,
    limits: Arc<Mutex<Option<RateLimitHeaders>>>,
}

impl DuckProvider {
    pub fn new(entry: &ProviderEntry) -> AppResult<Self> {
        let client = Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            .read_timeout(crate::provider::provider_client_read_timeout())
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(AppError::Http)?;
        let base_url = if entry.base_url.trim().is_empty() {
            "https://duck.ai".to_string()
        } else {
            entry.base_url.trim_end_matches('/').to_string()
        };
        let model = if entry.model.trim().is_empty() {
            DEFAULT_MODEL.to_string()
        } else {
            entry.model.trim().to_string()
        };
        Ok(Self {
            client,
            base_url,
            model,
            native_tools: entry.tools == ToolProtocol::Native,
            limits: Arc::new(Mutex::new(None)),
        })
    }

    /// Сообщения в проводной формат.
    ///
    /// Роль `system` сервер отвергает (400 `ERR_BAD_REQUEST`), поэтому системный
    /// промпт уезжает первым сообщением пользователя — тем же способом, каким
    /// его принимают совместимые эндпоинты на промптовом пути. Результаты
    /// инструментов — сообщение пользователя с меткой, иначе модель не отличила
    /// бы их от человеческих.
    fn wire_messages(request: &CompletionRequest) -> Vec<Value> {
        let mut out: Vec<Value> = Vec::new();
        for message in &request.messages {
            if message.ui_only {
                continue;
            }
            match message.role {
                Role::System | Role::User => push_user(&mut out, &message.content),
                Role::Assistant => {
                    let mut text = message.content.clone();
                    for call in &message.tool_calls {
                        text.push_str(&tool_call_block(call));
                    }
                    if text.trim().is_empty() {
                        continue;
                    }
                    out.push(json!({
                        "role": "assistant",
                        "content": "",
                        "parts": [{ "type": "text", "text": text }],
                    }));
                }
                Role::Tool => push_user(
                    &mut out,
                    &format!("[tool result]\n{}", message.labelled_tool_output()),
                ),
            }
        }
        out
    }

    /// Заявка инструментов клиента для родного протокола вызовов.
    fn client_tools(request: &CompletionRequest) -> Option<Value> {
        if request.tools.is_empty() {
            return None;
        }
        let capabilities: Vec<Value> = request
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "name": tool.name,
                    "version": 1,
                    "description": tool.description,
                    "parameters": tool.parameters,
                })
            })
            .collect();
        Some(json!({ "version": 1, "capabilities": capabilities }))
    }

    /// Один запрос чата. Отказ ворот (`418`) гасит токен и повторяется один раз
    /// со свежим: окно браузера при этом открывается не чаще раза в минуту.
    async fn chat(
        &self,
        request: &CompletionRequest,
        tx: Option<&UnboundedSender<CompletionChunk>>,
    ) -> AppResult<(String, Vec<ToolCall>, Option<String>)> {
        let tools = Self::client_tools(request);
        let body = chat_body(
            &self.model,
            &Self::wire_messages(request),
            tools.is_some(),
            "none",
        );
        let url = format!("{}{CHAT_PATH}", self.base_url);
        let mut attempt = 0;
        loop {
            let token = jsa::token(&self.client, &self.base_url, attempt > 0)
                .await
                .map_err(AppError::Custom)?;
            let headers = chat_headers(&token, tools.as_ref()).map_err(AppError::Custom)?;
            crate::debug_log::log(
                "duck.request",
                format!("url={url} model={} tools={}", self.model, tools.is_some()),
            );
            let response = self
                .client
                .post(&url)
                .headers(headers)
                .json(&body)
                .send()
                .await
                .map_err(AppError::Http)?;

            let status = response.status();
            let headers = response.headers().clone();
            if let Some(failure) = redirect_failure(status, &headers) {
                return Err(AppError::Upstream(Box::new(failure)));
            }
            if status.is_success() {
                self.remember_limits(&headers);
                let (text, calls, finish) = client::read_stream(response, tx)
                    .await
                    .map_err(|failure| AppError::Upstream(Box::new(failure)))?;
                return Ok((text, calls, finish));
            }

            let text = response.text().await.unwrap_or_default();
            let failure = client::failure_from(status, &headers, &text);
            if attempt == 0 && client::is_challenge_refusal(status, &text) {
                attempt = 1;
                jsa::invalidate();
                crate::debug_log::log(
                    "duck.refused",
                    format!(
                        "status={status} {}",
                        crate::util::truncate_at_char_boundary(&text, 200)
                    ),
                );
                continue;
            }
            return Err(AppError::Upstream(Box::new(failure)));
        }
    }

    fn remember_limits(&self, headers: &reqwest::header::HeaderMap) {
        let limits =
            crate::provider::failure::parse_openai_limits(headers, std::time::SystemTime::now());
        if !limits.is_empty()
            && let Ok(mut slot) = self.limits.lock()
        {
            *slot = Some(limits);
        }
    }
}

/// Ответ-редирект как отказ: тело запроса на другой адрес не уедет, а адрес
/// мог смениться. Показываем, куда сервер зовёт, и просим поправить `base_url`.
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
        class: FailureClass::BadRequest,
        status: Some(status),
        message: format!(
            "the server redirected the request to {target}; redirects are not followed. Set the provider's base_url to the final address"
        ),
        limits: None,
    })
}

fn push_user(out: &mut Vec<Value>, text: &str) {
    if text.trim().is_empty() {
        return;
    }
    out.push(json!({
        "role": "user",
        "content": [{ "type": "text", "text": text }],
    }));
}

/// Вызов прошлого хода в истории: тот же блок, что модель пишет сама.
fn tool_call_block(call: &ToolCall) -> String {
    format!(
        "\n<tool_use>\n<name>{}</name>\n<arguments>\n{}\n</arguments>\n</tool_use>",
        call.name, call.arguments
    )
}

#[async_trait::async_trait]
impl LLMProvider for DuckProvider {
    async fn complete(&self, request: CompletionRequest) -> AppResult<CompletionResponse> {
        let (content, _, _) = self.chat(&request, None).await?;
        Ok(CompletionResponse {
            content,
            finish_reason: Some("stop".to_string()),
            usage: None,
        })
    }

    async fn complete_stream(
        &self,
        request: CompletionRequest,
        tx: UnboundedSender<CompletionChunk>,
    ) -> AppResult<()> {
        let (_, _, finish) = self.chat(&request, Some(&tx)).await?;
        let _ = tx.send(CompletionChunk {
            finish_reason: Some(finish.unwrap_or_else(|| "stop".to_string())),
            ..CompletionChunk::default()
        });
        Ok(())
    }

    fn model(&self) -> &str {
        &self.model
    }

    async fn list_models(&self) -> AppResult<Vec<String>> {
        Ok(KNOWN_MODELS.iter().map(|model| model.to_string()).collect())
    }

    fn native_tools(&self) -> bool {
        self.native_tools
    }

    fn rate_limits(&self) -> Option<RateLimitHeaders> {
        self.limits.lock().ok()?.clone()
    }

    fn fork(&self) -> Arc<dyn LLMProvider> {
        Arc::new(self.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProviderProtocol;
    use crate::provider::ChatMessage;
    use crate::tools::ToolDefinition;

    fn entry(tools: ToolProtocol) -> ProviderEntry {
        ProviderEntry {
            name: "duck".to_string(),
            base_url: String::new(),
            api_key: None,
            model: String::new(),
            protocol: ProviderProtocol::Duck,
            tools,
            keep_reasoning: false,
            context_window: None,
        }
    }

    fn request(messages: Vec<ChatMessage>, tools: Vec<ToolDefinition>) -> CompletionRequest {
        CompletionRequest {
            messages,
            tools,
            model: DEFAULT_MODEL.to_string(),
            temperature: 0.0,
            max_tokens: 128,
            stream: true,
        }
    }

    #[test]
    fn an_empty_entry_falls_back_to_the_public_endpoint_and_model() {
        let provider = DuckProvider::new(&entry(ToolProtocol::Prompt)).unwrap();
        assert_eq!(provider.base_url, "https://duck.ai");
        assert_eq!(provider.model, DEFAULT_MODEL);
        assert!(!provider.native_tools);
        let native = DuckProvider::new(&entry(ToolProtocol::Native)).unwrap();
        assert!(native.native_tools);
    }

    /// Системный промпт и результаты инструментов — сообщения пользователя:
    /// роль `system` сервер не принимает, роль `tool` он бы потерял.
    #[test]
    fn every_role_travels_as_user_or_assistant() {
        let messages = DuckProvider::wire_messages(&request(
            vec![
                ChatMessage::system("be terse"),
                ChatMessage::user("hi"),
                ChatMessage::assistant("<tool_use>…</tool_use>"),
                ChatMessage::tool_with_display("c1", "echo", "hello", "hello", false),
            ],
            Vec::new(),
        ));
        let roles: Vec<&str> = messages
            .iter()
            .map(|message| message["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, vec!["user", "user", "assistant", "user"]);
        assert_eq!(messages[0]["content"][0]["text"], json!("be terse"));
        assert_eq!(
            messages[3]["content"][0]["text"],
            json!("[tool result]\nhello")
        );
    }

    /// Пустые и служебные сообщения на провод не уезжают.
    #[test]
    fn empty_and_ui_only_messages_are_dropped() {
        let mut note = ChatMessage::ui_system("status line");
        note.content = "status line".to_string();
        let messages = DuckProvider::wire_messages(&request(
            vec![ChatMessage::user(""), note, ChatMessage::user("real")],
            Vec::new(),
        ));
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["content"][0]["text"], json!("real"));
    }

    /// Вызов прошлого хода обязан доезжать в истории, иначе модель повторяет его заново.
    #[test]
    fn an_assistant_tool_call_is_kept_in_history() {
        let mut assistant = ChatMessage::assistant("");
        assistant.tool_calls = vec![ToolCall {
            id: "c1".to_string(),
            name: "echo".to_string(),
            arguments: json!({ "text": "hi" }),
            provider_state: None,
        }];
        let messages = DuckProvider::wire_messages(&request(vec![assistant], Vec::new()));
        assert_eq!(messages.len(), 1);
        let text = messages[0]["parts"][0]["text"].as_str().unwrap();
        assert!(text.contains("<name>echo</name>"), "{text}");
        assert!(
            text.contains("\"text\": \"hi\"") || text.contains("\"text\":\"hi\""),
            "{text}"
        );
    }

    /// Родной протокол заявляет инструменты заголовком; промптовый — не заявляет ничего.
    #[test]
    fn tools_are_declared_only_on_the_native_path() {
        let tools = vec![ToolDefinition {
            name: "echo".to_string(),
            description: "Echo the text".to_string(),
            parameters: json!({ "type": "object" }),
        }];
        let declared = DuckProvider::client_tools(&request(Vec::new(), tools)).unwrap();
        assert_eq!(declared["version"], json!(1));
        assert_eq!(declared["capabilities"][0]["name"], json!("echo"));
        assert_eq!(
            declared["capabilities"][0]["parameters"],
            json!({ "type": "object" })
        );
        assert!(DuckProvider::client_tools(&request(Vec::new(), Vec::new())).is_none());
    }

    /// Тело запроса повторяет форму веб-клиента.
    #[test]
    fn the_body_carries_model_and_switches() {
        let body = chat_body(DEFAULT_MODEL, &json_messages(), false, "none");
        assert_eq!(body["model"], json!(DEFAULT_MODEL));
        assert_eq!(body["canUseTools"], json!(false));
        assert_eq!(body["reasoningEffort"], json!("none"));
    }

    fn json_messages() -> Vec<Value> {
        vec![json!({ "role": "user", "content": [{ "type": "text", "text": "hi" }] })]
    }
}
