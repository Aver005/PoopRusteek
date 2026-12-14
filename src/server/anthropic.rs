//! Диалект Anthropic Messages: `POST /v1/messages`, `POST /v1/messages/count_tokens`
//! и `GET /v1/models` в формате Anthropic. Разбор запроса, ответ и события SSE
//! живут здесь; выбор бэкенда, апстрим, инструменты и коды отказов общие с `openai`.
//! Ошибки любого слоя приводятся к конверту Anthropic в [`reshape_error`].

use super::http::{ApiBody, LogDetail, ServerContext, full_body, json_response};
use super::openai::{
    Chosen, KEEPALIVE, TOOL_HOLD, USAGE_WAIT_ROUTED, Upstream, UpstreamError, add_route_headers,
    await_first, models_response, read_body, resolve_backend, run_blocking_completion,
    run_tool_completion, spawn_tool_work, sse_stream_response, upstream_failure,
};
use super::routing;
use super::tools::{BridgedReply, ToolBridge, flatten_history};
use crate::agent::stream::{
    AFTER_STOP_GRACE, MAX_STREAM_BYTES, idle_timeout, oversized_stream_message,
};
use crate::provider::openai_compat::{
    ReasoningStreamSplitter, RequestDefaults, estimated_usage, split_reasoning,
};
use crate::provider::{
    ChatMessage, CompletionChunk, CompletionRequest, LLMProvider, ToolCall, Usage, estimate_tokens,
};
use http_body_util::BodyExt;
use hyper::body::{Bytes, Incoming};
use hyper::{Method, Request, Response, StatusCode, header};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;

/// Адрес диалекта; `None` — не наш маршрут (вызывающий отвечает 404).
pub(super) async fn route(
    request: Request<Incoming>,
    context: &Arc<ServerContext>,
) -> Option<Response<ApiBody>> {
    let path = request.uri().path().to_string();
    let path = path.strip_prefix("/v1").unwrap_or(&path).to_string();
    match (request.method().clone(), path.as_str()) {
        (Method::GET, "/models") => Some(models_list(context).await),
        (Method::POST, "/messages") => Some(messages(request, context).await),
        (Method::POST, "/messages/count_tokens") => Some(count_tokens(request).await),
        _ => None,
    }
}

// ── Ошибки: конверт Anthropic ──────────────────────────────────────────

/// Код и тип ошибки Anthropic по HTTP-коду (и тегу из тела OpenAI-слоя).
fn error_kind(status: StatusCode, code: Option<&str>) -> (StatusCode, &'static str) {
    if code == Some("overloaded") || status.as_u16() == 529 {
        let overloaded = StatusCode::from_u16(529).expect("529 is a valid status code");
        return (overloaded, "overloaded_error");
    }
    let kind = match status.as_u16() {
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        413 => "request_too_large",
        429 => "rate_limit_error",
        500..=599 => "api_error",
        _ => "invalid_request_error",
    };
    (status, kind)
}

fn envelope(kind: &str, message: &str) -> Value {
    json!({"type": "error", "error": {"type": kind, "message": message}})
}

fn bad_request(message: impl AsRef<str>) -> Response<ApiBody> {
    json_response(
        StatusCode::BAD_REQUEST,
        &envelope("invalid_request_error", message.as_ref()),
    )
}

fn retry_after_header(response: &mut Response<ApiBody>, wait: Option<Duration>) {
    if let Some(wait) = wait
        && let Ok(value) = header::HeaderValue::from_str(&wait.as_secs().max(1).to_string())
    {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
}

fn upstream_response(error: &UpstreamError) -> Response<ApiBody> {
    let (status, kind) = error_kind(error.status, error.code);
    let mut response = json_response(status, &envelope(kind, &routing::scrub(&error.message)));
    retry_after_header(&mut response, error.retry_after);
    response
}

/// Та же ошибка событием `error`: статус 200 уже ушёл клиенту.
fn upstream_frame(error: &UpstreamError) -> Bytes {
    let (_, kind) = error_kind(error.status, error.code);
    event(
        "error",
        json!({"error": {"type": kind, "message": routing::scrub(&error.message)}}),
    )
}

/// Ошибочный ответ любого слоя (транспорт, `openai`) в конверте Anthropic;
/// успешные и уже переведённые ответы не трогает. `Retry-After` сохраняется.
pub(super) async fn reshape_error(response: Response<ApiBody>) -> Response<ApiBody> {
    let status = response.status();
    if !status.is_client_error() && !status.is_server_error() {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let bytes = body
        .collect()
        .await
        .map(|collected| collected.to_bytes())
        .unwrap_or_default();
    let parsed: Option<Value> = serde_json::from_slice(&bytes).ok();
    if parsed
        .as_ref()
        .is_some_and(|value| value["type"] == "error")
    {
        return Response::from_parts(parts, full_body(bytes));
    }
    let error = parsed.as_ref().map(|value| &value["error"]);
    let message = error
        .and_then(|error| error["message"].as_str())
        .or(status.canonical_reason())
        .unwrap_or("request failed")
        .to_string();
    let code = error.and_then(|error| error["code"].as_str());
    let (status, kind) = error_kind(status, code);
    parts.status = status;
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/json"),
    );
    let payload = serde_json::to_vec(&envelope(kind, &message)).unwrap_or_default();
    Response::from_parts(parts, full_body(payload))
}

// ── Разбор запроса ─────────────────────────────────────────────────────

#[derive(Deserialize)]
struct WireRequest {
    model: String,
    #[serde(default)]
    max_tokens: Option<u32>,
    #[serde(default)]
    system: Option<Value>,
    messages: Vec<WireMessage>,
    #[serde(default)]
    tools: Option<Value>,
    #[serde(default)]
    tool_choice: Option<Value>,
    #[serde(default)]
    temperature: Option<f32>,
    #[serde(default)]
    stream: Option<bool>,
}

#[derive(Deserialize)]
struct WireMessage {
    role: String,
    content: Value,
}

/// Запрос Anthropic в общих структурах. Инструменты и выбор — в форме OpenAI
/// для `ToolBridge::from_wire`; `stop_sequences` и `thinking` игнорируются.
pub(super) struct ParsedRequest {
    pub model: String,
    pub request: CompletionRequest,
    pub tools: Option<Value>,
    pub tool_choice: Option<Value>,
}

/// `max_tokens` обязателен у `/messages` и не нужен у `count_tokens`.
pub(super) fn parse_request(
    body: &[u8],
    defaults: &RequestDefaults,
    require_max_tokens: bool,
) -> Result<ParsedRequest, String> {
    let wire: WireRequest =
        serde_json::from_slice(body).map_err(|error| format!("invalid request body: {error}"))?;
    if require_max_tokens && wire.max_tokens.is_none_or(|tokens| tokens == 0) {
        return Err("`max_tokens` is required and must be at least 1".to_string());
    }
    let messages = convert_messages(wire.system.as_ref(), &wire.messages)?;
    Ok(ParsedRequest {
        tools: convert_tools(wire.tools.as_ref())?,
        tool_choice: convert_tool_choice(wire.tool_choice.as_ref())?,
        request: CompletionRequest {
            messages,
            tools: Vec::new(),
            model: wire.model.clone(),
            temperature: wire.temperature.unwrap_or(defaults.temperature),
            max_tokens: wire.max_tokens.unwrap_or(defaults.max_tokens),
            stream: wire.stream.unwrap_or(false),
        },
        model: wire.model,
    })
}

fn convert_tools(tools: Option<&Value>) -> Result<Option<Value>, String> {
    let items = match tools {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Array(items)) => items,
        Some(_) => return Err("`tools` must be an array".to_string()),
    };
    let mut converted = Vec::with_capacity(items.len());
    for (index, tool) in items.iter().enumerate() {
        let name = tool["name"]
            .as_str()
            .filter(|name| !name.trim().is_empty())
            .ok_or_else(|| format!("tools[{index}] needs a `name`"))?;
        // Серверные инструменты Anthropic (поиск, код) выполняет не клиент: у них нет схемы.
        let schema = match tool.get("input_schema") {
            Some(schema) if schema.is_object() => schema.clone(),
            None if tool["type"].as_str().is_none_or(|kind| kind == "custom") => {
                json!({"type": "object", "properties": {}})
            }
            _ => {
                return Err(format!(
                    "tools[{index}] (`{name}`) must be a custom tool with an `input_schema`"
                ));
            }
        };
        converted.push(json!({
            "type": "function",
            "function": {
                "name": name,
                "description": tool["description"].as_str().unwrap_or_default(),
                "parameters": schema,
            }
        }));
    }
    Ok(Some(Value::Array(converted)))
}

fn convert_tool_choice(choice: Option<&Value>) -> Result<Option<Value>, String> {
    let Some(choice) = choice.filter(|choice| !choice.is_null()) else {
        return Ok(None);
    };
    match choice["type"].as_str() {
        Some("auto") => Ok(Some(json!("auto"))),
        Some("any") => Ok(Some(json!("required"))),
        Some("none") => Ok(Some(json!("none"))),
        Some("tool") => {
            let name = choice["name"]
                .as_str()
                .ok_or("`tool_choice` of type \"tool\" needs a `name`")?;
            Ok(Some(
                json!({"type": "function", "function": {"name": name}}),
            ))
        }
        _ => Err("`tool_choice.type` must be auto, any, tool or none".to_string()),
    }
}

/// Текст из строки или массива блоков `text`; другой блок — отказ с понятным текстом.
fn text_of(content: &Value, at: &str) -> Result<String, String> {
    match content {
        Value::Null => Ok(String::new()),
        Value::String(text) => Ok(text.clone()),
        Value::Array(blocks) => {
            let mut texts = Vec::new();
            for block in blocks {
                match block["type"].as_str() {
                    Some("text") => texts.push(block["text"].as_str().unwrap_or_default()),
                    other => return Err(unsupported_block(other, at)),
                }
            }
            Ok(texts.join("\n"))
        }
        _ => Err(format!("{at} must be a string or an array of text blocks")),
    }
}

fn unsupported_block(kind: Option<&str>, at: &str) -> String {
    match kind {
        Some("image" | "document") => format!(
            "{at}: image and document blocks are not supported by this server (text, tool_use and tool_result only)"
        ),
        Some(other) => format!("{at}: unsupported content block type \"{other}\""),
        None => format!("{at}: content block without a `type`"),
    }
}

fn convert_messages(
    system: Option<&Value>,
    messages: &[WireMessage],
) -> Result<Vec<ChatMessage>, String> {
    let mut out = Vec::new();
    if let Some(system) = system {
        let text = text_of(system, "`system`")?;
        if !text.trim().is_empty() {
            out.push(ChatMessage::system(&text));
        }
    }
    // Имя инструмента по id вызова: у `tool_result` Anthropic имени нет.
    let mut names: HashMap<String, String> = HashMap::new();
    for (index, message) in messages.iter().enumerate() {
        let at = format!("messages[{index}]");
        match message.role.as_str() {
            "user" => user_message(&message.content, &at, &names, &mut out)?,
            "assistant" => assistant_message(&message.content, &at, &mut names, &mut out)?,
            other => {
                return Err(format!(
                    "{at}.role must be \"user\" or \"assistant\", got \"{other}\""
                ));
            }
        }
    }
    Ok(out)
}

fn blocks_of(content: &Value, at: &str) -> Result<Vec<Value>, String> {
    match content {
        Value::String(text) => Ok(vec![json!({"type": "text", "text": text})]),
        Value::Array(blocks) => Ok(blocks.clone()),
        _ => Err(format!(
            "{at}.content must be a string or an array of blocks"
        )),
    }
}

fn user_message(
    content: &Value,
    at: &str,
    names: &HashMap<String, String>,
    out: &mut Vec<ChatMessage>,
) -> Result<(), String> {
    let mut texts: Vec<String> = Vec::new();
    let mut results: Vec<ChatMessage> = Vec::new();
    for block in blocks_of(content, at)? {
        match block["type"].as_str() {
            Some("text") => texts.push(block["text"].as_str().unwrap_or_default().to_string()),
            Some("tool_result") => {
                let id = block["tool_use_id"]
                    .as_str()
                    .ok_or_else(|| format!("{at}: tool_result needs a `tool_use_id`"))?;
                let text = text_of(&block["content"], &format!("{at}: tool_result content"))?;
                let name = names.get(id).map(String::as_str).unwrap_or_default();
                let mut result = ChatMessage::tool_with_display(
                    id,
                    name,
                    &text,
                    &text,
                    block["is_error"].as_bool().unwrap_or(false),
                );
                if name.is_empty() {
                    result.name = None;
                }
                results.push(result);
            }
            other => return Err(unsupported_block(other, at)),
        }
    }
    // Результаты идут раньше текста, как этого требует и сам Anthropic.
    out.extend(results);
    if !texts.is_empty() {
        out.push(ChatMessage::user(&texts.join("\n")));
    }
    Ok(())
}

fn assistant_message(
    content: &Value,
    at: &str,
    names: &mut HashMap<String, String>,
    out: &mut Vec<ChatMessage>,
) -> Result<(), String> {
    let mut texts: Vec<String> = Vec::new();
    let mut calls: Vec<ToolCall> = Vec::new();
    for block in blocks_of(content, at)? {
        match block["type"].as_str() {
            Some("text") => texts.push(block["text"].as_str().unwrap_or_default().to_string()),
            Some("tool_use") => {
                let id = block["id"]
                    .as_str()
                    .ok_or_else(|| format!("{at}: tool_use needs an `id`"))?;
                let name = block["name"]
                    .as_str()
                    .ok_or_else(|| format!("{at}: tool_use needs a `name`"))?;
                names.insert(id.to_string(), name.to_string());
                calls.push(ToolCall {
                    id: id.to_string(),
                    name: name.to_string(),
                    arguments: block
                        .get("input")
                        .filter(|input| !input.is_null())
                        .cloned()
                        .unwrap_or_else(|| json!({})),
                    provider_state: None,
                });
            }
            // Рассуждения прошлых ходов модели не нужны: подпись всё равно чужая.
            Some("thinking" | "redacted_thinking") => {}
            other => return Err(unsupported_block(other, at)),
        }
    }
    let text = texts.join("\n");
    if text.is_empty() && calls.is_empty() {
        return Ok(());
    }
    let mut message = ChatMessage::assistant(&text);
    message.tool_calls = calls;
    out.push(message);
    Ok(())
}

// ── Ответ ──────────────────────────────────────────────────────────────

/// Что ответ называет о себе: id, эхо модели и оценка входа.
#[derive(Clone)]
struct Head {
    id: String,
    model: String,
    input_tokens: u32,
}

impl Head {
    fn new(model: &str, request: &CompletionRequest) -> Self {
        let texts: Vec<&str> = request
            .messages
            .iter()
            .map(|message| message.content.as_str())
            .collect();
        Self {
            id: format!("msg_{}", uuid::Uuid::new_v4().simple()),
            model: model.to_string(),
            input_tokens: estimated_usage(&texts, "").prompt_tokens,
        }
    }
}

/// Расход ответа: настоящий, если апстрим его назвал, иначе оценка.
struct Tokens {
    input: u32,
    output: u32,
    cache_read: Option<u32>,
    cache_write: Option<u32>,
}

impl Tokens {
    fn from_usage(usage: &Usage) -> Self {
        let cached = usage.cache_read_tokens.unwrap_or(0) + usage.cache_write_tokens.unwrap_or(0);
        Self {
            // У Anthropic `input_tokens` без кэша: он идёт отдельными полями.
            input: usage.prompt_tokens.saturating_sub(cached),
            output: usage.completion_tokens,
            cache_read: usage.cache_read_tokens,
            cache_write: usage.cache_write_tokens,
        }
    }

    fn estimated(input: u32, answer: &str) -> Self {
        Self {
            input,
            output: if answer.is_empty() {
                0
            } else {
                estimate_tokens(answer)
            },
            cache_read: None,
            cache_write: None,
        }
    }

    fn json(&self) -> Value {
        let mut usage = json!({"input_tokens": self.input, "output_tokens": self.output});
        if let Some(read) = self.cache_read {
            usage["cache_read_input_tokens"] = json!(read);
        }
        if let Some(write) = self.cache_write {
            usage["cache_creation_input_tokens"] = json!(write);
        }
        usage
    }
}

struct ToolUse {
    id: String,
    name: String,
    input: Value,
}

struct Reply {
    text: String,
    calls: Vec<ToolUse>,
}

impl Reply {
    fn from_bridged(reply: BridgedReply) -> Self {
        Self {
            text: reply.content,
            calls: reply
                .calls
                .into_iter()
                .map(|call| ToolUse {
                    id: tool_id(&call.id),
                    name: call.function.name,
                    input: input_value(&call.function.arguments),
                })
                .collect(),
        }
    }

    /// Текст ответа вместе с аргументами вызовов — для оценки выхода.
    fn output_text(&self) -> String {
        let mut text = self.text.clone();
        for call in &self.calls {
            text.push_str(&call.input.to_string());
        }
        text
    }
}

fn tool_id(id: &str) -> String {
    if id.starts_with("toolu_") {
        id.to_string()
    } else if id.is_empty() {
        format!("toolu_{}", uuid::Uuid::new_v4().simple())
    } else {
        format!("toolu_{}", id.strip_prefix("call_").unwrap_or(id))
    }
}

/// Аргументы вызова всегда объектом: `input` у Anthropic — JSON-объект.
fn input_value(arguments: &str) -> Value {
    if arguments.trim().is_empty() {
        return json!({});
    }
    match serde_json::from_str::<Value>(arguments) {
        Ok(value @ Value::Object(_)) => value,
        Ok(other) => json!({"value": other}),
        Err(_) => json!({"raw": arguments}),
    }
}

fn stop_reason(finish: &str, has_calls: bool) -> &'static str {
    if has_calls {
        return "tool_use";
    }
    match finish.to_ascii_lowercase().as_str() {
        "length" | "max_tokens" | "max_output_tokens" => "max_tokens",
        "tool_calls" | "tool_use" | "function_call" => "tool_use",
        "stop_sequence" => "stop_sequence",
        _ => "end_turn",
    }
}

fn message_json(head: &Head, reply: &Reply, stop: &str, tokens: &Tokens) -> Value {
    let mut content = Vec::new();
    if !reply.text.is_empty() || reply.calls.is_empty() {
        content.push(json!({"type": "text", "text": reply.text}));
    }
    for call in &reply.calls {
        content.push(
            json!({"type": "tool_use", "id": call.id, "name": call.name, "input": call.input}),
        );
    }
    json!({
        "id": head.id,
        "type": "message",
        "role": "assistant",
        "model": head.model,
        "content": content,
        "stop_reason": stop,
        "stop_sequence": null,
        "usage": tokens.json(),
    })
}

// ── События SSE ────────────────────────────────────────────────────────

fn event(kind: &str, mut data: Value) -> Bytes {
    data["type"] = json!(kind);
    Bytes::from(format!("event: {kind}\ndata: {data}\n\n"))
}

fn ping_frame() -> Bytes {
    event("ping", json!({}))
}

fn message_start(head: &Head) -> Bytes {
    event(
        "message_start",
        json!({"message": {
            "id": head.id,
            "type": "message",
            "role": "assistant",
            "model": head.model,
            "content": [],
            "stop_reason": null,
            "stop_sequence": null,
            "usage": {"input_tokens": head.input_tokens, "output_tokens": 1},
        }}),
    )
}

fn text_block_start(index: usize) -> Bytes {
    event(
        "content_block_start",
        json!({"index": index, "content_block": {"type": "text", "text": ""}}),
    )
}

fn text_delta(index: usize, text: &str) -> Bytes {
    event(
        "content_block_delta",
        json!({"index": index, "delta": {"type": "text_delta", "text": text}}),
    )
}

fn block_stop(index: usize) -> Bytes {
    event("content_block_stop", json!({"index": index}))
}

fn finish_frames(stop: &str, tokens: &Tokens) -> Vec<Bytes> {
    vec![
        event(
            "message_delta",
            json!({
                "delta": {"stop_reason": stop, "stop_sequence": null},
                "usage": tokens.json(),
            }),
        ),
        event("message_stop", json!({})),
    ]
}

/// Готовый ответ событиями: текст одним блоком, каждый вызов — своим.
fn reply_events(head: &Head, reply: &Reply, stop: &str, tokens: &Tokens) -> Vec<Bytes> {
    let mut frames = vec![message_start(head)];
    let mut index = 0;
    if !reply.text.is_empty() {
        frames.push(text_block_start(index));
        frames.push(text_delta(index, &reply.text));
        frames.push(block_stop(index));
        index += 1;
    }
    for call in &reply.calls {
        frames.push(event(
            "content_block_start",
            json!({"index": index, "content_block": {
                "type": "tool_use", "id": call.id, "name": call.name, "input": {},
            }}),
        ));
        frames.push(event(
            "content_block_delta",
            json!({"index": index, "delta": {
                "type": "input_json_delta", "partial_json": call.input.to_string(),
            }}),
        ));
        frames.push(block_stop(index));
        index += 1;
    }
    frames.extend(finish_frames(stop, tokens));
    frames
}

fn static_sse(frames: Vec<Bytes>) -> Response<ApiBody> {
    let mut body = Vec::new();
    for frame in frames {
        body.extend_from_slice(&frame);
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(full_body(body))
        .expect("static response parts are valid")
}

// ── Исполнение ─────────────────────────────────────────────────────────

async fn messages(request: Request<Incoming>, context: &Arc<ServerContext>) -> Response<ApiBody> {
    let body = match read_body(request).await {
        Ok(body) => body,
        Err(response) => return reshape_error(*response).await,
    };
    let parsed = match parse_request(&body, &context.defaults, true) {
        Ok(parsed) => parsed,
        Err(message) => return bad_request(message),
    };
    let bridge = match ToolBridge::from_wire(parsed.tools.as_ref(), parsed.tool_choice.as_ref()) {
        Ok(bridge) => bridge,
        Err(message) => return bad_request(message),
    };
    let Chosen {
        provider,
        model: chosen_model,
        routed,
    } = match resolve_backend(&parsed.model, context) {
        Ok(chosen) => chosen,
        Err(response) => return reshape_error(*response).await,
    };

    let public_model = parsed.model;
    let mut internal = parsed.request;
    internal.model = chosen_model.clone();
    // Родной протокол знает вызовы в истории; остальным они нужны текстом.
    let native = provider.native_tools();
    if !native {
        flatten_history(&mut internal.messages);
    }
    if let Some(bridge) = &bridge {
        if native {
            bridge.declare(&mut internal);
        } else {
            bridge.prepare(&mut internal);
        }
    }

    let head = Head::new(&public_model, &internal);
    let streaming = internal.stream;
    let with_tools = bridge.is_some();
    let observer = Arc::clone(&provider);
    let mut response = match (bridge, streaming, routed) {
        (Some(bridge), true, _) => tool_stream(provider, internal, bridge, head, routed).await,
        (Some(bridge), false, _) => tool_blocking(provider, internal, bridge, head).await,
        (None, true, false) => text_stream(provider, internal, head),
        (None, true, true) => held_text_stream(provider, internal, head).await,
        (None, false, _) => text_blocking(provider, internal, head).await,
    };
    if routed {
        add_route_headers(&mut response, &observer);
    }
    response.extensions_mut().insert(LogDetail(format!(
        "model={public_model} → {chosen_model}{}{}",
        if streaming { " (stream)" } else { "" },
        if with_tools { " (tools)" } else { "" }
    )));
    response
}

async fn text_blocking(
    provider: Arc<dyn LLMProvider>,
    request: CompletionRequest,
    head: Head,
) -> Response<ApiBody> {
    let response = match run_blocking_completion(&provider, request).await {
        Ok(response) => response,
        Err(error_response) => return reshape_error(*error_response).await,
    };
    let (_, text) = split_reasoning(&response.content);
    let tokens = response
        .usage
        .as_ref()
        .map(Tokens::from_usage)
        .unwrap_or_else(|| Tokens::estimated(head.input_tokens, &text));
    let stop = stop_reason(response.finish_reason.as_deref().unwrap_or("stop"), false);
    let reply = Reply {
        text,
        calls: Vec::new(),
    };
    json_response(StatusCode::OK, &message_json(&head, &reply, stop, &tokens))
}

async fn tool_blocking(
    provider: Arc<dyn LLMProvider>,
    request: CompletionRequest,
    bridge: ToolBridge,
    head: Head,
) -> Response<ApiBody> {
    match run_tool_completion(&provider, &request, &bridge).await {
        Ok((reply, finish)) => {
            let reply = Reply::from_bridged(reply);
            let stop = stop_reason(&finish, !reply.calls.is_empty());
            let tokens = Tokens::estimated(head.input_tokens, &reply.output_text());
            json_response(StatusCode::OK, &message_json(&head, &reply, stop, &tokens))
        }
        Err(error) => upstream_response(&error),
    }
}

/// Поток без инструментов: ответ сразу, ошибка после этого — событием `error`.
fn text_stream(
    provider: Arc<dyn LLMProvider>,
    request: CompletionRequest,
    head: Head,
) -> Response<ApiBody> {
    sse_stream_response(move |body_tx| async move {
        let upstream = Upstream::start(provider, request);
        text_bridge(upstream, VecDeque::new(), head, Duration::ZERO, body_tx).await;
    })
}

/// Поток через шлюз: пока апстрим не дал первый чанк, отказ остаётся настоящим HTTP-кодом.
async fn held_text_stream(
    provider: Arc<dyn LLMProvider>,
    request: CompletionRequest,
    head: Head,
) -> Response<ApiBody> {
    let mut upstream = Upstream::start(provider, request);
    let backlog = match await_first(&mut upstream).await {
        Ok(backlog) => backlog,
        Err(error) => return upstream_response(&error),
    };
    sse_stream_response(move |body_tx| {
        text_bridge(upstream, backlog, head, USAGE_WAIT_ROUTED, body_tx)
    })
}

/// Блок текста, открытый в потоке: нужен, чтобы закрыть его перед концом.
struct TextBlock {
    open: bool,
}

impl TextBlock {
    fn frames(&mut self, text: &str) -> Vec<Bytes> {
        if text.is_empty() {
            return Vec::new();
        }
        let mut frames = Vec::new();
        if !self.open {
            self.open = true;
            frames.push(text_block_start(0));
        }
        frames.push(text_delta(0, text));
        frames
    }
}

/// Насос потока без инструментов: чанки апстрима в события Anthropic.
/// Клиент ушёл — апстрим гасится сразу, `<think>` в ответ не попадает.
async fn text_bridge(
    upstream: Upstream,
    mut backlog: VecDeque<CompletionChunk>,
    head: Head,
    usage_wait: Duration,
    body_tx: UnboundedSender<Bytes>,
) {
    let Upstream {
        mut task,
        mut chunks,
        discard,
    } = upstream;
    let mut aborted = body_tx.send(message_start(&head)).is_err();
    let mut splitter = ReasoningStreamSplitter::new();
    let mut block = TextBlock { open: false };
    let mut answer = String::new();
    let mut finish: Option<String> = None;
    let mut usage: Option<Usage> = None;
    let mut finish_seen: Option<tokio::time::Instant> = None;
    let mut received = 0usize;
    let mut quiet_since = Instant::now();
    while !aborted {
        let chunk = match backlog.pop_front() {
            Some(chunk) => chunk,
            None => {
                let wait = match finish_seen {
                    Some(seen) => usage_wait.saturating_sub(seen.elapsed()),
                    None => KEEPALIVE,
                };
                tokio::select! {
                    biased;
                    () = body_tx.closed() => {
                        aborted = true;
                        break;
                    }
                    next = tokio::time::timeout(wait, chunks.recv()) => match next {
                        Ok(Some(chunk)) => chunk,
                        Ok(None) => break,
                        Err(_elapsed) if finish_seen.is_some() => break,
                        Err(_elapsed) => {
                            if quiet_since.elapsed() >= idle_timeout() {
                                let _ = body_tx.send(upstream_frame(&UpstreamError::idle()));
                                aborted = true;
                                break;
                            }
                            // Апстрим думает: ping держит соединение, пока нет текста.
                            if body_tx.send(ping_frame()).is_err() {
                                aborted = true;
                                break;
                            }
                            continue;
                        }
                    },
                }
            }
        };
        quiet_since = Instant::now();
        if chunk.usage.is_some() {
            usage = chunk.usage.clone();
        }
        if chunk.finish_reason.is_some() {
            finish = chunk.finish_reason.clone();
        }
        received += chunk.content.len();
        if received > MAX_STREAM_BYTES {
            let error = UpstreamError::new(StatusCode::BAD_GATEWAY, oversized_stream_message());
            let _ = body_tx.send(upstream_frame(&error));
            aborted = true;
            break;
        }
        if !chunk.content.is_empty() {
            let (_, content) = splitter.push(&chunk.content);
            answer.push_str(&content);
            for frame in block.frames(&content) {
                if body_tx.send(frame).is_err() {
                    aborted = true;
                }
            }
            if aborted {
                break;
            }
        }
        if finish.is_some() {
            if usage.is_some() || usage_wait.is_zero() {
                break;
            }
            finish_seen.get_or_insert_with(tokio::time::Instant::now);
        }
    }

    if !aborted {
        let (_, tail) = splitter.finish();
        answer.push_str(&tail);
        for frame in block.frames(&tail) {
            let _ = body_tx.send(frame);
        }
        match finish.as_deref() {
            // Причина конца пришла — ответ целый, поздняя ошибка его не портит.
            Some(reason) => {
                if block.open {
                    let _ = body_tx.send(block_stop(0));
                }
                let tokens = usage
                    .as_ref()
                    .map(Tokens::from_usage)
                    .unwrap_or_else(|| Tokens::estimated(head.input_tokens, &answer));
                for frame in finish_frames(stop_reason(reason, false), &tokens) {
                    let _ = body_tx.send(frame);
                }
                drop(body_tx);
                if let Ok(joined) = tokio::time::timeout(AFTER_STOP_GRACE, &mut task).await
                    && let Some(failure) = upstream_failure(joined)
                {
                    tracing::debug!(
                        "server: upstream failed after finishing: {}",
                        failure.message
                    );
                }
            }
            None => {
                let failure =
                    upstream_failure((&mut task).await).unwrap_or_else(UpstreamError::closed_early);
                let _ = body_tx.send(upstream_frame(&failure));
            }
        }
    }

    // Сначала гасим апстрим: иначе он жжёт токены, пока сессию удаляют.
    drop(task);
    discard.now().await;
}

/// Поток с инструментами: ответ копится целиком. Через шлюз ждём порог ради честного
/// кода, иначе — SSE с ping, пока апстрим работает.
async fn tool_stream(
    provider: Arc<dyn LLMProvider>,
    request: CompletionRequest,
    bridge: ToolBridge,
    head: Head,
    routed: bool,
) -> Response<ApiBody> {
    let mut work = spawn_tool_work(provider, request, bridge);
    if routed {
        match tokio::time::timeout(TOOL_HOLD, &mut work).await {
            Ok(Ok(Ok((reply, finish)))) => return static_sse(tool_events(&head, reply, &finish)),
            Ok(Ok(Err(error))) => return upstream_response(&error),
            Ok(Err(join_error)) => {
                let error = UpstreamError::task_failed("the completion task", &join_error);
                return upstream_response(&error);
            }
            Err(_elapsed) => {}
        }
    }
    sse_stream_response(move |body_tx| async move {
        // Первые байты уходят сразу: клиент видит, что соединение живо.
        if body_tx.send(ping_frame()).is_err() {
            return;
        }
        let joined = loop {
            match tokio::time::timeout(KEEPALIVE, &mut work).await {
                Ok(joined) => break joined,
                Err(_elapsed) => {
                    if body_tx.send(ping_frame()).is_err() {
                        return;
                    }
                }
            }
        };
        let frames = match joined {
            Ok(Ok((reply, finish))) => tool_events(&head, reply, &finish),
            Ok(Err(error)) => vec![upstream_frame(&error)],
            Err(join_error) => {
                let error = UpstreamError::task_failed("the completion task", &join_error);
                vec![upstream_frame(&error)]
            }
        };
        for frame in frames {
            let _ = body_tx.send(frame);
        }
    })
}

fn tool_events(head: &Head, reply: BridgedReply, finish: &str) -> Vec<Bytes> {
    let reply = Reply::from_bridged(reply);
    let stop = stop_reason(finish, !reply.calls.is_empty());
    let tokens = Tokens::estimated(head.input_tokens, &reply.output_text());
    reply_events(head, &reply, stop, &tokens)
}

// ── Каталог моделей и подсчёт токенов ──────────────────────────────────

/// `GET /v1/models` в формате Anthropic: тот же каталог, что у OpenAI-диалекта.
async fn models_list(context: &Arc<ServerContext>) -> Response<ApiBody> {
    let response = models_response(context);
    if !response.status().is_success() {
        return reshape_error(response).await;
    }
    let bytes = response
        .into_body()
        .collect()
        .await
        .map(|collected| collected.to_bytes())
        .unwrap_or_default();
    let listed: Value = serde_json::from_slice(&bytes).unwrap_or_default();
    let data: Vec<Value> = listed["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|model| {
            let id = model["id"].as_str()?;
            let created =
                chrono::DateTime::from_timestamp(model["created"].as_i64().unwrap_or(0), 0)
                    .unwrap_or_default()
                    .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
            Some(json!({"type": "model", "id": id, "display_name": id, "created_at": created}))
        })
        .collect();
    json_response(
        StatusCode::OK,
        &json!({
            "first_id": data.first().map(|model| model["id"].clone()),
            "last_id": data.last().map(|model| model["id"].clone()),
            "has_more": false,
            "data": data,
        }),
    )
}

/// `POST /v1/messages/count_tokens`: оценка по тому же эвристическому счёту, что и расход.
async fn count_tokens(request: Request<Incoming>) -> Response<ApiBody> {
    let body = match read_body(request).await {
        Ok(body) => body,
        Err(response) => return reshape_error(*response).await,
    };
    let defaults = RequestDefaults {
        temperature: 0.0,
        max_tokens: 1,
    };
    let parsed = match parse_request(&body, &defaults, false) {
        Ok(parsed) => parsed,
        Err(message) => return bad_request(message),
    };
    let mut texts: Vec<String> = parsed
        .request
        .messages
        .iter()
        .map(|message| message.content.clone())
        .collect();
    if let Some(tools) = &parsed.tools {
        texts.push(tools.to_string());
    }
    let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
    let input = estimated_usage(&refs, "").prompt_tokens;
    json_response(StatusCode::OK, &json!({"input_tokens": input}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::fake::FakeProvider;

    fn defaults() -> RequestDefaults {
        RequestDefaults {
            temperature: 0.7,
            max_tokens: 1024,
        }
    }

    fn parse(body: Value) -> Result<ParsedRequest, String> {
        parse_request(body.to_string().as_bytes(), &defaults(), true)
    }

    fn simple_request() -> CompletionRequest {
        parse(json!({
            "model": "m", "max_tokens": 10,
            "messages": [{"role": "user", "content": "hi"}],
        }))
        .expect("valid request")
        .request
    }

    fn head() -> Head {
        Head {
            id: "msg_test".to_string(),
            model: "claude-x".to_string(),
            input_tokens: 7,
        }
    }

    fn text(frame: &Bytes) -> String {
        String::from_utf8(frame.to_vec()).expect("utf-8 frame")
    }

    fn names(frames: &[Bytes]) -> Vec<String> {
        frames
            .iter()
            .map(|frame| {
                text(frame)
                    .lines()
                    .next()
                    .and_then(|line| line.strip_prefix("event: "))
                    .unwrap_or_default()
                    .to_string()
            })
            .collect()
    }

    fn data(frame: &Bytes) -> Value {
        let line = text(frame)
            .lines()
            .find_map(|line| line.strip_prefix("data: ").map(str::to_string))
            .expect("data line");
        serde_json::from_str(&line).expect("json data")
    }

    // ── разбор запроса ────────────────────────────────────────────────

    #[test]
    fn max_tokens_is_required() {
        let error = parse(json!({"model": "m", "messages": []})).err().unwrap();
        assert!(error.contains("max_tokens"), "{error}");
        let error = parse(json!({"model": "m", "max_tokens": 0, "messages": []}))
            .err()
            .unwrap();
        assert!(error.contains("max_tokens"), "{error}");
        assert!(parse_request(br#"{"model":"m","messages":[]}"#, &defaults(), false).is_ok());
    }

    #[test]
    fn a_broken_body_is_a_message_not_a_panic() {
        let error = parse_request(b"{", &defaults(), true).err().unwrap();
        assert!(error.starts_with("invalid request body"), "{error}");
        let error = parse_request(br#"{"max_tokens":5,"messages":[]}"#, &defaults(), true)
            .err()
            .unwrap();
        assert!(error.contains("model"), "{error}");
    }

    #[test]
    fn system_accepts_a_string_and_text_blocks() {
        for system in [
            json!("be brief"),
            json!([{"type": "text", "text": "be ", "cache_control": {"type": "ephemeral"}}, {"type": "text", "text": "brief"}]),
        ] {
            let parsed = parse(json!({
                "model": "m", "max_tokens": 5, "system": system,
                "messages": [{"role": "user", "content": "hi"}],
            }))
            .unwrap();
            let first = &parsed.request.messages[0];
            assert_eq!(first.role, crate::provider::Role::System);
            assert!(first.content.contains("brief"));
        }
    }

    #[test]
    fn content_blocks_text_tool_use_and_tool_result_become_internal_messages() {
        let parsed = parse(json!({
            "model": "m", "max_tokens": 50, "temperature": 0.2, "stream": true,
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "list files"}]},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "hm", "signature": "x"},
                    {"type": "text", "text": "ok"},
                    {"type": "tool_use", "id": "toolu_1", "name": "ls", "input": {"path": "."}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": [{"type": "text", "text": "a.txt"}], "is_error": true},
                    {"type": "text", "text": "thanks"}
                ]}
            ],
        }))
        .unwrap();
        let request = parsed.request;
        assert_eq!(request.max_tokens, 50);
        assert!(request.stream);
        assert!((request.temperature - 0.2).abs() < f32::EPSILON);
        let messages = &request.messages;
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[1].content, "ok");
        assert_eq!(messages[1].tool_calls[0].id, "toolu_1");
        assert_eq!(messages[1].tool_calls[0].arguments, json!({"path": "."}));
        // Результат стоит раньше текста того же сообщения, имя взято из вызова.
        assert_eq!(messages[2].role, crate::provider::Role::Tool);
        assert_eq!(messages[2].tool_call_id.as_deref(), Some("toolu_1"));
        assert_eq!(messages[2].name.as_deref(), Some("ls"));
        assert_eq!(messages[2].content, "a.txt");
        assert!(messages[2].tool_error);
        assert_eq!(messages[3].content, "thanks");
    }

    #[test]
    fn a_tool_result_may_be_a_plain_string() {
        let parsed = parse(json!({
            "model": "m", "max_tokens": 5,
            "messages": [{"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t9", "content": "done"}
            ]}],
        }))
        .unwrap();
        let result = &parsed.request.messages[0];
        assert_eq!(result.content, "done");
        assert!(!result.tool_error);
        assert_eq!(result.name, None);
    }

    #[test]
    fn images_are_refused_with_a_clear_message() {
        let error = parse(json!({
            "model": "m", "max_tokens": 5,
            "messages": [{"role": "user", "content": [
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}}
            ]}],
        }))
        .err()
        .unwrap();
        assert!(error.contains("image"), "{error}");
        assert!(error.contains("messages[0]"), "{error}");
    }

    #[test]
    fn an_unknown_role_is_refused() {
        let error = parse(json!({
            "model": "m", "max_tokens": 5,
            "messages": [{"role": "system", "content": "x"}],
        }))
        .err()
        .unwrap();
        assert!(error.contains("role"), "{error}");
    }

    #[test]
    fn tools_and_tool_choice_take_the_openai_shape_for_the_bridge() {
        let parsed = parse(json!({
            "model": "m", "max_tokens": 5,
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{"name": "ls", "description": "list", "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}}}],
            "tool_choice": {"type": "tool", "name": "ls"},
        }))
        .unwrap();
        let tools = parsed.tools.expect("tools");
        assert_eq!(tools[0]["function"]["name"], "ls");
        assert_eq!(tools[0]["function"]["parameters"]["type"], "object");
        assert_eq!(parsed.tool_choice.unwrap()["function"]["name"], "ls");
        assert!(ToolBridge::from_wire(Some(&tools), Some(&json!("required"))).is_ok());
    }

    #[test]
    fn tool_choice_modes_map_and_junk_is_refused() {
        for (wire, expected) in [
            (json!({"type": "auto"}), json!("auto")),
            (json!({"type": "any"}), json!("required")),
            (json!({"type": "none"}), json!("none")),
        ] {
            assert_eq!(convert_tool_choice(Some(&wire)).unwrap(), Some(expected));
        }
        assert!(convert_tool_choice(Some(&json!({"type": "wat"}))).is_err());
        assert!(convert_tool_choice(Some(&json!({"type": "tool"}))).is_err());
        assert_eq!(convert_tool_choice(None).unwrap(), None);
    }

    #[test]
    fn a_server_side_tool_without_a_schema_is_refused() {
        let error = convert_tools(Some(
            &json!([{"type": "web_search_20250305", "name": "web_search"}]),
        ))
        .err()
        .unwrap();
        assert!(error.contains("web_search"), "{error}");
    }

    // ── ответ ─────────────────────────────────────────────────────────

    #[test]
    fn stop_reasons_follow_the_finish_reason() {
        assert_eq!(stop_reason("stop", false), "end_turn");
        assert_eq!(stop_reason("length", false), "max_tokens");
        assert_eq!(stop_reason("MAX_TOKENS", false), "max_tokens");
        assert_eq!(stop_reason("tool_calls", false), "tool_use");
        assert_eq!(stop_reason("stop", true), "tool_use");
        assert_eq!(stop_reason("stop_sequence", false), "stop_sequence");
    }

    #[test]
    fn a_message_carries_text_and_tool_use_blocks() {
        let reply = Reply {
            text: "calling".to_string(),
            calls: vec![ToolUse {
                id: "toolu_a".to_string(),
                name: "ls".to_string(),
                input: json!({"path": "."}),
            }],
        };
        let tokens = Tokens::estimated(7, &reply.output_text());
        let message = message_json(&head(), &reply, "tool_use", &tokens);
        assert_eq!(message["type"], "message");
        assert_eq!(message["role"], "assistant");
        assert_eq!(message["model"], "claude-x");
        assert!(message["id"].as_str().unwrap().starts_with("msg_"));
        assert_eq!(message["content"][0]["type"], "text");
        assert_eq!(message["content"][1]["type"], "tool_use");
        assert_eq!(message["content"][1]["input"], json!({"path": "."}));
        assert_eq!(message["stop_reason"], "tool_use");
        assert!(message["stop_sequence"].is_null());
        assert_eq!(message["usage"]["input_tokens"], 7);
        assert!(message["usage"]["output_tokens"].as_u64().unwrap() > 0);
    }

    #[test]
    fn real_usage_wins_and_cache_is_reported_separately() {
        let usage = Usage {
            prompt_tokens: 100,
            completion_tokens: 20,
            total_tokens: 120,
            cache_read_tokens: Some(60),
            ..Usage::default()
        };
        let tokens = Tokens::from_usage(&usage);
        let value = tokens.json();
        assert_eq!(value["input_tokens"], 40);
        assert_eq!(value["output_tokens"], 20);
        assert_eq!(value["cache_read_input_tokens"], 60);
    }

    #[test]
    fn call_ids_become_toolu_and_arguments_an_object() {
        assert_eq!(tool_id("toolu_x"), "toolu_x");
        assert_eq!(tool_id("call_abc"), "toolu_abc");
        assert!(tool_id("").starts_with("toolu_"));
        assert_eq!(input_value(""), json!({}));
        assert_eq!(input_value(r#"{"a":1}"#), json!({"a": 1}));
        assert_eq!(input_value("[1]"), json!({"value": [1]}));
        assert_eq!(input_value("not json"), json!({"raw": "not json"}));
    }

    // ── события SSE ───────────────────────────────────────────────────

    #[test]
    fn a_tool_reply_streams_text_then_input_json() {
        let reply = Reply {
            text: "calling".to_string(),
            calls: vec![ToolUse {
                id: "toolu_a".to_string(),
                name: "ls".to_string(),
                input: json!({"path": "."}),
            }],
        };
        let tokens = Tokens::estimated(7, &reply.output_text());
        let frames = reply_events(&head(), &reply, "tool_use", &tokens);
        assert_eq!(
            names(&frames),
            [
                "message_start",
                "content_block_start",
                "content_block_delta",
                "content_block_stop",
                "content_block_start",
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_stop",
            ]
        );
        assert_eq!(data(&frames[2])["delta"]["type"], "text_delta");
        assert_eq!(data(&frames[4])["content_block"]["type"], "tool_use");
        assert_eq!(data(&frames[4])["index"], 1);
        let delta = data(&frames[5]);
        assert_eq!(delta["delta"]["type"], "input_json_delta");
        let partial: Value =
            serde_json::from_str(delta["delta"]["partial_json"].as_str().unwrap()).unwrap();
        assert_eq!(partial, json!({"path": "."}));
        assert_eq!(data(&frames[7])["delta"]["stop_reason"], "tool_use");
        assert_eq!(data(&frames[7])["usage"]["input_tokens"], 7);
    }

    async fn drain(mut rx: tokio::sync::mpsc::UnboundedReceiver<Bytes>) -> Vec<Bytes> {
        let mut frames = Vec::new();
        while let Some(frame) = rx.recv().await {
            frames.push(frame);
        }
        frames
    }

    #[tokio::test]
    async fn a_text_stream_has_the_full_event_sequence() {
        let provider: Arc<dyn LLMProvider> = Arc::new(FakeProvider::with_response("Hello"));
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let upstream = Upstream::start(provider, simple_request());
        text_bridge(upstream, VecDeque::new(), head(), Duration::ZERO, tx).await;
        let frames = drain(rx).await;
        assert_eq!(
            names(&frames),
            [
                "message_start",
                "content_block_start",
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_stop",
            ]
        );
        assert_eq!(data(&frames[0])["message"]["id"], "msg_test");
        assert_eq!(data(&frames[2])["delta"]["text"], "Hello");
        let last = data(&frames[4]);
        assert_eq!(last["delta"]["stop_reason"], "end_turn");
        assert!(last["usage"]["output_tokens"].as_u64().unwrap() > 0);
    }

    #[tokio::test]
    async fn reasoning_is_kept_out_of_the_text_blocks() {
        let provider: Arc<dyn LLMProvider> =
            Arc::new(FakeProvider::with_response("<think>secret</think>Answer"));
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let upstream = Upstream::start(provider, simple_request());
        text_bridge(upstream, VecDeque::new(), head(), Duration::ZERO, tx).await;
        let all: String = drain(rx).await.iter().map(text).collect();
        assert!(all.contains("Answer"));
        assert!(!all.contains("secret"));
    }

    // ── ошибки ────────────────────────────────────────────────────────

    #[test]
    fn failure_classes_map_to_anthropic_error_types() {
        let overloaded = StatusCode::from_u16(529).unwrap();
        for (status, code, want_status, want_kind) in [
            (400, None, 400, "invalid_request_error"),
            (401, None, 401, "authentication_error"),
            (403, None, 403, "permission_error"),
            (404, Some("model_not_found"), 404, "not_found_error"),
            (429, Some("rate_limit_exceeded"), 429, "rate_limit_error"),
            (429, Some("insufficient_quota"), 429, "rate_limit_error"),
            (502, Some("upstream_auth"), 502, "api_error"),
            (504, None, 504, "api_error"),
            (503, Some("gateway_starting"), 503, "api_error"),
        ] {
            let (mapped, kind) = error_kind(StatusCode::from_u16(status).unwrap(), code);
            assert_eq!((mapped.as_u16(), kind), (want_status, want_kind));
        }
        let (mapped, kind) = error_kind(StatusCode::SERVICE_UNAVAILABLE, Some("overloaded"));
        assert_eq!((mapped, kind), (overloaded, "overloaded_error"));
    }

    #[tokio::test]
    async fn an_openai_error_is_rewrapped_and_keeps_retry_after() {
        let error = UpstreamError::from_class(
            "slow down".to_string(),
            Some(crate::provider::failure::FailureClass::RateLimit { retry_after: None }),
            Some(Duration::from_secs(30)),
        );
        let reshaped = reshape_error(error.response()).await;
        assert_eq!(reshaped.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(reshaped.headers().get(header::RETRY_AFTER).unwrap(), "30");
        let body = reshaped.into_body().collect().await.unwrap().to_bytes();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["type"], "error");
        assert_eq!(value["error"]["type"], "rate_limit_error");
        assert_eq!(value["error"]["message"], "slow down");
    }

    #[tokio::test]
    async fn reshaping_leaves_success_and_finished_envelopes_alone() {
        let ok = json_response(StatusCode::OK, &json!({"data": []}));
        assert_eq!(reshape_error(ok).await.status(), StatusCode::OK);
        let done = json_response(
            StatusCode::BAD_REQUEST,
            &envelope("invalid_request_error", "x"),
        );
        let body = reshape_error(done)
            .await
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["error"]["message"], "x");
    }

    #[test]
    fn an_error_frame_is_an_error_event() {
        let error = UpstreamError::closed_early();
        let frame = upstream_frame(&error);
        assert_eq!(names(std::slice::from_ref(&frame)), ["error"]);
        let value = data(&frame);
        assert_eq!(value["type"], "error");
        assert_eq!(value["error"]["type"], "api_error");
    }
}
