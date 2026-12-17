//! Окно контекста у сервера: поля каталога моделей и запасные адреса локальных серверов.
//! Обученную длину модели за рабочее окно не выдаём: сжатие выключилось бы, а сервер резал бы запрос молча.

use serde_json::Value;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

const CATALOG_TIMEOUT: Duration = Duration::from_secs(5);
const ROOT_TIMEOUT: Duration = Duration::from_secs(3);
/// Сервер, который окна не назвал, не спрашиваем снова раньше этого срока.
const MISS_TTL: Duration = Duration::from_secs(300);

static MISSES: LazyLock<Mutex<HashMap<(String, String), Instant>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

type Auth<'a> = &'a (dyn Fn(reqwest::RequestBuilder) -> reqwest::RequestBuilder + Send + Sync);

pub(crate) struct Probe<'a> {
    pub client: &'a reqwest::Client,
    /// Без завершающего `/`, обычно с `/v1`.
    pub base_url: &'a str,
    pub model: &'a str,
    /// Каталог моделей протокола (`/models`, у Gemini — `/models/{model}`).
    pub catalog_url: String,
    /// Пробовать адреса llama.cpp, llama-swap, Ollama и LM Studio у корня сервера.
    pub local_servers: bool,
    pub auth: Auth<'a>,
}

/// Чем кончился опрос: `Later` — сервер есть, но модель ещё не загружена.
enum Found {
    Window(u32),
    Later,
    Nothing,
}

pub(crate) async fn probe(probe: &Probe<'_>) -> Option<u32> {
    let key = (probe.base_url.to_string(), probe.model.to_string());
    if missed_recently(&key) {
        return None;
    }
    match find(probe).await {
        Found::Window(tokens) => Some(tokens),
        Found::Later => None,
        Found::Nothing => {
            if let Ok(mut misses) = MISSES.lock() {
                misses.insert(key, Instant::now());
            }
            None
        }
    }
}

fn missed_recently(key: &(String, String)) -> bool {
    MISSES
        .lock()
        .ok()
        .and_then(|misses| misses.get(key).copied())
        .is_some_and(|at| at.elapsed() < MISS_TTL)
}

async fn find(probe: &Probe<'_>) -> Found {
    let catalog = get_json(probe, &probe.catalog_url, CATALOG_TIMEOUT).await;
    if let Some(tokens) = catalog
        .as_ref()
        .and_then(|body| window_from_models(body, probe.model))
    {
        return Found::Window(tokens);
    }
    if !probe.local_servers {
        return Found::Nothing;
    }
    let root = server_root(probe.base_url);
    if catalog
        .as_ref()
        .is_some_and(|body| is_llama_swap(body, probe.model))
    {
        return llama_swap(probe, &root).await;
    }
    let urls = ["props", "api/ps", "api/v1/models", "api/v0/models"].map(|p| format!("{root}/{p}"));
    let (props, ollama, lm_v1, lm_v0) = futures::join!(
        get_json(probe, &urls[0], ROOT_TIMEOUT),
        get_json(probe, &urls[1], ROOT_TIMEOUT),
        get_json(probe, &urls[2], ROOT_TIMEOUT),
        get_json(probe, &urls[3], ROOT_TIMEOUT),
    );
    let window = props.as_ref().and_then(props_window).or_else(|| {
        [&ollama, &lm_v1, &lm_v0]
            .into_iter()
            .flatten()
            .find_map(|body| window_from_models(body, probe.model))
    });
    match window {
        Some(tokens) => Found::Window(tokens),
        // Сервер ответил, но модель не загружена: окно появится после первого запроса.
        None if [props, ollama, lm_v1, lm_v0].iter().any(Option::is_some) => Found::Later,
        None => Found::Nothing,
    }
}

/// llama-swap: окно знает только запущенный llama.cpp за ним. Спящую модель не будим:
/// запрос к `/upstream` загрузил бы её на видеокарту.
async fn llama_swap(probe: &Probe<'_>, root: &str) -> Found {
    let running = get_json(probe, &format!("{root}/running"), ROOT_TIMEOUT).await;
    let ready = running
        .as_ref()
        .and_then(|body| body.get("running")?.as_array().cloned())
        .is_some_and(|list| {
            list.iter().any(|item| {
                item.get("model").and_then(Value::as_str) == Some(probe.model)
                    && item.get("state").and_then(Value::as_str) == Some("ready")
            })
        });
    if !ready {
        return Found::Later;
    }
    let upstream = format!("{root}/upstream/{}", probe.model);
    if let Some(tokens) = get_json(probe, &format!("{upstream}/v1/models"), ROOT_TIMEOUT)
        .await
        .and_then(|body| window_from_models(&body, probe.model))
    {
        return Found::Window(tokens);
    }
    get_json(probe, &format!("{upstream}/props"), ROOT_TIMEOUT)
        .await
        .as_ref()
        .and_then(props_window)
        .map_or(Found::Nothing, Found::Window)
}

async fn get_json(probe: &Probe<'_>, url: &str, timeout: Duration) -> Option<Value> {
    let response = (probe.auth)(probe.client.get(url))
        .timeout(timeout)
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    response.json().await.ok()
}

/// `http://h:8095/v1` → `http://h:8095`: служебные адреса серверов лежат у корня.
fn server_root(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    base.strip_suffix("/v1").unwrap_or(base).to_string()
}

fn same_model(candidate: &str, model: &str) -> bool {
    let norm = |name: &str| {
        let name = name.strip_prefix("models/").unwrap_or(name);
        name.strip_suffix(":latest").unwrap_or(name).to_string()
    };
    norm(candidate) == norm(model)
}

fn find_entry<'a>(body: &'a Value, model: &str) -> Option<&'a Value> {
    for list in ["data", "models"] {
        if let Some(items) = body.get(list).and_then(Value::as_array) {
            return items.iter().find(|item| {
                ["id", "key", "name", "model"].iter().any(|field| {
                    item.get(field)
                        .and_then(Value::as_str)
                        .is_some_and(|name| same_model(name, model))
                })
            });
        }
    }
    // Один объект модели: Gemini `models.get`, Anthropic `models/{id}`.
    Some(body)
}

fn number_at(value: &Value, path: &[&str]) -> Option<u32> {
    let mut at = value;
    for key in path {
        at = at.get(key)?;
    }
    at.as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| *n >= super::MIN_CONTEXT_WINDOW)
}

/// Рабочее окно из строки каталога. `n_ctx_train`, `max_context_length` LM Studio и
/// длину из `/api/show` Ollama не берём: это обученная длина, а не выделенная сервером.
pub(crate) fn window_from_models(body: &Value, model: &str) -> Option<u32> {
    let entry = find_entry(body, model)?;
    let loaded = || {
        entry
            .get("loaded_instances")?
            .as_array()?
            .iter()
            .find_map(|instance| number_at(instance, &["config", "context_length"]))
    };
    number_at(entry, &["meta", "n_ctx"])
        .or_else(|| number_at(entry, &["max_model_len"]))
        .or_else(loaded)
        .or_else(|| number_at(entry, &["loaded_context_length"]))
        .or_else(|| number_at(entry, &["context_length"]))
        .or_else(|| number_at(entry, &["max_input_tokens"]))
        .or_else(|| number_at(entry, &["inputTokenLimit"]))
        .or_else(|| number_at(entry, &["top_provider", "context_length"]))
}

/// llama.cpp `/props`: окно слота, то самое, во что должен влезть запрос.
fn props_window(body: &Value) -> Option<u32> {
    number_at(body, &["default_generation_settings", "n_ctx"])
}

/// llama-swap помечает свои модели `owned_by` и `meta.llamaswap`.
fn is_llama_swap(body: &Value, model: &str) -> bool {
    body.get("data")
        .and_then(Value::as_array)
        .and_then(|items| {
            items
                .iter()
                .find(|item| item.get("id").and_then(Value::as_str) == Some(model))
        })
        .is_some_and(|entry| {
            entry.get("owned_by").and_then(Value::as_str) == Some("llama-swap")
                || entry.pointer("/meta/llamaswap").is_some()
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn each_server_names_its_working_window() {
        let cases = [
            // llama.cpp и llama-swap за ним: окно слота, а не обученная длина.
            json!({"data": [{"id": "q", "meta": {"n_ctx": 32768, "n_ctx_train": 262144}}]}),
            json!({"data": [{"id": "q", "max_model_len": 32768}]}),
            json!({"data": [{"id": "q", "context_length": 32768}]}),
            json!({"models": [{"name": "q:latest", "model": "q:latest", "context_length": 32768}]}),
            json!({"models": [{"key": "q", "max_context_length": 262144,
                "loaded_instances": [{"config": {"context_length": 32768}}]}]}),
            json!({"data": [{"id": "q", "loaded_context_length": 32768, "max_context_length": 262144}]}),
            json!({"data": [{"id": "q", "max_input_tokens": 32768}]}),
            json!({"name": "models/q", "inputTokenLimit": 32768}),
        ];
        for body in cases {
            assert_eq!(window_from_models(&body, "q"), Some(32768), "{body}");
        }
    }

    #[test]
    fn a_trained_length_alone_or_another_model_gives_nothing() {
        for body in [
            json!({"data": [{"id": "q", "meta": {"n_ctx_train": 262144}}]}),
            json!({"models": [{"key": "q", "max_context_length": 262144, "loaded_instances": []}]}),
            json!({"data": [{"id": "other", "context_length": 32768}]}),
            json!({"data": [{"id": "q", "context_length": 0}]}),
            json!({"data": [{"id": "q", "owned_by": "openai"}]}),
        ] {
            assert_eq!(window_from_models(&body, "q"), None, "{body}");
        }
    }

    /// Ответы, снятые с llama-swap владельца 2026-12-17.
    #[test]
    fn llama_swap_is_recognised_and_its_upstream_answers() {
        let swap = json!({"data": [{"id": "qwen4", "object": "model", "owned_by": "llama-swap",
            "meta": {"llamaswap": {"type": "model"}}, "status": {"value": "unloaded"}}]});
        assert!(is_llama_swap(&swap, "qwen4"));
        assert_eq!(window_from_models(&swap, "qwen4"), None);
        let upstream = json!({"data": [{"id": "qwen4", "owned_by": "strata", "max_model_len": 524288,
            "context_length": 524288, "meta": {"n_ctx": 524288}}]});
        assert!(!is_llama_swap(&upstream, "qwen4"));
        assert_eq!(window_from_models(&upstream, "qwen4"), Some(524288));
        let props = json!({"default_generation_settings": {"n_ctx": 524288}, "total_slots": 1});
        assert_eq!(props_window(&props), Some(524288));
    }

    #[test]
    fn the_root_drops_only_a_trailing_v1() {
        assert_eq!(server_root("http://h:8095/v1"), "http://h:8095");
        assert_eq!(server_root("http://h:8095/v1/"), "http://h:8095");
        assert_eq!(server_root("http://h:11434"), "http://h:11434");
        assert_eq!(server_root("https://x/api/v1beta"), "https://x/api/v1beta");
    }
}

#[cfg(test)]
mod http_tests {
    use crate::config::{ProviderEntry, ProviderProtocol};
    use crate::provider::LLMProvider;
    use crate::provider::compat_client::CompatClient;
    use crate::provider::openai_client::OpenAiProtocol;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Отвечает по пути запроса; неизвестный путь — 404. Возвращает базу `/v1` и журнал путей.
    async fn serve(routes: &[(&str, &str)]) -> (String, Arc<Mutex<Vec<String>>>) {
        let routes: HashMap<String, String> = routes
            .iter()
            .map(|(path, body)| (path.to_string(), body.to_string()))
            .collect();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buffer = [0u8; 4096];
                let n = socket.read(&mut buffer).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buffer[..n]).to_string();
                let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
                log.lock().unwrap().push(path.clone());
                let (status, body) = match routes.get(&path) {
                    Some(body) => ("200 OK", body.clone()),
                    None => ("404 Not Found", "{}".to_string()),
                };
                let reply = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        (base, seen)
    }

    fn client(base_url: &str, pinned: Option<u32>) -> CompatClient<OpenAiProtocol> {
        CompatClient::new(&ProviderEntry {
            name: "lm".into(),
            base_url: base_url.into(),
            api_key: Some("k".into()),
            model: "q".into(),
            protocol: ProviderProtocol::Openai,
            tools: Default::default(),
            keep_reasoning: false,
            context_window: pinned,
        })
        .unwrap()
    }

    const SWAP: &str =
        r#"{"data":[{"id":"q","owned_by":"llama-swap","meta":{"llamaswap":{"type":"model"}}}]}"#;

    #[tokio::test]
    async fn a_pinned_window_needs_no_server() {
        let window = client("http://127.0.0.1:9/v1", Some(65_536))
            .context_window()
            .await
            .unwrap();
        assert_eq!((window.tokens, window.pinned), (65_536, true));
    }

    /// Запрос к `/upstream` загрузил бы модель на видеокарту: спящую не трогаем и промахом не считаем.
    #[tokio::test]
    async fn a_sleeping_llama_swap_model_is_not_woken_and_is_asked_again_later() {
        let (base, seen) = serve(&[("/v1/models", SWAP), ("/running", r#"{"running":[]}"#)]).await;
        let provider = client(&base, None);
        assert_eq!(provider.context_window().await, None);
        assert_eq!(provider.context_window().await, None);
        let paths = seen.lock().unwrap().clone();
        assert!(
            !paths.iter().any(|p| p.starts_with("/upstream")),
            "{paths:?}"
        );
        assert_eq!(
            paths.iter().filter(|p| *p == "/v1/models").count(),
            2,
            "{paths:?}"
        );
    }

    #[tokio::test]
    async fn a_running_llama_swap_model_answers_through_upstream() {
        let (base, _) = serve(&[
            ("/v1/models", SWAP),
            ("/running", r#"{"running":[{"model":"q","state":"ready"}]}"#),
            (
                "/upstream/q/v1/models",
                r#"{"data":[{"id":"q","meta":{"n_ctx":524288}}]}"#,
            ),
        ])
        .await;
        let window = client(&base, None).context_window().await.unwrap();
        assert_eq!((window.tokens, window.pinned), (524_288, false));
    }

    #[tokio::test]
    async fn a_plain_llama_cpp_server_answers_from_props() {
        let (base, _) = serve(&[
            (
                "/v1/models",
                r#"{"data":[{"id":"q","owned_by":"llamacpp","meta":null}]}"#,
            ),
            (
                "/props",
                r#"{"default_generation_settings":{"n_ctx":8192}}"#,
            ),
        ])
        .await;
        assert_eq!(
            client(&base, None).context_window().await.unwrap().tokens,
            8_192
        );
    }

    #[tokio::test]
    async fn a_server_that_names_nothing_is_not_asked_again_at_once() {
        let (base, seen) = serve(&[("/v1/models", r#"{"data":[{"id":"q"}]}"#)]).await;
        let provider = client(&base, None);
        assert_eq!(provider.context_window().await, None);
        let first = seen.lock().unwrap().len();
        assert_eq!(provider.context_window().await, None);
        assert_eq!(seen.lock().unwrap().len(), first, "the miss is remembered");
    }
}
