//! Установленный Chrome, Edge или Chromium в своём профиле: проверка WAF и вход
//! в DeepSeek без F12. Всё забирается по DevTools; браузер не поставляется.

use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

const SITE: &str = "https://chat.deepseek.com/";
pub(super) const COOKIE: &str = "aws-waf-token";
const COOKIE_DOMAIN: &str = "deepseek.com";
/// Профиль браузера в папке данных: cookie переживает перезапуск приложения.
const PROFILE_DIR: &str = "deepseek-browser";
const STARTUP_WAIT: Duration = Duration::from_secs(15);
const CALL_WAIT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_secs(1);
/// Имена в PATH; на Windows и macOS сначала смотрим обычные места установки.
const PATH_NAMES: [&str; 8] = [
    "google-chrome",
    "google-chrome-stable",
    "chrome",
    "chromium",
    "chromium-browser",
    "microsoft-edge",
    "microsoft-edge-stable",
    "msedge",
];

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
    let mut window = Window::open(profile).await?;
    let found = window.wait_cookie(rejected.as_deref(), wait).await;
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

/// Открыть chat.deepseek.com и дождаться, пока человек войдёт. Профиль общий с
/// проверкой WAF: вошедший однажды при следующем разе не вводит ничего.
pub async fn login(wait: Duration) -> Result<BrowserLogin, String> {
    let mut window = Window::open(&profile_dir()).await?;
    let found = window.wait_login(wait).await;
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

/// Окно браузера с подключённым DevTools. Закрывается `close`, а при панике —
/// `kill_on_drop` процесса.
struct Window {
    child: Child,
    devtools: DevTools,
}

impl Window {
    async fn open(profile: &Path) -> Result<Self, String> {
        if !has_display() {
            return Err("there is no display to open a browser window on".to_string());
        }
        let exe = find_browser().ok_or("no Chrome, Edge or Chromium is installed")?;
        tokio::fs::create_dir_all(profile)
            .await
            .map_err(|e| format!("cannot create the browser profile: {e}"))?;
        let port_file = profile.join("DevToolsActivePort");
        let _ = tokio::fs::remove_file(&port_file).await;
        let mut child = Command::new(&exe)
            .args(launch_args(profile))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("cannot start {}: {e}", exe.display()))?;
        crate::debug_log::log("browser", format!("started {}", exe.display()));
        let (port, path) = wait_for_endpoint(&port_file, &mut child).await?;
        let devtools = DevTools::connect(port, &path).await?;
        Ok(Self { child, devtools })
    }

    /// Окно закрывается при любом исходе: не закрылось само — добиваем.
    async fn close(mut self) {
        let _ = self.devtools.call("Browser.close", json!({})).await;
        if tokio::time::timeout(Duration::from_secs(3), self.child.wait())
            .await
            .is_err()
        {
            let _ = self.child.kill().await;
        }
    }

    fn closed_by_user(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(Some(_)))
    }

    async fn wait_cookie(
        &mut self,
        rejected: Option<&str>,
        wait: Duration,
    ) -> Result<WafCookie, String> {
        let started = Instant::now();
        loop {
            let cookies = self.devtools.call("Storage.getCookies", json!({})).await?;
            if let Some(cookie) = pick_cookie(&cookies, rejected) {
                return Ok(cookie);
            }
            if self.closed_by_user() {
                return Err("the browser window was closed before the check passed".to_string());
            }
            if started.elapsed() > wait {
                return Err(format!("the check did not pass in {} s", wait.as_secs()));
            }
            tokio::time::sleep(POLL).await;
        }
    }

    /// Токен берётся, когда страница ушла со входа и показала его дважды подряд:
    /// протухший сайт успевает стереть или увести на `/sign_in`.
    async fn wait_login(&mut self, wait: Duration) -> Result<BrowserLogin, String> {
        let started = Instant::now();
        let mut session: Option<String> = None;
        let mut seen: Option<BrowserLogin> = None;
        loop {
            let login = self.read_login(&mut session).await;
            if let (Some(now), Some(before)) = (&login, &seen)
                && now == before
            {
                return Ok(now.clone());
            }
            seen = login;
            if self.closed_by_user() {
                return Err("the browser window was closed before logging in".to_string());
            }
            if started.elapsed() > wait {
                return Err(format!("no login in {} minutes", wait.as_secs() / 60));
            }
            tokio::time::sleep(POLL).await;
        }
    }

    async fn read_login(&mut self, session: &mut Option<String>) -> Option<BrowserLogin> {
        if session.is_none() {
            let targets = self
                .devtools
                .call("Target.getTargets", json!({}))
                .await
                .ok()?;
            let target = site_page(&targets)?;
            let params = json!({ "targetId": target, "flatten": true });
            let attached = self
                .devtools
                .call("Target.attachToTarget", params)
                .await
                .ok()?;
            *session = Some(attached["sessionId"].as_str()?.to_string());
        }
        let id = session.clone()?;
        let params = json!({ "expression": READ_LOGIN, "returnByValue": true });
        match self
            .devtools
            .call_in(Some(&id), "Runtime.evaluate", params)
            .await
        {
            Ok(result) => parse_login(&result),
            // Страницу закрыли или подменили: на следующем шаге подключимся заново.
            Err(_) => {
                *session = None;
                None
            }
        }
    }
}

/// Вкладка сайта среди целей DevTools.
fn site_page(targets: &Value) -> Option<String> {
    targets["targetInfos"]
        .as_array()?
        .iter()
        .find_map(|target| {
            let page = target["type"].as_str() == Some("page")
                && target["url"]
                    .as_str()
                    .is_some_and(|url| url.starts_with(SITE));
            page.then(|| target["targetId"].as_str().map(str::to_string))?
        })
}

/// Ответ `Runtime.evaluate` на `READ_LOGIN`. Пока страница на входе — `None`.
fn parse_login(result: &Value) -> Option<BrowserLogin> {
    let value = &result["result"]["value"];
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

fn launch_args(profile: &Path) -> Vec<String> {
    vec![
        format!("--user-data-dir={}", profile.display()),
        "--remote-debugging-port=0".to_string(),
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
        "--window-size=520,720".to_string(),
        format!("--app={SITE}"),
    ]
}

fn has_display() -> bool {
    cfg!(any(windows, target_os = "macos"))
        || std::env::var_os("DISPLAY").is_some()
        || std::env::var_os("WAYLAND_DISPLAY").is_some()
}

fn find_browser() -> Option<PathBuf> {
    browser_candidates().into_iter().find(|path| path.is_file())
}

/// Chrome раньше Edge: заголовки клиента выдают себя за Chrome.
fn browser_candidates() -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    #[cfg(windows)]
    for (var, rel) in [
        ("ProgramFiles", r"Google\Chrome\Application\chrome.exe"),
        ("ProgramFiles(x86)", r"Google\Chrome\Application\chrome.exe"),
        ("LOCALAPPDATA", r"Google\Chrome\Application\chrome.exe"),
        (
            "ProgramFiles(x86)",
            r"Microsoft\Edge\Application\msedge.exe",
        ),
        ("ProgramFiles", r"Microsoft\Edge\Application\msedge.exe"),
    ] {
        if let Some(base) = std::env::var_os(var) {
            out.push(PathBuf::from(base).join(rel));
        }
    }
    #[cfg(target_os = "macos")]
    for app in [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
    ] {
        out.push(PathBuf::from(app));
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            for name in PATH_NAMES {
                out.push(dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX)));
            }
        }
    }
    out
}

/// Порт и путь DevTools из `DevToolsActivePort`: браузер пишет его, когда готов.
async fn wait_for_endpoint(port_file: &Path, child: &mut Child) -> Result<(u16, String), String> {
    let started = Instant::now();
    loop {
        if let Ok(text) = tokio::fs::read_to_string(port_file).await
            && let Some(endpoint) = parse_port_file(&text)
        {
            return Ok(endpoint);
        }
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!("the browser exited before it was ready ({status})"));
        }
        if started.elapsed() > STARTUP_WAIT {
            return Err("the browser did not open DevTools in time".to_string());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

fn parse_port_file(text: &str) -> Option<(u16, String)> {
    let mut lines = text.lines();
    let port = lines
        .next()?
        .trim()
        .parse()
        .ok()
        .filter(|port| *port != 0)?;
    let path = lines.next()?.trim();
    path.starts_with('/').then(|| (port, path.to_string()))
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

struct DevTools {
    socket: WebSocketStream<TcpStream>,
    next_id: u64,
}

impl DevTools {
    async fn connect(port: u16, path: &str) -> Result<Self, String> {
        let tcp = TcpStream::connect(("127.0.0.1", port))
            .await
            .map_err(|e| format!("cannot reach DevTools: {e}"))?;
        let url = format!("ws://127.0.0.1:{port}{path}");
        let (socket, _) = tokio_tungstenite::client_async(url, tcp)
            .await
            .map_err(|e| format!("DevTools handshake failed: {e}"))?;
        Ok(Self { socket, next_id: 0 })
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.call_in(None, method, params).await
    }

    /// Вызов в сессии вкладки (`Target.attachToTarget` с `flatten`) или браузера.
    async fn call_in(
        &mut self,
        session: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<Value, String> {
        self.next_id += 1;
        let id = self.next_id;
        let mut request = json!({ "id": id, "method": method, "params": params });
        if let Some(session) = session {
            request["sessionId"] = json!(session);
        }
        self.socket
            .send(Message::text(request.to_string()))
            .await
            .map_err(|e| format!("DevTools {method}: {e}"))?;
        let reply = tokio::time::timeout(CALL_WAIT, async {
            while let Some(message) = self.socket.next().await {
                let Message::Text(text) = message.map_err(|e| e.to_string())? else {
                    continue;
                };
                let reply: Value =
                    serde_json::from_str(text.as_str()).map_err(|e| e.to_string())?;
                // События DevTools идут вперемешку с ответами — ждём свой id.
                if reply["id"].as_u64() == Some(id) {
                    return Ok(reply);
                }
            }
            Err("DevTools closed the connection".to_string())
        })
        .await
        .map_err(|_| format!("DevTools {method}: no answer"))??;
        match reply.get("error") {
            Some(error) => Err(format!("DevTools {method}: {error}")),
            None => Ok(reply["result"].clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn the_port_file_names_port_and_path() {
        let text = "9333\n/devtools/browser/0f1e\n";
        assert_eq!(
            parse_port_file(text),
            Some((9333, "/devtools/browser/0f1e".to_string()))
        );
        assert_eq!(parse_port_file("0\n/devtools/browser/x"), None);
        assert_eq!(parse_port_file("9333\n"), None);
        assert_eq!(parse_port_file(""), None);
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
    fn the_window_opens_the_site_in_its_own_profile() {
        let args = launch_args(Path::new("/data/deepseek-browser"));
        assert!(args.contains(&"--user-data-dir=/data/deepseek-browser".to_string()));
        assert!(args.contains(&"--remote-debugging-port=0".to_string()));
        assert!(args.contains(&format!("--app={SITE}")));
    }

    /// Поддельный DevTools: сначала событие, потом ответ — клиент ждёт свой id.
    #[tokio::test]
    async fn devtools_calls_skip_events_and_return_the_result() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let Some(Ok(Message::Text(text))) = socket.next().await else {
                panic!("no request");
            };
            let request: Value = serde_json::from_str(text.as_str()).unwrap();
            assert_eq!(request["method"], "Storage.getCookies");
            let event = json!({ "method": "Target.targetCreated", "params": {} });
            socket.send(Message::text(event.to_string())).await.unwrap();
            let cookies = json!({ "cookies": [
                { "name": "aws-waf-token", "value": "tok", "domain": ".deepseek.com", "expires": -1 }
            ]});
            let reply = json!({ "id": request["id"], "result": cookies });
            socket.send(Message::text(reply.to_string())).await.unwrap();
        });
        let mut devtools = DevTools::connect(port, "/devtools/browser/test")
            .await
            .unwrap();
        let result = devtools
            .call("Storage.getCookies", json!({}))
            .await
            .unwrap();
        assert_eq!(pick_cookie(&result, None).unwrap().value, "tok");
        server.await.unwrap();
    }

    fn evaluated(path: &str, ready: bool, token: Value, device: Value) -> Value {
        json!({ "result": { "type": "object", "value": {
            "token": token, "device": device, "path": path, "ready": ready
        }}})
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

    #[test]
    fn the_site_tab_is_found_among_targets() {
        let targets = json!({ "targetInfos": [
            { "targetId": "w", "type": "service_worker", "url": "https://chat.deepseek.com/sw.js" },
            { "targetId": "x", "type": "page", "url": "https://example.com/" },
            { "targetId": "p", "type": "page", "url": "https://chat.deepseek.com/sign_in" },
        ]});
        assert_eq!(site_page(&targets).as_deref(), Some("p"));
        assert_eq!(site_page(&json!({ "targetInfos": [] })), None);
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
