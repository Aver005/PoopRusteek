//! Pure state machines for the app's modal / full-screen UI: onboarding,
//! pickers, confirm dialogs, the `Modal` enum, the delete-sessions flow, and
//! the question prompt (plus their pure key reducers).
//!
//! Split out of `events.rs` (2026-07-15 quality audit): that file keeps the
//! cross-layer `AppEvent` vocabulary that provider-agnostic layers import;
//! everything here is UI state only the app/keys/tui triangle touches. It is
//! glob-re-exported through `app::events`, so historical
//! `use crate::app::events::{Modal, PickerState, …}` paths keep resolving —
//! new code may import from here directly.

use crate::app::list::{ListCursor, ListNav};
use crate::util::char_to_byte_pos;
use std::collections::HashSet;

/// Высота списка в модалке. Совпадает с тем, что рисует `render_picker` /
/// `render_delete_sessions` / `render_question`, — модалка сама задаёт свою
/// высоту, поэтому размер окна известен уже в момент нажатия.
pub(crate) const MODAL_VISIBLE: usize = 12;

/// Модалка вопроса рисует более низкое тело, чем пикеры.
pub(crate) const QUESTION_VISIBLE: usize = 10;

#[derive(Debug, Clone)]
pub struct QuestionState {
    pub question: String,
    pub options: Vec<String>,
    pub allow_custom: bool,
    pub cursor: ListCursor,
    pub custom_input: String,
    /// Позиция каретки в строке своего варианта — к списку отношения не имеет.
    pub custom_cursor: usize,
    pub is_custom_mode: bool,
}

impl QuestionState {
    pub fn new(question: String, options: Vec<String>, allow_custom: bool) -> Self {
        Self {
            question,
            options,
            allow_custom,
            cursor: ListCursor::default(),
            custom_input: String::new(),
            custom_cursor: 0,
            is_custom_mode: false,
        }
    }
}

/// Где человек берёт токен. Прямой редирект на токен невозможен, поэтому
/// ведём на сайт и даём строку для консоли, которая кладёт токен в буфер.
pub const DEEPSEEK_CHAT_URL: &str = "https://chat.deepseek.com/";
pub const TOKEN_CONSOLE_SNIPPET: &str = "copy(JSON.parse(localStorage.userToken).value)";

/// Помощь на экране онбординга, выполняемая в фоне.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnboardingAction {
    OpenSite,
    CopySnippet,
}

impl OnboardingAction {
    pub fn outcome(self, ok: bool) -> &'static str {
        match (self, ok) {
            (Self::OpenSite, true) => {
                "Sent chat.deepseek.com to your browser — log in, then press F12"
            }
            (Self::OpenSite, false) => "Couldn't open a browser — go to chat.deepseek.com yourself",
            (Self::CopySnippet, true) => "Copied — paste it into the browser console",
            (Self::CopySnippet, false) => "Couldn't copy — select the line with Shift+drag",
        }
    }
}

/// Pure state for the in-TUI onboarding screen. No app deps — fully testable.
#[derive(Debug, Clone, Default)]
pub struct OnboardingState {
    pub input: String,
    /// Char-indexed cursor (not byte offset).
    pub cursor: usize,
    /// When true the model selector shows deepseek-reasoner as active.
    pub model_reasoner: bool,
    /// Set after a failed submit; cleared on the next keypress.
    pub error: Option<&'static str>,
    /// Итог фонового действия (открыть сайт, скопировать строку); живёт до
    /// следующей клавиши, как и `error`.
    pub info: Option<&'static str>,
    /// Окно браузера открыто, ждём вход: второе окно не открываем.
    pub browser_login: bool,
}

impl OnboardingState {
    /// Clear both status lines — any edit means the user has moved on.
    fn clear_messages(&mut self) {
        self.error = None;
        self.info = None;
    }

    /// Insert a char at the cursor position, advancing the cursor.
    pub fn insert(&mut self, ch: char) {
        self.clear_messages();
        self.input
            .insert(char_to_byte_pos(&self.input, self.cursor), ch);
        self.cursor += 1;
    }

    /// Delete the char immediately before the cursor (Backspace).
    pub fn backspace(&mut self) {
        self.clear_messages();
        if self.cursor == 0 {
            return;
        }
        self.cursor -= 1;
        self.input
            .remove(char_to_byte_pos(&self.input, self.cursor));
    }

    /// Показать итог фоновой помощи строкой статуса.
    pub fn report(&mut self, action: OnboardingAction, ok: bool) {
        let text = action.outcome(ok);
        if ok {
            self.error = None;
            self.info = Some(text);
        } else {
            self.info = None;
            self.error = Some(text);
        }
    }

    /// Toggle the model selector between deepseek-chat and deepseek-reasoner.
    pub fn toggle_model(&mut self) {
        self.model_reasoner = !self.model_reasoner;
    }

    /// Returns the model string for the selected option.
    pub fn model_str(&self) -> &'static str {
        if self.model_reasoner {
            "deepseek-reasoner"
        } else {
            "deepseek-chat"
        }
    }

    /// Enter на пустом поле — вход через браузер; с вставленным токеном — сохранение.
    pub fn wants_browser_login(&self) -> bool {
        self.input.trim().is_empty()
    }

    /// Начать вход через браузер; `false`, если окно уже открыто.
    pub fn start_browser_login(&mut self) -> bool {
        if self.browser_login {
            return false;
        }
        self.browser_login = true;
        self.error = None;
        self.info = Some("A browser window is open — log in to DeepSeek there");
        true
    }

    /// Вход через браузер не удался: короткая причина и что делать дальше.
    pub fn browser_login_failed(&mut self, reason: &str) {
        self.browser_login = false;
        self.info = None;
        self.error = Some(if reason.contains("no Chrome") {
            "No Chrome or Edge found — install one or paste the token by hand"
        } else if reason.contains("no display") {
            "No screen for a browser window — paste the token by hand"
        } else if reason.contains("closed") {
            "The browser window was closed — press Enter to try again"
        } else if reason.contains("no login in") {
            "Gave up waiting for the login — press Enter to try again"
        } else {
            "Browser login failed — see the log, or paste the token by hand"
        });
    }

    /// Validate and return the token, or set the error and return None.
    pub fn submit(&mut self) -> Option<String> {
        let token = normalize_token(&self.input);
        if token.is_empty() {
            self.error = Some("Token can't be empty — paste your userToken");
            None
        } else {
            Some(token)
        }
    }
}

/// Токен из того, что человек реально скопирует. Вкладка Application отдаёт
/// всю запись `{"value":"…","__version":"0"}`, Network — `Bearer …`.
pub fn normalize_token(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with('{')
        && let Ok(record) = serde_json::from_str::<serde_json::Value>(trimmed)
        && let Some(value) = record["value"].as_str()
    {
        return value.trim().to_string();
    }
    let mut token = trimmed.trim_matches(|c| c == '"' || c == '\'');
    // Из вкладки Network копируют и `Bearer …`, и строку заголовка целиком.
    for prefix in ["authorization:", "bearer "] {
        if let (Some(head), Some(rest)) = (token.get(..prefix.len()), token.get(prefix.len()..))
            && head.eq_ignore_ascii_case(prefix)
        {
            token = rest.trim_start();
        }
    }
    token.trim().to_string()
}

#[cfg(test)]
mod onboarding_tests {
    use super::*;

    #[test]
    fn a_token_is_taken_from_every_shape_devtools_hands_out() {
        let bare = "7CVZpg+abc/def==";
        for pasted in [
            bare.to_string(),
            format!("  {bare}\n"),
            format!("\"{bare}\""),
            format!("'{bare}'"),
            format!("Bearer {bare}"),
            format!("bearer {bare}"),
            format!("authorization: Bearer {bare}"),
            format!("{{\"value\":\"{bare}\",\"__version\":\"0\"}}"),
        ] {
            assert_eq!(normalize_token(&pasted), bare, "pasted: {pasted}");
        }
    }

    /// JSON без `value` — не запись localStorage; строку не портим, пусть
    /// сервер скажет, что токен плохой.
    #[test]
    fn json_without_a_value_is_left_alone() {
        assert_eq!(normalize_token("{\"x\":1}"), "{\"x\":1}");
    }

    #[test]
    fn info_is_cleared_on_the_next_edit() {
        let mut s = OnboardingState {
            info: Some("copied"),
            ..OnboardingState::default()
        };
        s.insert('x');
        assert!(s.info.is_none());
    }

    #[test]
    fn insert_and_backspace_ascii() {
        let mut s = OnboardingState::default();
        s.insert('a');
        s.insert('b');
        s.insert('c');
        assert_eq!(s.input, "abc");
        assert_eq!(s.cursor, 3);
        s.backspace();
        assert_eq!(s.input, "ab");
        assert_eq!(s.cursor, 2);
    }

    #[test]
    fn insert_multibyte_emoji_boundary() {
        let mut s = OnboardingState::default();
        s.insert('🔑'); // 4 bytes
        s.insert('x');
        assert_eq!(s.input, "🔑x");
        assert_eq!(s.cursor, 2); // 2 chars
        s.backspace(); // removes 'x'
        assert_eq!(s.input, "🔑");
        assert_eq!(s.cursor, 1);
        s.backspace(); // removes emoji
        assert_eq!(s.input, "");
        assert_eq!(s.cursor, 0);
    }

    #[test]
    fn backspace_at_start_is_noop() {
        let mut s = OnboardingState::default();
        s.backspace();
        assert_eq!(s.input, "");
        assert_eq!(s.cursor, 0);
    }

    #[test]
    fn toggle_model() {
        let mut s = OnboardingState::default();
        assert!(!s.model_reasoner);
        assert_eq!(s.model_str(), "deepseek-chat");
        s.toggle_model();
        assert!(s.model_reasoner);
        assert_eq!(s.model_str(), "deepseek-reasoner");
        s.toggle_model();
        assert!(!s.model_reasoner);
    }

    #[test]
    fn submit_empty_sets_error() {
        let mut s = OnboardingState::default();
        assert!(s.submit().is_none());
        assert!(s.error.is_some());
    }

    #[test]
    fn enter_on_an_empty_field_logs_in_through_the_browser_once() {
        let mut s = OnboardingState::default();
        assert!(s.wants_browser_login());
        assert!(s.start_browser_login());
        assert!(!s.start_browser_login(), "a second window is not opened");
        assert!(s.info.is_some());
        s.insert('x');
        assert!(!s.wants_browser_login(), "a pasted token is saved instead");
    }

    #[test]
    fn a_failed_browser_login_says_what_to_do_next() {
        let mut s = OnboardingState::default();
        s.start_browser_login();
        s.browser_login_failed("no Chrome, Edge or Chromium is installed");
        assert!(!s.browser_login);
        assert!(s.error.unwrap().contains("paste the token"));
        s.browser_login_failed("the browser window was closed before logging in");
        assert!(s.error.unwrap().contains("try again"));
    }

    #[test]
    fn submit_trims_whitespace() {
        let mut s = OnboardingState::default();
        for c in "  tok123  \n".chars() {
            s.insert(c);
        }
        let result = s.submit();
        assert_eq!(result.as_deref(), Some("tok123"));
    }

    #[test]
    fn error_cleared_on_insert() {
        let mut s = OnboardingState::default();
        s.submit(); // sets error
        assert!(s.error.is_some());
        s.insert('x');
        assert!(s.error.is_none());
    }

    #[test]
    fn error_cleared_on_backspace() {
        let mut s = OnboardingState::default();
        s.insert('x');
        s.submit(); // won't error (non-empty), so force it
        // Re-test with the actual empty path
        let mut s2 = OnboardingState::default();
        s2.submit();
        assert!(s2.error.is_some());
        s2.backspace(); // noop on content but still clears error
        assert!(s2.error.is_none());
    }
}

#[derive(Debug, Clone)]
pub struct PickerItem {
    pub text: String,
    pub value: String,
}

impl PickerItem {
    pub fn new(text: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            value: value.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum PickerMode {
    Single,
    Multi,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PickerKind {
    Whitelist,
    Skills,
    Chats,
    Agents,
    /// `/models` — switch the active provider's model.
    Models,
}

#[derive(Debug, Clone)]
pub struct PickerState {
    pub title: String,
    pub all_items: Vec<PickerItem>,
    pub items: Vec<PickerItem>,
    pub checked: Vec<usize>,
    pub persistent_checked: Vec<String>,
    pub cursor: ListCursor,
    pub mode: PickerMode,
    pub kind: PickerKind,
    pub search: String,
}

impl PickerState {
    pub fn new_with_kind(
        title: impl Into<String>,
        items: Vec<PickerItem>,
        mode: PickerMode,
        kind: PickerKind,
    ) -> Self {
        let all_items = items.clone();
        Self {
            title: title.into(),
            all_items,
            items,
            checked: Vec::new(),
            persistent_checked: Vec::new(),
            cursor: ListCursor::default(),
            mode,
            kind,
            search: String::new(),
        }
    }

    pub fn sync_checked(&mut self) {
        let set: HashSet<&str> = self.persistent_checked.iter().map(|s| s.as_str()).collect();
        self.checked = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, item)| set.contains(item.value.as_str()))
            .map(|(i, _)| i)
            .collect();
    }

    /// Переключить отметку на строке под курсором (только в Multi-режиме).
    pub fn toggle_at_cursor(&mut self) {
        let Some(item) = self.items.get(self.cursor.selected) else {
            return;
        };
        let value = item.value.clone();
        match self.persistent_checked.iter().position(|x| *x == value) {
            Some(at) => {
                self.persistent_checked.remove(at);
            }
            None => self.persistent_checked.push(value),
        }
        self.sync_checked();
    }

    pub fn update_search(&mut self, query: String) {
        self.search = query;
        let q = self.search.to_lowercase();
        if q.is_empty() {
            self.items = self.all_items.clone();
        } else {
            self.items = self
                .all_items
                .iter()
                .filter(|item| item.text.to_lowercase().contains(&q))
                .cloned()
                .collect();
        }
        self.sync_checked();
        self.cursor.clamp(self.items.len(), MODAL_VISIBLE);
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum PickerAction {
    Selected(Vec<usize>),
    Cancelled,
    None,
}

pub fn handle_picker_key(picker: &mut PickerState, key: crossterm::event::KeyCode) -> PickerAction {
    // Пикер фильтруется набором текста, поэтому навигация здесь только на
    // стрелках — буква ушла бы в строку поиска (`app/keys/modal.rs`).
    if let Some(nav) = ListNav::from_code(key) {
        picker.cursor.apply(nav, picker.items.len(), MODAL_VISIBLE);
        return PickerAction::None;
    }
    match key {
        crossterm::event::KeyCode::Esc => PickerAction::Cancelled,
        crossterm::event::KeyCode::Enter => match picker.mode {
            PickerMode::Single => {
                if picker.items.is_empty() {
                    PickerAction::Cancelled
                } else {
                    PickerAction::Selected(vec![picker.cursor.selected])
                }
            }
            PickerMode::Multi => {
                let mut selection = picker.checked.clone();
                selection.sort_unstable();
                selection.dedup();
                PickerAction::Selected(selection)
            }
        },
        crossterm::event::KeyCode::Char(' ') => match picker.mode {
            PickerMode::Single => {
                if picker.items.is_empty() {
                    PickerAction::None
                } else {
                    PickerAction::Selected(vec![picker.cursor.selected])
                }
            }
            PickerMode::Multi => {
                picker.toggle_at_cursor();
                PickerAction::None
            }
        },
        _ => PickerAction::None,
    }
}

// ─── Generic confirm modal ─────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub enum ConfirmAction {
    Logout,
    Wipe,
    /// `/update` invoked from a debug/`cargo run` build — confirm before
    /// replacing the running dev binary with the released one.
    Update,
    /// `/undo` — overwrites a file of the user's, or deletes one the agent
    /// created. Same class of action as `/wipe`, so the same guard.
    Undo,
    /// Команда, переписывающая историю, набрана во время хода: остановить ход и выполнить её.
    Interrupt(String),
}

/// Насколько широкое разрешение даёт «да» в модалке подтверждения.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Grant {
    /// Только этот вызов. Умолчание: узкое разрешение безопаснее широкого.
    #[default]
    Once,
    /// Все вызовы этого инструмента в этой области (`bash · cargo test`).
    Scope,
    /// Инструмент целиком, без ограничений. Прежнее поведение «always allow».
    Tool,
    /// Этот вызов и все следующие до перезапуска, любые инструменты.
    Bypass,
}

impl Grant {
    /// Соседний вариант по кругу. Область пропускается, если её нет: у
    /// MCP-инструмента сузить нечего.
    pub fn step(self, has_scope: bool, forward: bool) -> Self {
        let all = Self::all(has_scope);
        let at = all.iter().position(|g| *g == self).unwrap_or(0);
        let len = all.len();
        all[if forward {
            (at + 1) % len
        } else {
            (at + len - 1) % len
        }]
    }

    /// Подпись в модалке. Именно та, что будет записана в правило: широкое
    /// разрешение раньше пряталось за одним словом «always».
    pub fn label(self, tool: &str, scope: Option<&crate::whitelist::Scope>) -> String {
        match self {
            Grant::Once => "Just this once".to_string(),
            Grant::Scope => match scope {
                Some(scope) => format!("Always: {tool} · {}", scope.describe()),
                None => format!("Always: {tool}"),
            },
            Grant::Tool => format!(
                "{} Always: {tool} · any {}",
                crate::tui::glyphs::get().warn,
                if matches!(tool, "bash" | "powershell") {
                    "command"
                } else {
                    "call"
                }
            ),
            Grant::Bypass => format!(
                "{} Bypass: allow every tool, stop asking until restart",
                crate::tui::glyphs::get().warn
            ),
        }
    }

    /// Все варианты по порядку — модалка показывает их списком, иначе
    /// человек, видя только «just this once», не знает про остальные.
    pub fn all(has_scope: bool) -> Vec<Grant> {
        if has_scope {
            vec![Grant::Once, Grant::Scope, Grant::Tool, Grant::Bypass]
        } else {
            vec![Grant::Once, Grant::Tool, Grant::Bypass]
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ConfirmLineKind {
    Normal,
    Soft,
    Dim,
    Danger,
}

#[derive(Debug, Clone)]
pub struct ConfirmLine {
    pub text: String,
    pub kind: ConfirmLineKind,
}

impl ConfirmLine {
    pub fn normal(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            kind: ConfirmLineKind::Normal,
        }
    }
    pub fn soft(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            kind: ConfirmLineKind::Soft,
        }
    }
    pub fn dim(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            kind: ConfirmLineKind::Dim,
        }
    }
    pub fn danger(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            kind: ConfirmLineKind::Danger,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ConfirmState {
    pub title: String,
    pub lines: Vec<ConfirmLine>,
    pub action: ConfirmAction,
}

impl ConfirmState {
    pub fn logout() -> Self {
        Self {
            title: "Log out".to_string(),
            lines: vec![
                ConfirmLine::normal("Your DeepSeek token will be removed from config.toml."),
                ConfirmLine::dim("Local sessions, history and settings stay on disk."),
            ],
            action: ConfirmAction::Logout,
        }
    }

    pub fn update_dev() -> Self {
        Self {
            title: "Update from a dev build?".to_string(),
            lines: vec![
                ConfirmLine::normal(
                    "You're running a development build (debug, e.g. `cargo run`).",
                ),
                ConfirmLine::soft(
                    "Updating replaces the running binary with the released build from your update channel.",
                ),
                ConfirmLine::dim(
                    "Under `cargo run` that file lives in target/debug — cargo may keep running the downloaded release until the next source change or `cargo clean`.",
                ),
                ConfirmLine::danger("Are you sure you want to update?"),
            ],
            action: ConfirmAction::Update,
        }
    }

    pub fn interrupt(command: &str) -> Self {
        Self {
            title: "Stop the turn?".to_string(),
            lines: vec![
                ConfirmLine::normal(format!(
                    "{command} changes this chat's history or workspace."
                )),
                ConfirmLine::soft(
                    "The running turn stops first, as with Esc; then the command runs.",
                ),
                ConfirmLine::dim("No keeps the turn going and puts the command back in the input."),
            ],
            action: ConfirmAction::Interrupt(command.to_string()),
        }
    }

    /// Подтверждение отката. Текст цели приходит готовым: только журнал
    /// знает, файл восстанавливают или удаляют.
    pub fn undo(target: &str, destructive: bool) -> Self {
        let mut lines = vec![ConfirmLine::normal("Undo the agent's last file change:")];
        lines.push(ConfirmLine::soft(format!("  {target}")));
        if destructive {
            lines.push(ConfirmLine::danger(
                "The file will be DELETED — it did not exist before the edit.",
            ));
        } else {
            lines.push(ConfirmLine::dim(
                "Its content is replaced with the snapshot taken before the edit.",
            ));
        }
        Self {
            title: "Undo file change".to_string(),
            lines,
            action: ConfirmAction::Undo,
        }
    }

    pub fn wipe() -> Self {
        Self {
            title: "Wipe all local data".to_string(),
            lines: vec![
                ConfirmLine::normal("This deletes ALL Pooprusteek data on this machine:"),
                ConfirmLine::soft(
                    "  config.toml (incl. token) \u{00B7} sessions/ \u{00B7} history.json",
                ),
                ConfirmLine::soft("  mcp.json \u{00B7} whitelist.json"),
                ConfirmLine::dim(
                    "Foreign configs (.claude, .cursor, VS Code\u{2026}) are not touched.",
                ),
                ConfirmLine::danger("This action is irreversible."),
            ],
            action: ConfirmAction::Wipe,
        }
    }
}

#[derive(Debug, Clone)]
pub enum Modal {
    ToolApproval {
        tool_name: String,
        arguments: String,
        /// Кто спрашивает, если не ход на экране.
        origin: Option<String>,
        scroll_offset: usize,
        /// Что человек разрешает, если жмёт «да»: только этот вызов, эту
        /// область или инструмент целиком.
        grant: Grant,
        /// Область вызова, если её удалось вывести (`tools::approval_scope`).
        scope: Option<crate::whitelist::Scope>,
    },
    Picker(PickerState),
    Question(QuestionState),
    DeleteSessions(DeleteSessionsState),
    Confirm(ConfirmState),
    /// `/mcp add` — paste-JSON / step-by-step wizard for adding a new MCP
    /// server. State lives in `app::mcp_add` (its own module — see there).
    McpAdd(crate::app::mcp_add::McpAddState),
    /// Мастер добавления аккаунта: тип → имя → адрес и модель → секрет.
    AccountWizard(Box<crate::app::gateway_view::wizard::AccountWizard>),
    /// Скрытый ввод секрета (`/secrets set <имя>`): значение только здесь, под маской.
    SecretPrompt(Box<crate::app::gateway_view::forms::SecretPrompt>),
    /// Ограничения и избранные модели аккаунта.
    AccountLimits(Box<crate::app::gateway_view::forms::LimitsForm>),
    /// Правка записи `[[providers]]` при выключенном шлюзе.
    ProviderEdit(Box<crate::app::gateway_view::provider_form::ProviderForm>),
    /// Проектный конфиг просит изменить, куда уходят запросы; по умолчанию — отказ.
    Trust(Box<crate::app::gateway_view::forms::TrustDialog>),
}

// ─── /delete — session deletion picker ────────────────────────────

/// Which sessions the delete picker shows — and, at confirm time, WHERE the
/// deletion applies: `All` removes both copies, `Local` only the on-disk
/// file, `Remote` only the account-side chat. `/delete` opens on `All`,
/// `/delete-local` on `Local`; Tab/arrows retarget freely.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionScope {
    All,
    Local,
    Remote,
}

impl SessionScope {
    pub fn next(self) -> Self {
        match self {
            Self::All => Self::Local,
            Self::Local => Self::Remote,
            Self::Remote => Self::All,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            Self::All => Self::Remote,
            Self::Local => Self::All,
            Self::Remote => Self::Local,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Local => "Local",
            Self::Remote => "Remote",
        }
    }
}

/// One row in the delete picker: a session existing locally, remotely, or both.
#[derive(Debug, Clone)]
pub struct DeleteEntry {
    pub id: String,
    pub title: String,
    pub local: bool,
    pub remote: bool,
    /// Display timestamp (may be empty).
    pub updated_at: String,
}

/// Progress of the background remote-list fetch shown in the picker footer.
#[derive(Debug, Clone, PartialEq)]
pub enum RemoteListStatus {
    NoProvider,
    Loading,
    Ready,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum DeleteStage {
    Selecting,
    Confirming,
}

#[derive(Debug, Clone)]
pub struct DeleteSessionsState {
    pub entries: Vec<DeleteEntry>,
    pub filter: SessionScope,
    pub stage: DeleteStage,
    pub cursor: ListCursor,
    /// Checked ids; survives filter switches, but a confirm only targets ids
    /// visible under the filter active at that moment — what you see is what
    /// you delete.
    pub checked: HashSet<String>,
    /// Targets captured when entering the confirm stage.
    pub confirm_ids: Vec<String>,
    pub remote_status: RemoteListStatus,
}

impl DeleteSessionsState {
    pub fn new(
        entries: Vec<DeleteEntry>,
        filter: SessionScope,
        remote_status: RemoteListStatus,
    ) -> Self {
        Self {
            entries,
            filter,
            stage: DeleteStage::Selecting,
            cursor: ListCursor::default(),
            checked: HashSet::new(),
            confirm_ids: Vec::new(),
            remote_status,
        }
    }

    /// Entries visible under the current filter, in stored order.
    pub fn visible(&self) -> Vec<&DeleteEntry> {
        self.entries
            .iter()
            .filter(|e| match self.filter {
                SessionScope::All => true,
                SessionScope::Local => e.local,
                SessionScope::Remote => e.remote,
            })
            .collect()
    }

    /// Merge the fetched remote list into the local-seeded entries (by id).
    pub fn merge_remote(&mut self, sessions: Vec<crate::provider::RemoteSessionInfo>) {
        for s in sessions {
            if let Some(entry) = self.entries.iter_mut().find(|e| e.id == s.id) {
                entry.remote = true;
                if entry.updated_at.is_empty() {
                    entry.updated_at = s.updated_at.unwrap_or_default();
                }
            } else {
                self.entries.push(DeleteEntry {
                    id: s.id,
                    title: s.title,
                    local: false,
                    remote: true,
                    updated_at: s.updated_at.unwrap_or_default(),
                });
            }
        }
        self.remote_status = RemoteListStatus::Ready;
    }

    /// The ids a confirm would target: checked entries visible under the
    /// current filter, or the highlighted one when nothing is checked.
    pub fn confirm_targets(&self) -> Vec<String> {
        let visible = self.visible();
        let checked: Vec<String> = visible
            .iter()
            .filter(|e| self.checked.contains(&e.id))
            .map(|e| e.id.clone())
            .collect();
        if !checked.is_empty() {
            return checked;
        }
        visible
            .get(self.cursor.selected)
            .map(|e| vec![e.id.clone()])
            .unwrap_or_default()
    }
}

/// What the delete-picker key handler asks the app shell to do.
#[derive(Debug, Clone, PartialEq)]
pub enum DeleteAction {
    None,
    Close,
    Execute {
        ids: Vec<String>,
        scope: SessionScope,
    },
}

pub fn handle_delete_sessions_key(
    state: &mut DeleteSessionsState,
    key: crossterm::event::KeyCode,
) -> DeleteAction {
    use crossterm::event::KeyCode;

    match state.stage {
        DeleteStage::Confirming => match key {
            KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => DeleteAction::Execute {
                ids: std::mem::take(&mut state.confirm_ids),
                scope: state.filter,
            },
            KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => {
                state.stage = DeleteStage::Selecting;
                state.confirm_ids.clear();
                DeleteAction::None
            }
            _ => DeleteAction::None,
        },
        DeleteStage::Selecting => {
            if let Some(nav) = ListNav::from_code_vim(key) {
                state
                    .cursor
                    .apply(nav, state.visible().len(), MODAL_VISIBLE);
                return DeleteAction::None;
            }
            match key {
                KeyCode::Esc | KeyCode::Char('q') => DeleteAction::Close,
                KeyCode::Char(' ') => {
                    if let Some(id) = state
                        .visible()
                        .get(state.cursor.selected)
                        .map(|entry| entry.id.clone())
                        && !state.checked.remove(&id)
                    {
                        state.checked.insert(id);
                    }
                    DeleteAction::None
                }
                KeyCode::Tab | KeyCode::Right => {
                    state.filter = state.filter.next();
                    state.cursor.reset();
                    DeleteAction::None
                }
                KeyCode::BackTab | KeyCode::Left => {
                    state.filter = state.filter.prev();
                    state.cursor.reset();
                    DeleteAction::None
                }
                KeyCode::Char('a') | KeyCode::Char('A') => {
                    // Toggle select-all within the current filter view.
                    let visible_ids: Vec<String> =
                        state.visible().iter().map(|e| e.id.clone()).collect();
                    let all_checked = !visible_ids.is_empty()
                        && visible_ids.iter().all(|id| state.checked.contains(id));
                    for id in visible_ids {
                        if all_checked {
                            state.checked.remove(&id);
                        } else {
                            state.checked.insert(id);
                        }
                    }
                    DeleteAction::None
                }
                KeyCode::Enter => {
                    let targets = state.confirm_targets();
                    if targets.is_empty() {
                        return DeleteAction::None;
                    }
                    state.confirm_ids = targets;
                    state.stage = DeleteStage::Confirming;
                    DeleteAction::None
                }
                _ => DeleteAction::None,
            }
        }
    }
}

pub fn handle_question_key(
    qs: &mut QuestionState,
    key: crossterm::event::KeyCode,
) -> Option<String> {
    match qs.options.is_empty() {
        true => match key {
            crossterm::event::KeyCode::Char('y')
            | crossterm::event::KeyCode::Char('Y')
            | crossterm::event::KeyCode::Enter => Some("yes".to_string()),
            crossterm::event::KeyCode::Char('n')
            | crossterm::event::KeyCode::Char('N')
            | crossterm::event::KeyCode::Esc => Some("no".to_string()),
            _ => None,
        },
        false => {
            if qs.is_custom_mode {
                match key {
                    crossterm::event::KeyCode::Esc => {
                        qs.is_custom_mode = false;
                        qs.custom_input.clear();
                        qs.custom_cursor = 0;
                        None
                    }
                    crossterm::event::KeyCode::Enter => {
                        let trimmed = qs.custom_input.trim().to_string();
                        if trimmed.is_empty() {
                            None
                        } else {
                            Some(trimmed)
                        }
                    }
                    crossterm::event::KeyCode::Backspace => {
                        if qs.custom_cursor > 0 {
                            qs.custom_cursor -= 1;
                            let byte_pos = char_to_byte_pos(&qs.custom_input, qs.custom_cursor);
                            qs.custom_input.remove(byte_pos);
                        }
                        None
                    }
                    crossterm::event::KeyCode::Delete => {
                        let byte_pos = char_to_byte_pos(&qs.custom_input, qs.custom_cursor);
                        if byte_pos < qs.custom_input.len() {
                            qs.custom_input.remove(byte_pos);
                        }
                        None
                    }
                    crossterm::event::KeyCode::Left => {
                        qs.custom_cursor = qs.custom_cursor.saturating_sub(1);
                        None
                    }
                    crossterm::event::KeyCode::Right => {
                        let max = qs.custom_input.chars().count();
                        qs.custom_cursor = (qs.custom_cursor + 1).min(max);
                        None
                    }
                    crossterm::event::KeyCode::Home => {
                        qs.custom_cursor = 0;
                        None
                    }
                    crossterm::event::KeyCode::End => {
                        qs.custom_cursor = qs.custom_input.chars().count();
                        None
                    }
                    crossterm::event::KeyCode::Char(c) => {
                        let byte_pos = char_to_byte_pos(&qs.custom_input, qs.custom_cursor);
                        qs.custom_input.insert(byte_pos, c);
                        qs.custom_cursor += 1;
                        None
                    }
                    _ => None,
                }
            } else {
                if let Some(nav) = ListNav::from_code_vim(key) {
                    qs.cursor.apply(nav, qs.options.len(), QUESTION_VISIBLE);
                    return None;
                }
                match key {
                    crossterm::event::KeyCode::Enter | crossterm::event::KeyCode::Char(' ') => {
                        let selected = qs.cursor.selected;
                        if qs.allow_custom && selected >= qs.options.len().saturating_sub(1) {
                            qs.is_custom_mode = true;
                            qs.custom_input.clear();
                            qs.custom_cursor = 0;
                            None
                        } else {
                            Some(qs.options[selected].clone())
                        }
                    }
                    crossterm::event::KeyCode::Esc => Some(String::new()),
                    _ => None,
                }
            }
        }
    }
}

#[cfg(test)]
mod delete_picker_tests {
    use super::*;
    use crossterm::event::KeyCode;

    fn entry(id: &str, local: bool, remote: bool) -> DeleteEntry {
        DeleteEntry {
            id: id.to_string(),
            title: format!("title-{id}"),
            local,
            remote,
            updated_at: String::new(),
        }
    }

    fn state(filter: SessionScope) -> DeleteSessionsState {
        DeleteSessionsState::new(
            vec![
                entry("both", true, true),
                entry("loc", true, false),
                entry("rem", false, true),
            ],
            filter,
            RemoteListStatus::Ready,
        )
    }

    #[test]
    fn filter_controls_visibility() {
        let mut s = state(SessionScope::All);
        assert_eq!(s.visible().len(), 3);
        s.filter = SessionScope::Local;
        assert_eq!(
            s.visible()
                .iter()
                .map(|e| e.id.as_str())
                .collect::<Vec<_>>(),
            ["both", "loc"]
        );
        s.filter = SessionScope::Remote;
        assert_eq!(
            s.visible()
                .iter()
                .map(|e| e.id.as_str())
                .collect::<Vec<_>>(),
            ["both", "rem"]
        );
    }

    #[test]
    fn tab_cycles_filter_and_resets_cursor() {
        let mut s = state(SessionScope::All);
        s.cursor.selected = 2;
        assert_eq!(
            handle_delete_sessions_key(&mut s, KeyCode::Tab),
            DeleteAction::None
        );
        assert_eq!(s.filter, SessionScope::Local);
        assert_eq!(s.cursor, ListCursor::default());
        handle_delete_sessions_key(&mut s, KeyCode::Tab);
        assert_eq!(s.filter, SessionScope::Remote);
        handle_delete_sessions_key(&mut s, KeyCode::Tab);
        assert_eq!(s.filter, SessionScope::All);
        handle_delete_sessions_key(&mut s, KeyCode::BackTab);
        assert_eq!(s.filter, SessionScope::Remote);
    }

    #[test]
    fn space_toggles_check_and_enter_confirms_checked_visible_only() {
        let mut s = state(SessionScope::All);
        handle_delete_sessions_key(&mut s, KeyCode::Char(' ')); // check "both"
        handle_delete_sessions_key(&mut s, KeyCode::Down);
        handle_delete_sessions_key(&mut s, KeyCode::Char(' ')); // check "loc"
        assert!(s.checked.contains("both") && s.checked.contains("loc"));

        // Under the Remote filter only "both" of the checked set is visible —
        // confirm must target just that one (what you see is what you delete).
        s.filter = SessionScope::Remote;
        handle_delete_sessions_key(&mut s, KeyCode::Enter);
        assert_eq!(s.stage, DeleteStage::Confirming);
        assert_eq!(s.confirm_ids, vec!["both".to_string()]);

        // Execute binds the scope to the active filter.
        let action = handle_delete_sessions_key(&mut s, KeyCode::Enter);
        assert_eq!(
            action,
            DeleteAction::Execute {
                ids: vec!["both".to_string()],
                scope: SessionScope::Remote
            }
        );
    }

    #[test]
    fn enter_with_nothing_checked_targets_cursor_row() {
        let mut s = state(SessionScope::Local);
        handle_delete_sessions_key(&mut s, KeyCode::Down); // cursor -> "loc"
        handle_delete_sessions_key(&mut s, KeyCode::Enter);
        assert_eq!(s.confirm_ids, vec!["loc".to_string()]);
    }

    #[test]
    fn confirm_stage_backs_out_on_n_or_esc() {
        let mut s = state(SessionScope::All);
        handle_delete_sessions_key(&mut s, KeyCode::Enter);
        assert_eq!(s.stage, DeleteStage::Confirming);
        assert_eq!(
            handle_delete_sessions_key(&mut s, KeyCode::Char('n')),
            DeleteAction::None
        );
        assert_eq!(s.stage, DeleteStage::Selecting);
        assert!(s.confirm_ids.is_empty());
    }

    #[test]
    fn select_all_toggles_within_filter_view() {
        let mut s = state(SessionScope::Local);
        handle_delete_sessions_key(&mut s, KeyCode::Char('a'));
        assert!(
            s.checked.contains("both") && s.checked.contains("loc") && !s.checked.contains("rem")
        );
        handle_delete_sessions_key(&mut s, KeyCode::Char('a'));
        assert!(s.checked.is_empty());
    }

    #[test]
    fn merge_remote_marks_existing_and_appends_new() {
        let mut s = DeleteSessionsState::new(
            vec![
                entry("shared", true, false),
                entry("local-only", true, false),
            ],
            SessionScope::All,
            RemoteListStatus::Loading,
        );
        s.merge_remote(vec![
            crate::provider::RemoteSessionInfo {
                id: "shared".to_string(),
                title: "remote title".to_string(),
                updated_at: Some("2026-07-03T00:00:00Z".to_string()),
            },
            crate::provider::RemoteSessionInfo {
                id: "remote-only".to_string(),
                title: "fresh".to_string(),
                updated_at: None,
            },
        ]);
        assert_eq!(s.remote_status, RemoteListStatus::Ready);
        let shared = s.entries.iter().find(|e| e.id == "shared").unwrap();
        assert!(shared.local && shared.remote);
        let fresh = s.entries.iter().find(|e| e.id == "remote-only").unwrap();
        assert!(!fresh.local && fresh.remote);
        assert_eq!(s.entries.len(), 3);
    }

    #[test]
    fn escape_closes_from_selecting() {
        let mut s = state(SessionScope::All);
        assert_eq!(
            handle_delete_sessions_key(&mut s, KeyCode::Esc),
            DeleteAction::Close
        );
    }
}

#[cfg(test)]
mod confirm_tests {
    use super::*;

    #[test]
    fn logout_confirm_state() {
        let cs = ConfirmState::logout();
        assert_eq!(cs.title, "Log out");
        assert_eq!(cs.action, ConfirmAction::Logout);
        assert_eq!(cs.lines.len(), 2);
        assert_eq!(cs.lines[0].kind, ConfirmLineKind::Normal);
        assert_eq!(cs.lines[1].kind, ConfirmLineKind::Dim);
    }

    #[test]
    fn wipe_confirm_state() {
        let cs = ConfirmState::wipe();
        assert_eq!(cs.title, "Wipe all local data");
        assert_eq!(cs.action, ConfirmAction::Wipe);
        assert!(cs.lines.iter().any(|l| l.kind == ConfirmLineKind::Danger));
        assert_eq!(cs.lines[0].kind, ConfirmLineKind::Normal);
    }
}

#[cfg(test)]
mod picker_tests {
    use super::*;
    use crossterm::event::KeyCode;

    fn multi_picker() -> PickerState {
        PickerState::new_with_kind(
            "pick",
            vec![
                PickerItem::new("alpha", "a"),
                PickerItem::new("bravo", "b"),
                PickerItem::new("gamma", "c"),
            ],
            PickerMode::Multi,
            PickerKind::Chats,
        )
    }

    #[test]
    fn picker_navigates_on_arrows_only() {
        let mut picker = multi_picker();
        assert_eq!(
            handle_picker_key(&mut picker, KeyCode::Down),
            PickerAction::None
        );
        assert_eq!(picker.cursor.selected, 1);
        // Буквы уходят в строку фильтра (`app/keys/modal.rs`), а не курсору.
        for code in [KeyCode::Char('j'), KeyCode::Char('k'), KeyCode::Char('g')] {
            handle_picker_key(&mut picker, code);
            assert_eq!(picker.cursor.selected, 1, "{code:?} сдвинул курсор");
        }
    }

    #[test]
    fn every_letter_is_searchable_including_j_and_k() {
        // Раньше 'j' и 'k' были вырезаны из фильтра ради навигации, поэтому
        // ни "json", ни "kubernetes" в пикере было не найти.
        let mut picker = PickerState::new_with_kind(
            "pick",
            vec![
                PickerItem::new("json parser", "a"),
                PickerItem::new("kubernetes", "b"),
                PickerItem::new("alpha", "c"),
            ],
            PickerMode::Single,
            PickerKind::Chats,
        );
        picker.update_search("j".to_string());
        assert_eq!(picker.items.len(), 1);
        picker.update_search("kube".to_string());
        assert_eq!(picker.items.len(), 1);
    }

    #[test]
    fn picker_space_toggles_the_row_under_the_cursor() {
        let mut picker = multi_picker();
        handle_picker_key(&mut picker, KeyCode::Down);
        handle_picker_key(&mut picker, KeyCode::Char(' '));
        assert_eq!(picker.persistent_checked, vec!["b".to_string()]);
        assert_eq!(picker.checked, vec![1]);
        handle_picker_key(&mut picker, KeyCode::Char(' '));
        assert!(picker.persistent_checked.is_empty());
        assert!(picker.checked.is_empty());
    }

    #[test]
    fn a_filter_that_hides_the_cursor_row_pulls_it_back_in() {
        let mut picker = multi_picker();
        handle_picker_key(&mut picker, KeyCode::End);
        assert_eq!(picker.cursor.selected, 2);
        picker.update_search("alpha".to_string());
        assert_eq!(picker.items.len(), 1);
        assert_eq!(picker.cursor.selected, 0);
    }
}

#[cfg(test)]
mod grant_tests {
    use super::*;

    /// Без области `Scope` пропускается — иначе на MCP-инструменте цикл
    /// предлагал бы разрешение, которое некуда записать.
    #[test]
    fn the_grant_cycle_skips_scope_when_there_is_none() {
        assert_eq!(Grant::default(), Grant::Once);
        assert_eq!(Grant::Once.step(false, true), Grant::Tool);
        assert_eq!(Grant::Tool.step(false, true), Grant::Bypass);
        assert_eq!(Grant::Bypass.step(false, true), Grant::Once);
        assert_eq!(
            Grant::all(false),
            vec![Grant::Once, Grant::Tool, Grant::Bypass]
        );
    }

    #[test]
    fn the_grant_cycle_visits_every_option_when_a_scope_exists() {
        assert_eq!(Grant::Once.step(true, true), Grant::Scope);
        assert_eq!(Grant::Scope.step(true, true), Grant::Tool);
        assert_eq!(Grant::Tool.step(true, true), Grant::Bypass);
        assert_eq!(Grant::Bypass.step(true, true), Grant::Once);
        assert_eq!(Grant::Once.step(true, false), Grant::Bypass);
        assert_eq!(
            Grant::all(true),
            vec![Grant::Once, Grant::Scope, Grant::Tool, Grant::Bypass]
        );
    }

    /// Самое широкое разрешение должно быть подписано так, чтобы его нельзя
    /// было принять за узкое: раньше всё пряталось за словом «always».
    #[test]
    fn the_widest_grant_is_labelled_as_unlimited() {
        let scope = crate::whitelist::Scope::Command(vec!["cargo".into(), "test".into()]);
        let narrow = Grant::Scope.label("bash", Some(&scope));
        assert!(narrow.contains("cargo test"), "{narrow}");
        let widest = Grant::Tool.label("bash", Some(&scope));
        assert!(widest.contains("any command"), "{widest}");
        assert!(!widest.contains("cargo test"), "{widest}");
    }
}
