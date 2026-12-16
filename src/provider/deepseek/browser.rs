//! Проверка WAF через установленный Chrome, Edge или Chromium: окно сайта в своём
//! профиле, cookie `aws-waf-token` забирается по DevTools. Браузер не поставляется.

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

#[derive(Debug, Clone, PartialEq)]
pub(super) struct WafCookie {
    pub value: String,
    pub expires: Option<SystemTime>,
}

/// Открыть окно сайта и ждать новую cookie не дольше `wait`. `rejected` —
/// значение, которое сервер уже не принял: его же из профиля не берём.
pub(super) async fn waf_cookie(
    rejected: Option<String>,
    wait: Duration,
) -> Result<WafCookie, String> {
    let profile = crate::config::Config::data_dir().join(PROFILE_DIR);
    waf_cookie_in(&profile, rejected, wait).await
}

async fn waf_cookie_in(
    profile: &Path,
    rejected: Option<String>,
    wait: Duration,
) -> Result<WafCookie, String> {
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
    crate::debug_log::log("waf.browser", format!("started {}", exe.display()));

    let found = async {
        let (port, path) = wait_for_endpoint(&port_file, &mut child).await?;
        let mut devtools = DevTools::connect(port, &path).await?;
        let found = devtools
            .wait_cookie(rejected.as_deref(), wait, &mut child)
            .await;
        let _ = devtools.call("Browser.close", json!({})).await;
        found
    }
    .await;
    // Окно закрывается при любом исходе: не закрылось само — добиваем.
    if tokio::time::timeout(Duration::from_secs(3), child.wait())
        .await
        .is_err()
    {
        let _ = child.kill().await;
    }
    crate::debug_log::log(
        "waf.browser",
        match &found {
            Ok(_) => "got the cookie".to_string(),
            Err(reason) => format!("no cookie: {reason}"),
        },
    );
    found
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
        self.next_id += 1;
        let id = self.next_id;
        let request = json!({ "id": id, "method": method, "params": params });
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

    async fn wait_cookie(
        &mut self,
        rejected: Option<&str>,
        wait: Duration,
        child: &mut Child,
    ) -> Result<WafCookie, String> {
        let started = Instant::now();
        loop {
            let cookies = self.call("Storage.getCookies", json!({})).await?;
            if let Some(cookie) = pick_cookie(&cookies, rejected) {
                return Ok(cookie);
            }
            if let Ok(Some(_)) = child.try_wait() {
                return Err("the browser window was closed before the check passed".to_string());
            }
            if started.elapsed() > wait {
                return Err(format!("the check did not pass in {} s", wait.as_secs()));
            }
            tokio::time::sleep(POLL).await;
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
