//! Установленный Chrome, Edge или Chromium в своём профиле, доступный по
//! DevTools: окно открывается, страница сайта находится среди целей, в неё
//! исполняется произвольный JS. Мост общий: DeepSeek берёт из него WAF-cookie
//! и токен входа (`deepseek/browser.rs`), Duck.ai — токен челленджа
//! (`duck/jsa.rs`). Сам браузер не поставляется и ищется в системе.

use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

/// Сколько ждём появления `DevToolsActivePort`.
const STARTUP_WAIT: Duration = Duration::from_secs(15);
/// Сколько ждём ответ одного вызова DevTools.
const CALL_WAIT: Duration = Duration::from_secs(10);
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

/// Окно браузера с подключённым DevTools. Закрывается `close`, а при панике —
/// `kill_on_drop` процесса. Сессии вкладок запоминаются по сайту: повторные
/// `evaluate` не переподключаются на каждом шаге.
pub struct Window {
    child: Child,
    devtools: DevTools,
    sessions: HashMap<String, String>,
}

impl Window {
    /// Открыть окно сайта в профиле `profile` и дождаться DevTools.
    pub async fn open(profile: &Path, site: &str) -> Result<Self, String> {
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
            .args(launch_args(profile, site))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("cannot start {}: {e}", exe.display()))?;
        crate::debug_log::log("browser", format!("started {}", exe.display()));
        let (port, path) = wait_for_endpoint(&port_file, &mut child).await?;
        let devtools = DevTools::connect(port, &path).await?;
        Ok(Self {
            child,
            devtools,
            sessions: HashMap::new(),
        })
    }

    /// Окно закрывается при любом исходе: не закрылось само — добиваем.
    pub async fn close(mut self) {
        let _ = self.devtools.call("Browser.close", json!({})).await;
        if tokio::time::timeout(Duration::from_secs(3), self.child.wait())
            .await
            .is_err()
        {
            let _ = self.child.kill().await;
        }
    }

    pub fn closed_by_user(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(Some(_)))
    }

    /// Вызов уровня браузера (cookies, цели, закрытие) — вне вкладки.
    pub async fn browser_call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.devtools.call(method, params).await
    }

    /// Исполнить `expression` на странице сайта и вернуть значение.
    ///
    /// Обещание разворачивается (`awaitPromise`), поэтому асинхронный челлендж
    /// отдаёт результат, а не промис. Исключение страницы — это `Err` с его
    /// текстом: вызывающему нужно отличать «сайта нет» от «скрипт упал».
    ///
    /// Окно `--app=` может переключить страницу во время исполнения (duck.ai
    /// делает клиентский переход после загрузки), и тогда DevTools отвечает
    /// `-32000 Execution context was destroyed`. Это не отказ задачи: вкладка
    /// переподключается заново и попытка повторяется.
    pub async fn evaluate(&mut self, site: &str, expression: &str) -> Result<Value, String> {
        const ATTEMPTS: usize = 4;
        let mut last = String::new();
        for attempt in 0..ATTEMPTS {
            if attempt > 0 {
                // Странице нужно время доехать до новой документации.
                tokio::time::sleep(Duration::from_millis(400)).await;
            }
            match self.evaluate_once(site, expression).await {
                Ok(value) => return Ok(value),
                Err(error) => {
                    let destroyed = error.contains("Execution context was destroyed")
                        || error.contains("context was destroyed")
                        || error.contains("Cannot find context");
                    if !destroyed || attempt + 1 == ATTEMPTS {
                        return Err(error);
                    }
                    last = error;
                }
            }
        }
        Err(last)
    }

    /// Одна попытка: найти вкладку, подключить сессию, исполнить выражение.
    async fn evaluate_once(&mut self, site: &str, expression: &str) -> Result<Value, String> {
        let session = match self.sessions.get(site) {
            Some(id) => id.clone(),
            None => {
                let targets = self.devtools.call("Target.getTargets", json!({})).await?;
                let target = site_page(&targets, site)
                    .ok_or_else(|| format!("no {site} tab among the DevTools targets"))?;
                let attached = self
                    .devtools
                    .call(
                        "Target.attachToTarget",
                        json!({ "targetId": target, "flatten": true }),
                    )
                    .await?;
                attached["sessionId"]
                    .as_str()
                    .map(str::to_string)
                    .ok_or_else(|| "DevTools gave no session id".to_string())?
            }
        };
        let params = json!({
            "expression": expression,
            "returnByValue": true,
            "awaitPromise": true,
        });
        match self
            .devtools
            .call_in(Some(&session), "Runtime.evaluate", params)
            .await
        {
            Ok(result) => {
                self.sessions.insert(site.to_string(), session);
                if let Some(exception) = result.get("exceptionDetails") {
                    return Err(format!("the page threw: {exception}"));
                }
                result
                    .get("result")
                    .and_then(|inner| inner.get("value"))
                    .filter(|value| !value.is_null())
                    .cloned()
                    .ok_or_else(|| "the page returned no value".to_string())
            }
            // Страницу закрыли или подменили: на следующем шаге подключимся заново.
            Err(error) => {
                self.sessions.remove(site);
                Err(error)
            }
        }
    }
}

/// Вкладка сайта среди целей DevTools.
fn site_page(targets: &Value, site: &str) -> Option<String> {
    targets["targetInfos"]
        .as_array()?
        .iter()
        .find_map(|target| {
            let page = target["type"].as_str() == Some("page")
                && target["url"]
                    .as_str()
                    .is_some_and(|url| url.starts_with(site));
            page.then(|| target["targetId"].as_str().map(str::to_string))?
        })
}

fn launch_args(profile: &Path, site: &str) -> Vec<String> {
    vec![
        format!("--user-data-dir={}", profile.display()),
        "--remote-debugging-port=0".to_string(),
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
        "--window-size=520,720".to_string(),
        format!("--app={site}"),
    ]
}

pub fn has_display() -> bool {
    cfg!(any(windows, target_os = "macos"))
        || std::env::var_os("DISPLAY").is_some()
        || std::env::var_os("WAYLAND_DISPLAY").is_some()
}

pub fn find_browser() -> Option<PathBuf> {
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
    fn the_window_opens_the_site_in_its_own_profile() {
        let args = launch_args(Path::new("/data/duck-browser"), "https://duck.ai/");
        assert!(args.contains(&"--user-data-dir=/data/duck-browser".to_string()));
        assert!(args.contains(&"--remote-debugging-port=0".to_string()));
        assert!(args.contains(&"--app=https://duck.ai/".to_string()));
    }

    #[test]
    fn the_site_tab_is_found_among_targets() {
        let targets = json!({ "targetInfos": [
            { "targetId": "w", "type": "service_worker", "url": "https://chat.deepseek.com/sw.js" },
            { "targetId": "x", "type": "page", "url": "https://example.com/" },
            { "targetId": "p", "type": "page", "url": "https://duck.ai/?chatID=1" },
        ]});
        assert_eq!(
            site_page(&targets, "https://duck.ai/").as_deref(),
            Some("p")
        );
        assert_eq!(
            site_page(&targets, "https://chat.deepseek.com/").as_deref(),
            None
        );
        assert_eq!(
            site_page(&json!({ "targetInfos": [] }), "https://duck.ai/"),
            None
        );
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
            assert_eq!(request["method"], "Target.getTargets");
            let event = json!({ "method": "Target.targetCreated", "params": {} });
            socket.send(Message::text(event.to_string())).await.unwrap();
            let reply = json!({ "id": request["id"], "result": json!({ "targetInfos": [
                { "targetId": "p", "type": "page", "url": "https://duck.ai/" }
            ]})});
            socket.send(Message::text(reply.to_string())).await.unwrap();
        });
        let mut devtools = DevTools::connect(port, "/devtools/browser/test")
            .await
            .unwrap();
        let result = devtools.call("Target.getTargets", json!({})).await.unwrap();
        assert_eq!(site_page(&result, "https://duck.ai/").as_deref(), Some("p"));
        server.await.unwrap();
    }
}
