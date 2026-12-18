//! HTTP-провод Duck.ai: `POST /duckchat/v1/chat` и разбор его SSE-потока.
//!
//! Аккаунта нет и cookie нет — единственные ворота это заголовок
//! `X-Vqd-Hash-1` с решённым челленджем (`jsa.rs`). Тело запроса повторяет то,
//! что шлёт веб-клиент: массив сообщений с ролями `user`/`assistant`, у
//! ассистента текст дублируется в `parts`, плюс `canUseTools` и
//! `reasoningEffort`. Роль `system` сервер отвергает (400), поэтому системный
//! промпт уезжает первым сообщением пользователя.

use crate::provider::failure::{
    FailureClass, ProviderFailure, parse_openai_limits, parse_retry_after,
};
use crate::provider::sse::{SseLineBuffer, sse_data_payload};
use crate::provider::{CompletionChunk, ToolCall};
use futures::StreamExt;
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde_json::{Value, json};
use std::time::SystemTime;
use tokio::sync::mpsc::UnboundedSender;

pub const CHAT_PATH: &str = "/duckchat/v1/chat";
pub const STATUS_PATH: &str = "/duckchat/v1/status";
/// Заголовок решённого челленджа. Имя собирается сервером как `x-vqd-hash-N`;
/// здесь ровно тот, что принимает текущий бэкенд.
pub const VQD_HEADER: HeaderName = HeaderName::from_static("x-vqd-hash-1");
/// Заявка на челлендж: без него `status` не отдаёт скрипт проверки.
pub const VQD_ACCEPT: HeaderName = HeaderName::from_static("x-vqd-accept");
/// Заявленные клиентом инструменты (родной протокол вызовов).
pub const CLIENT_TOOLS: HeaderName = HeaderName::from_static("x-duckai-client-tools");

/// Веб-клиент шлёт ещё `x-fe-version` и `x-fe-signals`. Пара обязательна:
/// версия без сигналов получает отказ, поэтому мы не шлём ни одной из них —
/// запрос с одним токеном проходит и без них (замер 2026-12-18).
///
/// Модель по умолчанию: та, что стоит в веб-чате по умолчанию.
pub const DEFAULT_MODEL: &str = "gpt-6-luna";

/// Модели, замеченные в клиенте 2026-12-18. Эндпоинта списка нет, поэтому
/// `/models` показывает этот список, а не опрос сервера.
pub const KNOWN_MODELS: &[&str] = &[
    "gpt-6-luna",
    "gpt-6.1-terra",
    "gpt-6.2-sol",
    "gpt-5.6-sol",
    "gpt-5.4-mini",
    "claude-opus-5-5",
    "claude-sonnet-5-5",
    "claude-haiku-5-5",
    "mistral-small-2603",
    "gpt-oss",
];

/// Событие потока, приведённое к тому, что нужно агенту.
#[derive(Debug, Clone, PartialEq)]
pub enum DuckEvent {
    /// Фрагмент ответа (`role: assistant`, поле `message`).
    Text(String),
    /// Фрагмент рассуждения (`role: reasoning`, `state: text-delta`).
    Thought(String),
    /// Вызов инструмента (`role: tool-invocation`, `state: call`).
    ToolCall {
        id: String,
        name: String,
        arguments: Value,
    },
    /// Результат инструмента, который сервер выполнил сам.
    ToolResult { id: String, result: String },
    /// Заголовок chats: `data: [CHAT_TITLE:…]`.
    Title(String),
    /// `data: [DONE]`.
    Done,
    /// Всё остальное (`[PING]`, `ui-component`, неизвестные роли).
    Other,
}

/// Разобрать одну `data:`-строку потока.
pub fn parse_event(payload: &str) -> DuckEvent {
    if payload == "[DONE]" {
        return DuckEvent::Done;
    }
    if let Some(rest) = payload.strip_prefix('[') {
        return rest
            .strip_suffix(']')
            .and_then(|name| name.strip_prefix("CHAT_TITLE:"))
            .map_or(DuckEvent::Other, |title| {
                DuckEvent::Title(title.to_string())
            });
    }
    let Ok(event) = serde_json::from_str::<Value>(payload) else {
        return DuckEvent::Other;
    };
    let role = event["role"].as_str().unwrap_or_default();
    match role {
        "assistant" => event["message"]
            .as_str()
            .map(str::to_string)
            .map_or(DuckEvent::Other, DuckEvent::Text),
        "reasoning" => {
            if event["state"].as_str() == Some("text-delta") {
                event["text"]
                    .as_str()
                    .map(str::to_string)
                    .map_or(DuckEvent::Other, DuckEvent::Thought)
            } else {
                DuckEvent::Other
            }
        }
        "tool-invocation" => match event["state"].as_str() {
            Some("call") => {
                let id = event["toolCallId"].as_str().unwrap_or_default().to_string();
                let name = event["toolName"].as_str().unwrap_or_default().to_string();
                // Аргументы приходят строкой JSON; битая строка — пустой вызов.
                let arguments = event["toolArguments"]
                    .as_str()
                    .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                    .unwrap_or(Value::Null);
                DuckEvent::ToolCall {
                    id,
                    name,
                    arguments,
                }
            }
            Some("result") => DuckEvent::ToolResult {
                id: event["toolCallId"].as_str().unwrap_or_default().to_string(),
                result: event["result"].as_str().unwrap_or_default().to_string(),
            },
            _ => DuckEvent::Other,
        },
        _ => DuckEvent::Other,
    }
}

/// Чанк для ленты: текст, вызов или конец хода. Рассуждение и заголовок
/// наверх не едут — они не часть ответа.
fn chunk_of(event: &DuckEvent) -> Option<CompletionChunk> {
    match event {
        DuckEvent::Text(text) => Some(CompletionChunk {
            content: text.clone(),
            ..CompletionChunk::default()
        }),
        DuckEvent::ToolCall {
            id,
            name,
            arguments,
        } => Some(CompletionChunk {
            tool_calls: vec![ToolCall {
                id: id.clone(),
                name: name.clone(),
                arguments: arguments.clone(),
                provider_state: None,
            }],
            ..CompletionChunk::default()
        }),
        DuckEvent::Done => Some(CompletionChunk {
            finish_reason: Some("stop".to_string()),
            ..CompletionChunk::default()
        }),
        DuckEvent::Thought(_) | DuckEvent::Title(_) | DuckEvent::ToolResult { .. } => None,
        DuckEvent::Other => None,
    }
}

/// Тело запроса: сообщения + переключатели инструмента и рассуждения.
pub fn chat_body(model: &str, messages: &[Value], tools: bool, reasoning: &str) -> Value {
    json!({
        "model": model,
        "messages": messages,
        "canUseTools": tools,
        "reasoningEffort": reasoning,
    })
}

/// Заголовки запроса: токен челленджа и, на родном пути, список инструментов.
pub fn chat_headers(token: &str, client_tools: Option<&Value>) -> Result<HeaderMap, String> {
    let mut headers = HeaderMap::new();
    headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(VQD_HEADER, header_value(token)?);
    if let Some(tools) = client_tools {
        let value = serde_json::to_string(tools).map_err(|error| error.to_string())?;
        headers.insert(CLIENT_TOOLS, header_value(&value)?);
    }
    Ok(headers)
}

fn header_value(value: &str) -> Result<HeaderValue, String> {
    HeaderValue::from_str(value).map_err(|error| error.to_string())
}

/// Отказ 418 — это не ошибка запроса, а ворота: челлендж протух или не решён.
pub fn is_challenge_refusal(status: reqwest::StatusCode, body: &str) -> bool {
    status.as_u16() == 418 || body.contains("ERR_CHALLENGE") || body.contains("ERR_BN_LIMIT")
}

/// Разбор неуспешного ответа в общий [`ProviderFailure`].
pub fn failure_from(
    status: reqwest::StatusCode,
    headers: &HeaderMap,
    body: &str,
) -> ProviderFailure {
    let now = SystemTime::now();
    let class = match status.as_u16() {
        // Ворота и частотный лимит — оба «подождать и повторить».
        418 | 429 => FailureClass::RateLimit {
            retry_after: parse_retry_after(headers, now),
        },
        401 | 403 => FailureClass::Auth,
        400 => FailureClass::BadRequest,
        404 => FailureClass::ModelNotFound,
        413 => FailureClass::ContextTooLong,
        503 | 529 => FailureClass::Overloaded,
        code if code >= 500 => FailureClass::Server,
        _ => FailureClass::Protocol,
    };
    let limits = parse_openai_limits(headers, now);
    ProviderFailure {
        class,
        status: Some(status),
        message: body.chars().take(400).collect(),
        limits: (!limits.is_empty()).then_some(limits),
    }
}

/// Прочитать поток: текст и вызовы собираются, чанки уходят в ленту, если дан
/// `tx`. Возврат — то, что остаётся для хода.
pub async fn read_stream(
    response: reqwest::Response,
    tx: Option<&UnboundedSender<CompletionChunk>>,
) -> Result<(String, Vec<ToolCall>, Option<String>), ProviderFailure> {
    let mut buffer = SseLineBuffer::new();
    let mut text = String::new();
    let mut calls: Vec<ToolCall> = Vec::new();
    let mut finish: Option<String> = None;
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| ProviderFailure::in_stream(error.to_string()))?;
        for line in buffer.push_bytes(&chunk) {
            let Some(payload) = sse_data_payload(&line) else {
                continue;
            };
            if payload.is_empty() {
                continue;
            }
            let event = parse_event(payload);
            emit(&event, tx);
            match event {
                DuckEvent::Text(part) => text.push_str(&part),
                DuckEvent::ToolCall {
                    id,
                    name,
                    arguments,
                } => calls.push(ToolCall {
                    id,
                    name,
                    arguments,
                    provider_state: None,
                }),
                DuckEvent::Done => finish = Some("stop".to_string()),
                _ => {}
            }
        }
    }
    // Тело-отказ или последний чанк приходят без завершающего `\n`.
    if let Some(tail) = buffer.finish()
        && let Some(payload) = sse_data_payload(&tail)
        && !payload.is_empty()
    {
        let event = parse_event(payload);
        emit(&event, tx);
        match event {
            DuckEvent::Text(part) => text.push_str(&part),
            DuckEvent::Done => finish = Some("stop".to_string()),
            _ => {}
        }
    }
    Ok((text, calls, finish))
}

fn emit(event: &DuckEvent, tx: Option<&UnboundedSender<CompletionChunk>>) {
    let Some(chunk) = chunk_of(event) else {
        return;
    };
    if let Some(sender) = tx {
        let _ = sender.send(chunk);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_assistant_message_is_a_text_chunk() {
        assert_eq!(
            parse_event(r#"{"role":"assistant","message":"4"}"#),
            DuckEvent::Text("4".to_string())
        );
    }

    #[test]
    fn a_reasoning_delta_is_not_answer_text() {
        assert_eq!(
            parse_event(r#"{"role":"reasoning","state":"text-delta","text":"hm"}"#),
            DuckEvent::Thought("hm".to_string())
        );
        assert_eq!(
            parse_event(r#"{"role":"reasoning","state":"done"}"#),
            DuckEvent::Other
        );
    }

    /// Аргументы вызова приходят строкой JSON — разбор обязан их расформатить.
    #[test]
    fn a_tool_call_carries_parsed_arguments() {
        let event = parse_event(
            r#"{"role":"tool-invocation","state":"call","toolName":"WebSearch","toolCallId":"c1","toolArguments":"{\"query\":\"x\"}"}"#,
        );
        assert_eq!(
            event,
            DuckEvent::ToolCall {
                id: "c1".to_string(),
                name: "WebSearch".to_string(),
                arguments: json!({ "query": "x" }),
            }
        );
    }

    #[test]
    fn a_broken_arguments_string_does_not_lose_the_call() {
        let event = parse_event(
            r#"{"role":"tool-invocation","state":"call","toolName":"echo","toolCallId":"c2","toolArguments":"{ not json"}"#,
        );
        assert_eq!(
            event,
            DuckEvent::ToolCall {
                id: "c2".to_string(),
                name: "echo".to_string(),
                arguments: Value::Null,
            }
        );
    }

    #[test]
    fn stream_markers_are_recognised() {
        assert_eq!(parse_event("[DONE]"), DuckEvent::Done);
        assert_eq!(
            parse_event("[CHAT_TITLE:Moscow weather]"),
            DuckEvent::Title("Moscow weather".to_string())
        );
        assert_eq!(parse_event("[PING]"), DuckEvent::Other);
        assert_eq!(parse_event("not json"), DuckEvent::Other);
    }

    #[test]
    fn a_refusal_is_told_apart_from_an_answer() {
        assert!(is_challenge_refusal(
            reqwest::StatusCode::from_u16(418).unwrap(),
            r#"{"type":"ERR_BN_LIMIT"}"#
        ));
        assert!(!is_challenge_refusal(
            reqwest::StatusCode::from_u16(400).unwrap(),
            r#"{"type":"ERR_BAD_REQUEST"}"#
        ));
    }

    #[test]
    fn the_body_declares_tools_and_reasoning() {
        let body = chat_body("gpt-6-luna", &[json!({ "role": "user" })], true, "none");
        assert_eq!(body["canUseTools"], json!(true));
        assert_eq!(body["reasoningEffort"], json!("none"));
        assert_eq!(body["messages"].as_array().map(Vec::len), Some(1));
    }
}
