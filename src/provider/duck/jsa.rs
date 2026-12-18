//! Токен челленджа Duck.ai: единственные ворота API.
//!
//! Сервер отдаёт обфусцированный JS-скрипт в заголовке `x-vqd-hash-1` ответа
//! (`GET /duckchat/v1/status` с `x-vqd-accept: 1`), а требует его решение в
//! `X-Vqd-Hash-1` каждого запроса чата. Скрипт щупает DOM и.navigator, поэтому
//! решается он только в настоящем браузере — тем же окном по DevTools, что и
//! WAF DeepSeek. Без токена сервер отвечает `418 ERR_CHALLENGE`, с протухшим —
//! `418 ERR_BN_LIMIT`.
//!
//! Токен жив минутами и переиспользуется между запросами, поэтому один решённый
//! токен хранится на процесс и обновляется только по отказу.

use crate::provider::browser::Window;
use crate::provider::duck::client::{STATUS_PATH, VQD_ACCEPT};
use reqwest::Client;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

const SITE: &str = "https://duck.ai/";
/// Профиль браузера в папке данных: свой, не общий с DeepSeek.
const PROFILE_DIR: &str = "duck-browser";
/// Сколько токен считается годным. Замер 2026-12-18: отказ приходит между
/// тремя и десятью минутами, поэтому потолок взят с запасом вниз.
const TOKEN_LIFE: Duration = Duration::from_secs(180);
/// После неудачного решения окно не открывается снова на каждом запросе.
const COOLDOWN: Duration = Duration::from_secs(60);

/// Скрипт решения: обещание, возвращающее готовый токен. Перенос клиентского
/// `evaluateJsa` из фронтенда — тот же iframe, те же SHA-256 и тот же `meta`.
const SOLVE_JS: &str = r#"async (challenge) => {
  const start = Date.now();
  const stackOf = (error, depth = 5) => {
    if (!error || !error.stack) return 'no-stack';
    const name = error.message || 'Unknown';
    const lines = error.stack.split('\n');
    const skip = lines[0].includes(name) ? 1 : 0;
    const head = lines.slice(skip, skip + depth).map((line) => line.trim()).join('\n');
    const rest = lines.length > skip + depth ? `\n... (${lines.length - skip - depth} more frames omitted)` : '';
    return head + rest;
  };
  const sha256 = async (value) => {
    const digest = await crypto.subtle.digest('SHA-256', new TextEncoder().encode(value));
    return btoa(Array.from(new Uint8Array(digest), (byte) => String.fromCharCode(byte)).join(''));
  };
  const script = atob(challenge);
  const frame = document.createElement('iframe');
  frame.style.cssText = 'position:absolute;left:-9999px;top:-9999px';
  // Атрибут, а не свойство: `iframe.sandbox` только для чтения (DOMTokenList),
  // присваивание строки экспандо не ставит — документ остаётся без sandbox.
  frame.setAttribute('sandbox', 'allow-scripts allow-same-origin');
  frame.srcdoc = '<!DOCTYPE html><html><head><meta http-equiv="Content-Security-Policy" content="default-src \'none\'; script-src \'unsafe-inline\';"></head><body></body></html>';
  document.body.appendChild(frame);
  await new Promise((resolve) => {
    frame.onload = () => resolve();
    setTimeout(resolve, 5000);
  });
  // Документ srcdoc появляется не мгновенно: ждём с повторами, а не один раз.
  let inner = null;
  for (let attempt = 0; attempt < 20 && !inner; attempt++) {
    inner = frame.contentDocument;
    if (!inner) await new Promise((resolve) => setTimeout(resolve, 100));
  }
  if (!inner) { frame.remove(); throw new Error('the challenge iframe has no document'); }
  const solved = await new Promise((resolve, reject) => {
    const id = Math.floor(Math.random() * 1000000);
    window.__jsaCallbacks = window.__jsaCallbacks || {};
    const tag = inner.createElement('script');
    tag.textContent = `try { window.parent.__jsaCallbacks[${id}](null, ${script}); } catch (e) { window.parent.__jsaCallbacks[${id}](e, null); }`;
    window.__jsaCallbacks[id] = (error, value) => {
      delete window.__jsaCallbacks[id];
      error ? reject(error) : resolve(value);
    };
    inner.body.appendChild(tag);
  }).catch((error) => { frame.remove(); throw error; });
  frame.remove();
  if (!solved || typeof solved !== 'object' || !('client_hashes' in solved)) {
    throw new Error('the challenge returned no client_hashes');
  }
  const client_hashes = [];
  for (const hash of solved.client_hashes) client_hashes.push(await sha256(hash));
  const meta = Object.assign({}, solved.meta || {}, {
    origin: (window.top || window).location.origin,
    stack: stackOf(new Error()),
    duration: String(Date.now() - start),
  });
  return btoa(JSON.stringify(Object.assign({}, solved, { client_hashes, meta })));
}"#;

struct Cached {
    token: String,
    solved_at: Instant,
}

struct State {
    token: Option<Cached>,
    failed: Option<Instant>,
}

/// Одна на процесс: челлендж привязан к машине, а не к разговору.
static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| {
    Mutex::new(State {
        token: None,
        failed: None,
    })
});
/// Решение открывает окно браузера: одновременно — только одно.
static SOLVING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn profile_dir() -> PathBuf {
    crate::config::Config::data_dir().join(PROFILE_DIR)
}

/// Живой токен, если он ещё не протух и окно не только что падало.
fn fresh() -> Option<String> {
    let state = STATE.lock().ok()?;
    let cached = state.token.as_ref()?;
    if cached.solved_at.elapsed() > TOKEN_LIFE {
        return None;
    }
    if state.failed.is_some_and(|at| at.elapsed() < COOLDOWN) {
        return None;
    }
    Some(cached.token.clone())
}

fn remember(token: String) {
    if let Ok(mut state) = STATE.lock() {
        state.token = Some(Cached {
            token,
            solved_at: Instant::now(),
        });
        state.failed = None;
    }
}

fn forget(reason: &str) {
    crate::debug_log::log("duck.jsa", reason);
    if let Ok(mut state) = STATE.lock() {
        state.token = None;
        state.failed = Some(Instant::now());
    }
}

/// Токен для запроса чата: готовый или решённый заново. `force` — минуя кэш
/// (так делает провайдер после отказа 418).
pub(super) async fn token(client: &Client, base: &str, force: bool) -> Result<String, String> {
    if !force && let Some(token) = fresh() {
        return Ok(token);
    }
    let _guard = SOLVING.lock().await;
    // Пока ждали окно, другой вызов мог уже всё решить.
    if !force && let Some(token) = fresh() {
        return Ok(token);
    }
    let challenge = challenge_script(client, base).await?;
    let solved = solve(&challenge).await?;
    remember(solved.clone());
    Ok(solved)
}

/// Скрипт проверки из заголовка ответа `status`.
async fn challenge_script(client: &Client, base: &str) -> Result<String, String> {
    let url = format!("{}{STATUS_PATH}", base.trim_end_matches('/'));
    let response = client
        .get(&url)
        .header(VQD_ACCEPT, "1")
        .send()
        .await
        .map_err(|error| format!("duck.ai status: {error}"))?;
    let challenge = response
        .headers()
        .get("x-vqd-hash-1")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(|| "duck.ai gave no challenge script".to_string())?;
    Ok(challenge)
}

/// Решить скрипт в окне браузера на странице duck.ai.
async fn solve(challenge: &str) -> Result<String, String> {
    let mut window = Window::open(&profile_dir(), SITE).await?;
    let expression = format!("({SOLVE_JS})({challenge:?})");
    let solved = window.evaluate(SITE, &expression).await;
    window.close().await;
    match solved {
        Ok(value) => value
            .as_str()
            .filter(|token| !token.is_empty())
            .map(str::to_string)
            .ok_or_else(|| "the challenge returned no token".to_string()),
        Err(reason) => {
            forget(&reason);
            Err(reason)
        }
    }
}

/// Забыть токен: следующий запрос решит заново.
pub(super) fn invalidate() {
    forget("the token was refused");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Скрипт решения обязан быть самовызывающимся обещанием: DevTools
    /// разворачивает его через `awaitPromise` и ждёт строку-токен.
    #[test]
    fn the_solver_is_an_async_expression_returning_a_token() {
        assert!(SOLVE_JS.starts_with("async (challenge) =>"));
        assert!(SOLVE_JS.contains("client_hashes"));
        assert!(SOLVE_JS.contains("btoa(JSON.stringify"));
    }

    /// Токен протухает по времени, а не по числу запросов: свежий годен, старый — нет.
    #[test]
    fn an_old_token_is_not_reused() {
        remember("tok".to_string());
        assert_eq!(fresh().as_deref(), Some("tok"));
        if let Ok(mut state) = STATE.lock()
            && let Some(cached) = &mut state.token
        {
            cached.solved_at -= TOKEN_LIFE + Duration::from_secs(1);
        }
        assert_eq!(fresh(), None);
    }

    /// После провала окно не открывается на каждом запросе подряд.
    #[test]
    fn a_failed_solve_cools_the_next_attempts() {
        remember("tok".to_string());
        forget("refused");
        assert_eq!(fresh(), None);
        if let Ok(mut state) = STATE.lock() {
            state.token = Some(Cached {
                token: "tok".to_string(),
                solved_at: Instant::now(),
            });
        }
        assert_eq!(fresh().as_deref(), Some("tok"), "кэш жив, окно не падало");
    }
}
