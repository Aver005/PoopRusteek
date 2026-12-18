//! Установленный Chrome, Edge или Chromium в своём профиле: проверка WAF и вход
//! в DeepSeek без F12. Всё забирается по DevTools; браузер не поставляется.
//! Сам мост (окно, DevTools, поиск браузера) — общий, в `provider/browser.rs`.

use crate::provider::browser::Window;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const SITE: &str = "https://chat.deepseek.com/";
pub(super) const COOKIE: &str = "aws-waf-token";
const COOKIE_DOMAIN: &str = "deepseek.com";
/// Профиль браузера в папке данных: cookie переживает перезапуск приложения.
const PROFILE_DIR: &str = "deepseek-browser";
const POLL: Duration = Duration::from_secs(1);

/// Столько ждём, пока человек войдёт: почта, код, капча.
pub const LOGIN_WAIT: Duration = Duration::from_secs(10 * 60);
/// Токен и устройство со страницы. Устройство — `deepseek-device-id:chat`.
const READ_LOGIN: &str = r#"(() => {
  let token = null;
  try { token = JSON.parse(localStorage.getItem('userToken') || 'null')?.value || null; } catch (e) {}
  return { token, device: localStorage.getItem('deepseek-device-id:chat'),
    path: location.pathname, ready: document.readyState === 'complete' };
})()"#;

#[derive(Debug, Clone, PartialEq)]
pub(super) struct WafCookie {
    pub value: String,
    pub expires: Option<SystemTime>,
}

/// Вход, снятый со страницы: то же, что раньше копировали из Local Storage.
#[derive(Clone, PartialEq)]
pub struct BrowserLogin {
    pub token: String,
    pub device_id: Option<String>,
}

impl std::fmt::Debug for BrowserLogin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserLogin")
            .field("token", &format_args!("<{} chars>", self.token.len()))
            .field("device_id", &self.device_id)
            .finish()
    }
}

fn profile_dir() -> PathBuf {
    crate::config::Config::data_dir().join(PROFILE_DIR)
}

/// Открыть окно сайта и ждать новую cookie не дольше `wait`. `rejected` —
/// значение, которое сервер уже не принял: его же из профиля не берём.
pub(super) async fn waf_cookie(
    rejected: Option<String>,
    wait: Duration,
) -> Result<WafCookie, String> {
    waf_cookie_in(&profile_dir(), rejected, wait).await
}

async fn waf_cookie_in(
    profile: &Path,
    rejected: Option<String>,
    wait: Duration,
) -> Result<WafCookie, String> {
    let mut window = Window::open(profile, SITE).await?;
    let found = wait_cookie(&mut window, rejected.as_deref(), wait).await;
    window.close().await;
    crate::debug_log::log(
        "waf.browser",
        match &found {
            Ok(_) => "got the cookie".to_string(),
            Err(reason) => format!("no cookie: {reason}"),
        },
    );
    found
}

async fn wait_cookie(
    window: &mut Window,
    rejected: Option<&str>,
    wait: Duration,
) -> Result<WafCookie, String> {
    let started = Instant::now();
    loop {
        let cookies = window.browser_call("Storage.getCookies", json!({})).await?;
        if let Some(cookie) = pick_cookie(&cookies, rejected) {
            return Ok(cookie);
        }
        if window.closed_by_user() {
            return Err("the browser window was closed before the check passed".to_string());
        }
        if started.elapsed() > wait {
            return Err(format!("the check did not pass in {} s", wait.as_secs()));
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Открыть chat.deepseek.com и дождаться, пока человек войдёт. Профиль общий с
/// проверкой WAF: вошедший однажды при следующем разе не вводит ничего.
pub async fn login(wait: Duration) -> Result<BrowserLogin, String> {
    let mut window = Window::open(&profile_dir(), SITE).await?;
    let found = wait_login(&mut window, wait).await;
    window.close().await;
    crate::debug_log::log(
        "login.browser",
        match &found {
            Ok(login) => format!("logged in, device={}", login.device_id.is_some()),
            Err(reason) => format!("no login: {reason}"),
        },
    );
    found
}

/// Токен берётся, когда страница ушла со входа и показала его дважды подряд:
/// протухший сайт успевает стереть или увести на `/sign_in`.
async fn wait_login(window: &mut Window, wait: Duration) -> Result<BrowserLogin, String> {
    let started = Instant::now();
    let mut seen: Option<BrowserLogin> = None;
    loop {
        let login = read_login(window).await;
        if let (Some(now), Some(before)) = (&login, &seen)
            && now == before
        {
            return Ok(now.clone());
        }
        seen = login;
        if window.closed_by_user() {
            return Err("the browser window was closed before logging in".to_string());
        }
        if started.elapsed() > wait {
            return Err(format!("no login in {} minutes", wait.as_secs() / 60));
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Пока страницы нет или она на входе — `None`: следующий шаг попробует снова.
async fn read_login(window: &mut Window) -> Option<BrowserLogin> {
    let value = window.evaluate(SITE, READ_LOGIN).await.ok()?;
    parse_login(&value)
}

/// Ответ `Runtime.evaluate` на `READ_LOGIN`. Пока страница на входе — `None`.
fn parse_login(value: &Value) -> Option<BrowserLogin> {
    let path = value["path"].as_str().unwrap_or("/");
    let signing_in = ["/sign_in", "/sign_up", "/login"]
        .iter()
        .any(|prefix| path.starts_with(prefix));
    if signing_in || value["ready"].as_bool() != Some(true) {
        return None;
    }
    let token = value["token"]
        .as_str()
        .map(str::trim)
        .filter(|token| !token.is_empty() && !token.contains(char::is_whitespace))?;
    let device_id = value["device"]
        .as_str()
        .map(|device| device.trim().trim_matches('"').to_string())
        .filter(|device| !device.is_empty());
    Some(BrowserLogin {
        token: token.to_string(),
        device_id,
    })
}

/// Нужная cookie из ответа `Storage.getCookies`.
fn pick_cookie(result: &Value, rejected: Option<&str>) -> Option<WafCookie> {
    result["cookies"].as_array()?.iter().find_map(|cookie| {
        let domain = cookie["domain"].as_str()?.trim_start_matches('.');
        let value = cookie["value"].as_str()?;
        let fits = cookie["name"].as_str() == Some(COOKIE)
            && (domain == COOKIE_DOMAIN || domain.ends_with(&format!(".{COOKIE_DOMAIN}")))
            && !value.is_empty()
            && Some(value) != rejected;
        fits.then(|| WafCookie {
            value: value.to_string(),
            expires: cookie["expires"]
                .as_f64()
                .filter(|secs| *secs > 0.0)
                .map(|secs| UNIX_EPOCH + Duration::from_secs_f64(secs)),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn evaluated(path: &str, ready: bool, token: Value, device: Value) -> Value {
        json!({
            "token": token, "device": device, "path": path, "ready": ready
        })
    }

    #[test]
    fn only_a_fresh_deepseek_waf_cookie_is_taken() {
        let cookies = json!({ "cookies": [
            { "name": "aws-waf-token", "value": "other", "domain": ".example.com", "expires": -1 },
            { "name": "smidV2", "value": "x", "domain": "chat.deepseek.com", "expires": -1 },
            { "name": "aws-waf-token", "value": "old", "domain": ".deepseek.com", "expires": -1 },
            { "name": "aws-waf-token", "value": "new", "domain": ".deepseek.com", "expires": 2000000000.5 },
        ]});
        let cookie = pick_cookie(&cookies, Some("old")).expect("the new token");
        assert_eq!(cookie.value, "new");
        assert_eq!(
            cookie.expires,
            Some(UNIX_EPOCH + Duration::from_secs_f64(2000000000.5))
        );
        let first = pick_cookie(&cookies, None).expect("any token");
        assert_eq!((first.value.as_str(), first.expires), ("old", None));
        assert_eq!(pick_cookie(&json!({ "cookies": [] }), None), None);
    }

    #[test]
    fn the_login_is_taken_only_off_the_sign_in_page() {
        let device = json!("3e7c1f4c-379c-4c02-9790-269adcb7b99f");
        let login = parse_login(&evaluated(
            "/a/chat/s/x",
            true,
            json!("tok"),
            device.clone(),
        ))
        .expect("logged in");
        assert_eq!(login.token, "tok");
        assert_eq!(
            login.device_id.as_deref(),
            Some("3e7c1f4c-379c-4c02-9790-269adcb7b99f")
        );
        // Сайт держит старый токен и на странице входа.
        assert_eq!(
            parse_login(&evaluated("/sign_in", true, json!("old"), device.clone())),
            None
        );
        assert_eq!(
            parse_login(&evaluated("/", false, json!("tok"), device.clone())),
            None
        );
        assert_eq!(
            parse_login(&evaluated("/", true, Value::Null, device)),
            None
        );
        let bare = parse_login(&evaluated("/", true, json!("tok"), Value::Null)).unwrap();
        assert_eq!(bare.device_id, None);
    }

    #[test]
    fn the_token_never_reaches_debug_output() {
        let login = BrowserLogin {
            token: "secret-token".to_string(),
            device_id: None,
        };
        let shown = format!("{login:?}");
        assert!(!shown.contains("secret"), "{shown}");
    }

    /// Настоящий браузер и настоящий сайт, без входа в аккаунт: окно открывается
    /// в чистом профиле. `cargo test --bin pooprusteek real_browser -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "opens a real browser window on chat.deepseek.com"]
    async fn a_real_browser_hands_over_the_waf_cookie() {
        let profile = std::env::temp_dir().join(format!("pooprusteek-waf-{}", std::process::id()));
        let started = Instant::now();
        let result = waf_cookie_in(&profile, None, Duration::from_secs(60)).await;
        let _ = std::fs::remove_dir_all(&profile);
        let cookie = result.expect("the cookie");
        println!(
            "cookie: {} chars, expires {:?}, after {:?}",
            cookie.value.len(),
            cookie
                .expires
                .map(|at| at.duration_since(SystemTime::now())),
            started.elapsed()
        );
        assert!(!cookie.value.is_empty());
    }
}
