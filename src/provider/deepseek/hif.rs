//! Заголовки `x-hif-leim` / `x-hif-dliq`: веб 2.10 берёт их GET-запросом без
//! токена и шлёт с запросом ответа. Срок жизни — `x-hif-ttl` секунд, иначе 600.

use crate::debug_log;
use reqwest::Client;
use reqwest::header::{HeaderMap, HeaderValue};
use serde_json::Value;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const SOURCES: [(&str, &str); 2] = [
    ("x-hif-leim", "https://hif-leim.deepseek.com/query"),
    ("x-hif-dliq", "https://hif-dliq.deepseek.com/query"),
];
const DEFAULT_TTL_SECS: u64 = 600;
/// Столько ждёт сайт; дольше не держим запрос ответа.
const FETCH_TIMEOUT: Duration = Duration::from_secs(3);
/// Неудача не повторяется на каждом запросе: следующая попытка через минуту.
const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(super) struct HifCache {
    slots: [Mutex<Slot>; 2],
}

#[derive(Default, Clone)]
struct Slot {
    value: Option<String>,
    fresh_until: Option<Instant>,
}

impl HifCache {
    /// Добавить свежие значения в заголовки. Сбой источника не мешает запросу.
    pub(super) async fn insert(&self, client: &Client, headers: &mut HeaderMap) {
        let identity = super::client::identity_only(headers);
        for (index, (name, url)) in SOURCES.iter().enumerate() {
            if let Some(value) = self.value(index, client, url, &identity).await
                && let Ok(value) = HeaderValue::from_str(&value)
            {
                headers.insert(*name, value);
            }
        }
    }

    async fn value(
        &self,
        index: usize,
        client: &Client,
        url: &str,
        identity: &HeaderMap,
    ) -> Option<String> {
        let cached = self.slots[index].lock().ok()?.clone();
        if cached
            .fresh_until
            .is_some_and(|until| Instant::now() < until)
        {
            return cached.value;
        }
        // Замок не держим через сетевой запрос (инвариант 2).
        let fetched = fetch(client, url, identity).await;
        let mut slot = self.slots[index].lock().ok()?;
        match fetched {
            Ok((value, ttl)) => {
                *slot = Slot {
                    value: Some(value),
                    fresh_until: Some(Instant::now() + ttl),
                };
            }
            Err(error) => {
                debug_log::log("hif.fetch_failed", format!("url={url} error={error}"));
                slot.fresh_until = Some(Instant::now() + RETRY_AFTER_FAILURE);
            }
        }
        slot.value.clone()
    }
}

async fn fetch(
    client: &Client,
    url: &str,
    identity: &HeaderMap,
) -> Result<(String, Duration), String> {
    let mut headers = identity.clone();
    super::client::insert_browser(&mut headers, super::client::FetchSite::SameSite);
    let response = client
        .get(url)
        .headers(headers)
        .timeout(FETCH_TIMEOUT)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let ttl = response
        .headers()
        .get("x-hif-ttl")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_TTL_SECS);
    let body: Value = response.json().await.map_err(|e| e.to_string())?;
    let value = parse_value(&body)?;
    Ok((value, Duration::from_secs(ttl)))
}

fn parse_value(body: &Value) -> Result<String, String> {
    let biz_code = body["data"]["biz_code"].as_i64();
    if body["code"].as_i64() != Some(0) || biz_code != Some(0) {
        return Err(format!(
            "refused: code={} biz_code={biz_code:?}",
            body["code"]
        ));
    }
    body["data"]["biz_data"]["value"]
        .as_str()
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .ok_or_else(|| "no biz_data.value".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_value_is_read_from_the_site_envelope() {
        let body = json!({"code": 0, "msg": "", "data": {"biz_code": 0, "biz_msg": "", "biz_data": {"value": "abc=.def"}}});
        assert_eq!(parse_value(&body).unwrap(), "abc=.def");
    }

    #[test]
    fn a_refusal_or_an_empty_value_is_an_error() {
        let refused = json!({"code": 0, "data": {"biz_code": 3, "biz_data": null}});
        let empty = json!({"code": 0, "data": {"biz_code": 0, "biz_data": {"value": ""}}});
        assert!(parse_value(&refused).is_err());
        assert!(parse_value(&empty).is_err());
    }
}
