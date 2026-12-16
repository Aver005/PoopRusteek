//! Keys for the full-screen onboarding view (`View::Onboarding`): token
//! entry, model toggle, and the Enter transition that hot-creates the
//! provider and lands on the chat view.

use crate::app::events::{
    AppEvent, DEEPSEEK_CHAT_URL, OnboardingAction, TOKEN_CONSOLE_SNIPPET, View,
};
use crate::app::{App, conversation};
use crate::error::AppResult;

impl App {
    pub(super) async fn handle_onboarding_key(
        &mut self,
        key: crossterm::event::KeyEvent,
    ) -> AppResult<bool> {
        use crossterm::event::{KeyCode, KeyEventKind, KeyModifiers};

        // Зажатая клавиша не должна открыть десяток вкладок.
        let fresh = key.kind != KeyEventKind::Repeat;

        match key.code {
            // Ctrl+C quits (handled by the main select! before we get here — belt-and-suspenders).
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                return Ok(true);
            }
            KeyCode::Char('o') if fresh && key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.run_onboarding_action(OnboardingAction::OpenSite);
            }
            KeyCode::Char('y') if fresh && key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.run_onboarding_action(OnboardingAction::CopySnippet);
            }
            KeyCode::Tab | KeyCode::Right | KeyCode::Left | KeyCode::BackTab => {
                self.state.onboarding.toggle_model();
            }
            KeyCode::Backspace => {
                self.state.onboarding.backspace();
            }
            KeyCode::Char(c)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                self.state.onboarding.insert(c);
            }
            KeyCode::Enter if fresh && self.state.onboarding.wants_browser_login() => {
                self.start_browser_login();
            }
            KeyCode::Enter => {
                if let Some(token) = self.state.onboarding.submit() {
                    // Токен мог прийти через буфер, а у Windows есть его история.
                    self.finish_onboarding(
                        token,
                        None,
                        "Ready · your token may still be in the clipboard — copy something over it",
                    );
                }
                // If submit() returned None it set an error; the view stays on onboarding.
            }
            _ => {}
        }
        Ok(false)
    }

    /// Сохранить вход, собрать провайдера и перейти в чат. Общий конец для
    /// вставленного токена и входа через браузер.
    fn finish_onboarding(&mut self, token: String, device_id: Option<String>, status: &str) {
        self.config.provider.token = token;
        self.config.provider.model = self.state.onboarding.model_str().to_string();
        if device_id.is_some() {
            self.config.provider.device_id = device_id;
        }
        if let Err(e) = crate::config::save(&self.config) {
            tracing::warn!("Onboarding: failed to save config: {e}");
        }

        // Hot-create the provider so the app works without restart.
        let Some(provider) =
            crate::gateway::handle::main_provider(&self.config, Some(&self.gateway))
        else {
            // build_provider logged the cause via tracing.
            self.state.onboarding.error = Some("Failed to initialize provider — see log");
            return;
        };

        // Swap in a fresh main conversation carrying the provider —
        // safe, the current one has no messages yet.
        self.state.conversations = conversation::Conversations::new(
            conversation::Conversation::fresh_main(Some(provider)),
        );
        self.state.status_message = if self.state.profile.has_profile() {
            status.to_string()
        } else {
            format!("{status} · /onboarding tunes the agent to you")
        };
        self.state.view = View::Chat;
    }

    /// Окно ждёт вход минутами: задача в фоне, итог приходит событием.
    fn start_browser_login(&mut self) {
        if !self.state.onboarding.start_browser_login() {
            return;
        }
        let event_tx = self.event_tx.clone();
        tokio::spawn(async move {
            let result =
                crate::provider::deepseek::login_in_browser(crate::provider::deepseek::LOGIN_WAIT)
                    .await;
            let _ = event_tx.send(AppEvent::BrowserLoginDone(result));
        });
    }

    pub(in crate::app) fn on_browser_login(
        &mut self,
        result: Result<crate::provider::deepseek::BrowserLogin, String>,
    ) {
        // Пока окно было открыто, человек мог вставить токен руками.
        if self.state.view != View::Onboarding {
            return;
        }
        match result {
            Ok(login) => {
                self.state.onboarding.browser_login = false;
                self.finish_onboarding(
                    login.token,
                    login.device_id,
                    "Ready · logged in through the browser",
                );
            }
            Err(reason) => {
                tracing::warn!("browser login failed: {reason}");
                self.state.onboarding.browser_login_failed(&reason);
            }
        }
    }

    /// Браузер и буфер обмена — внешние процессы, на цикле событий их не ждём.
    fn run_onboarding_action(&self, action: OnboardingAction) {
        let event_tx = self.event_tx.clone();
        tokio::task::spawn_blocking(move || {
            let result = match action {
                OnboardingAction::OpenSite => open::that_detached(DEEPSEEK_CHAT_URL),
                OnboardingAction::CopySnippet => crate::clipboard::copy(TOKEN_CONSOLE_SNIPPET),
            };
            if let Err(error) = &result {
                tracing::warn!("onboarding {action:?} failed: {error}");
            }
            let _ = event_tx.send(AppEvent::OnboardingActionDone {
                action,
                ok: result.is_ok(),
            });
        });
    }
}
