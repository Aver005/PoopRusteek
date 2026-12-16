//! Проверка AWS WAF перед API DeepSeek. Сайт узнаёт её так же (`main.js`):
//! `202` + `x-amzn-waf-action: challenge` или `405` + `captcha`.

use super::browser::{self, WafCookie};
use crate::error::AppError;
use crate::provider::failure::{FailureClass, ProviderFailure};
use reqwest::StatusCode;
use reqwest::header::{COOKIE, HeaderMap, HeaderValue};
use std::future::Future;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// После неудачи окно не открывается снова на каждом запросе.
const COOLDOWN: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Check {
    /// Проверку проходит скрипт страницы сам.
    Challenge,
    /// Капчу решает человек в открытом окне.
    Captcha,
}

impl Check {
    fn wait(self) -> Duration {
        match self {
            Self::Challenge => Duration::from_secs(60),
            Self::Captcha => Duration::from_secs(180),
        }
    }
}

pub(super) fn check(status: StatusCode, headers: &HeaderMap) -> Option<Check> {
    let action = headers.get("x-amzn-waf-action")?.to_str().ok()?.trim();
    match status.as_u16() {
        202 if action.eq_ignore_ascii_case("challenge") => Some(Check::Challenge),
        405 if action.eq_ignore_ascii_case("captcha") => Some(Check::Captcha),
        _ => None,
    }
}

#[derive(Default)]
pub(super) struct State {
    token: Option<WafCookie>,
    failed: Option<(Instant, String)>,
}

impl State {
    fn current(&self) -> Option<String> {
        let token = self.token.as_ref()?;
        let expired = token.expires.is_some_and(|at| at <= SystemTime::now());
        (!expired).then(|| token.value.clone())
    }
}

/// Одна на процесс: проверка WAF привязана к машине, а не к аккаунту.
static STATE: LazyLock<Mutex<State>> = LazyLock::new(Mutex::default);
static SOLVING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Добавить cookie, если она есть; вернуть отправленное значение.
pub(super) fn insert_cookie(headers: &mut HeaderMap) -> Option<String> {
    let value = STATE.lock().ok()?.current()?;
    let header = HeaderValue::from_str(&format!("{}={value}", browser::COOKIE)).ok()?;
    headers.insert(COOKIE, header);
    Some(value)
}

/// Пройти проверку в браузере. `sent` — cookie, с которой пришёл отказ.
pub(super) async fn solve(check: Check, sent: Option<String>) -> Result<(), String> {
    solve_with(&STATE, &SOLVING, check, sent, browser::waf_cookie)
        .await
        .map_err(|reason| format!("{reason}; {RETRY_NOTE}"))
}

/// Cookie из браузера сервер не принял: до конца перерыва окно не открываем.
pub(super) fn give_up(reason: &str) -> String {
    if let Ok(mut state) = STATE.lock() {
        state.token = None;
        state.failed = Some((Instant::now(), reason.to_string()));
    }
    format!("{reason}; {RETRY_NOTE}")
}

const RETRY_NOTE: &str = "a Chrome or Edge window for the check opens again in 10 minutes";

async fn solve_with<F, Fut>(
    state: &Mutex<State>,
    solving: &tokio::sync::Mutex<()>,
    check: Check,
    sent: Option<String>,
    fetch: F,
) -> Result<(), String>
where
    F: FnOnce(Option<String>, Duration) -> Fut,
    Fut: Future<Output = Result<WafCookie, String>>,
{
    let _turn = solving.lock().await;
    {
        let state = state
            .lock()
            .map_err(|_| "WAF state lock poisoned".to_string())?;
        // Пока ждали очереди, другой запрос мог уже получить новую cookie.
        let current = state.current();
        if current.is_some() && current != sent {
            return Ok(());
        }
        if let Some((at, reason)) = &state.failed
            && at.elapsed() < COOLDOWN
        {
            return Err(reason.clone());
        }
    }
    let fetched = fetch(sent, check.wait()).await;
    let mut state = state
        .lock()
        .map_err(|_| "WAF state lock poisoned".to_string())?;
    match fetched {
        Ok(cookie) => {
            state.token = Some(cookie);
            state.failed = None;
            Ok(())
        }
        Err(reason) => {
            state.failed = Some((Instant::now(), reason.clone()));
            Err(reason)
        }
    }
}

pub(super) fn refusal(check: Check, status: StatusCode, reason: &str) -> AppError {
    let asked = match check {
        Check::Challenge => "a browser check",
        Check::Captcha => "a captcha",
    };
    AppError::Upstream(Box::new(ProviderFailure {
        class: FailureClass::AccountBlocked,
        status: Some(status),
        message: format!("DeepSeek's firewall asked for {asked}: {reason}"),
        limits: None,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn waf(status: u16, action: &str) -> Option<Check> {
        let mut headers = HeaderMap::new();
        headers.insert("x-amzn-waf-action", HeaderValue::from_str(action).unwrap());
        check(StatusCode::from_u16(status).unwrap(), &headers)
    }

    fn cookie(value: &str) -> WafCookie {
        WafCookie {
            value: value.to_string(),
            expires: None,
        }
    }

    #[test]
    fn the_check_is_told_by_status_and_action_together() {
        assert_eq!(waf(202, "challenge"), Some(Check::Challenge));
        assert_eq!(waf(405, "captcha"), Some(Check::Captcha));
        assert_eq!(waf(200, "challenge"), None);
        assert_eq!(waf(202, "captcha"), None);
        assert_eq!(check(StatusCode::ACCEPTED, &HeaderMap::new()), None);
    }

    #[test]
    fn an_expired_cookie_is_not_sent() {
        let state = State {
            token: Some(WafCookie {
                value: "old".to_string(),
                expires: Some(SystemTime::now() - Duration::from_secs(1)),
            }),
            failed: None,
        };
        assert_eq!(state.current(), None);
    }

    #[tokio::test]
    async fn a_solved_check_stores_the_cookie() {
        let state = Mutex::new(State::default());
        let solving = tokio::sync::Mutex::new(());
        let result = solve_with(
            &state,
            &solving,
            Check::Challenge,
            None,
            |rejected, wait| async move {
                assert_eq!((rejected, wait), (None, Duration::from_secs(60)));
                Ok(cookie("tok"))
            },
        )
        .await;
        assert_eq!(result, Ok(()));
        assert_eq!(state.lock().unwrap().current().as_deref(), Some("tok"));
    }

    #[tokio::test]
    async fn a_cookie_got_while_waiting_is_reused() {
        let state = Mutex::new(State {
            token: Some(cookie("fresh")),
            failed: None,
        });
        let solving = tokio::sync::Mutex::new(());
        let result = solve_with(
            &state,
            &solving,
            Check::Challenge,
            Some("stale".into()),
            |_, _| async { Err::<WafCookie, _>("the browser must not open".to_string()) },
        )
        .await;
        assert_eq!(result, Ok(()));
    }

    #[tokio::test]
    async fn a_failure_holds_the_window_closed_for_a_while() {
        let state = Mutex::new(State::default());
        let solving = tokio::sync::Mutex::new(());
        let opened = AtomicUsize::new(0);
        let failing = |_, _| async {
            opened.fetch_add(1, Ordering::SeqCst);
            Err::<WafCookie, _>("no Chrome".to_string())
        };
        let first = solve_with(&state, &solving, Check::Captcha, None, failing).await;
        let second = solve_with(&state, &solving, Check::Captcha, None, failing).await;
        assert_eq!(first, Err("no Chrome".to_string()));
        assert_eq!(second, Err("no Chrome".to_string()));
        assert_eq!(opened.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn the_refusal_moves_the_gateway_off_the_account() {
        let error = refusal(Check::Challenge, StatusCode::ACCEPTED, "no Chrome");
        let AppError::Upstream(failure) = error else {
            panic!("an upstream failure");
        };
        assert_eq!(failure.class, FailureClass::AccountBlocked);
        assert!(failure.message.contains("no Chrome"), "{}", failure.message);
    }
}
