//! Правка записи `[[providers]]` при выключенном шлюзе. Имя не меняется:
//! на нём держатся `active_provider` и запись ключа в хранилище.

use super::wizard::HiddenInput;
use crate::app::input::InputState;
use crate::config::{ProviderEntry, ProviderProtocol, ToolProtocol};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    BaseUrl,
    Model,
    Window,
    Key,
    Protocol,
    Tools,
    Reasoning,
}

pub const FIELDS: [Field; 7] = [
    Field::BaseUrl,
    Field::Model,
    Field::Window,
    Field::Key,
    Field::Protocol,
    Field::Tools,
    Field::Reasoning,
];

const PROTOCOLS: [ProviderProtocol; 4] = [
    ProviderProtocol::Openai,
    ProviderProtocol::Anthropic,
    ProviderProtocol::Gemini,
    ProviderProtocol::Duck,
];

impl Field {
    pub fn label(self) -> &'static str {
        match self {
            Self::BaseUrl => "Address",
            Self::Model => "Default model",
            Self::Window => "Context window",
            Self::Key => "API key",
            Self::Protocol => "Protocol",
            Self::Tools => "Tool calls",
            Self::Reasoning => "Send reasoning back",
        }
    }

    /// Поле выбора: значение меняется стрелками, а не набором.
    pub fn is_choice(self) -> bool {
        matches!(self, Self::Protocol | Self::Tools | Self::Reasoning)
    }

    pub fn hint(self) -> &'static str {
        match self {
            Self::BaseUrl => "usually ends with /v1",
            Self::Model => "typed by hand: the server does not have to answer now",
            Self::Window => "tokens; beats [context] in the config; blank = ask the server",
            Self::Key => "hidden; blank keeps the current key",
            Self::Protocol => "Left/Right to change",
            Self::Tools => "prompt works everywhere; native needs function calling",
            Self::Reasoning => "Qwen and similar need it; the DeepSeek API refuses it",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ProviderForm {
    pub name: String,
    pub focus: usize,
    pub base_url: InputState,
    pub model: InputState,
    pub window: InputState,
    pub key: HiddenInput,
    pub has_key: bool,
    pub protocol: ProviderProtocol,
    pub tools: ToolProtocol,
    pub keep_reasoning: bool,
    pub error: Option<String>,
}

fn filled(text: &str) -> InputState {
    let mut input = InputState::default();
    input.insert_str(text);
    input
}

impl ProviderForm {
    pub fn for_entry(entry: &ProviderEntry) -> Self {
        Self {
            name: entry.name.clone(),
            focus: 0,
            base_url: filled(&entry.base_url),
            model: filled(&entry.model),
            window: filled(
                &entry
                    .context_window
                    .map(|w| w.to_string())
                    .unwrap_or_default(),
            ),
            key: HiddenInput::default(),
            has_key: entry.api_key.as_deref().is_some_and(|k| !k.is_empty()),
            protocol: entry.protocol,
            tools: entry.tools,
            keep_reasoning: entry.keep_reasoning,
            error: None,
        }
    }

    pub fn field(&self) -> Field {
        FIELDS[self.focus.min(FIELDS.len() - 1)]
    }

    pub fn step(&mut self, forward: bool) {
        let len = FIELDS.len();
        self.focus = if forward {
            (self.focus + 1) % len
        } else {
            (self.focus + len - 1) % len
        };
    }

    /// Текстовое поле под курсором; у ключа и полей выбора его нет.
    pub fn text(&mut self) -> Option<&mut InputState> {
        match self.field() {
            Field::BaseUrl => Some(&mut self.base_url),
            Field::Model => Some(&mut self.model),
            Field::Window => Some(&mut self.window),
            _ => None,
        }
    }

    /// Следующее значение поля выбора; на текстовом поле ничего не делает.
    pub fn cycle(&mut self, forward: bool) {
        match self.field() {
            Field::Protocol => {
                let at = PROTOCOLS
                    .iter()
                    .position(|p| *p == self.protocol)
                    .unwrap_or(0);
                let len = PROTOCOLS.len();
                self.protocol = PROTOCOLS[if forward {
                    (at + 1) % len
                } else {
                    (at + len - 1) % len
                }];
            }
            Field::Tools => {
                self.tools = match self.tools {
                    ToolProtocol::Prompt => ToolProtocol::Native,
                    ToolProtocol::Native => ToolProtocol::Prompt,
                };
            }
            Field::Reasoning => self.keep_reasoning = !self.keep_reasoning,
            _ => {}
        }
    }

    /// Значение поля для показа; ключ — маской или словом о том, что он есть.
    pub fn shown(&self, field: Field) -> String {
        match field {
            Field::BaseUrl => self.base_url.buffer.clone(),
            Field::Model => self.model.buffer.clone(),
            Field::Window if self.window.buffer.trim().is_empty() => "(ask the server)".to_string(),
            Field::Window => self.window.buffer.clone(),
            Field::Key if !self.key.is_empty() => self.key.mask(),
            Field::Key if self.has_key => "(set, unchanged)".to_string(),
            Field::Key => "(none)".to_string(),
            Field::Protocol => match self.protocol {
                ProviderProtocol::Openai => "OpenAI-compatible",
                ProviderProtocol::Anthropic => "Anthropic Messages",
                ProviderProtocol::Gemini => "Google Gemini",
                ProviderProtocol::Duck => "Duck.ai",
            }
            .to_string(),
            Field::Tools => match self.tools {
                ToolProtocol::Prompt => "prompt",
                ToolProtocol::Native => "native",
            }
            .to_string(),
            Field::Reasoning => if self.keep_reasoning { "on" } else { "off" }.to_string(),
        }
    }

    /// Запись с новыми полями. Ключ здесь не трогается: его забирает `key.take_secret`.
    pub fn apply_to(&self, entry: &ProviderEntry) -> Result<ProviderEntry, String> {
        Ok(ProviderEntry {
            base_url: crate::app::providers::validate_base_url(self.base_url.buffer.trim())?,
            model: self.model.buffer.trim().to_string(),
            protocol: self.protocol,
            tools: self.tools,
            keep_reasoning: self.keep_reasoning,
            context_window: self.context_window()?,
            ..entry.clone()
        })
    }

    /// Пусто — окно спросят у сервера; иначе число не меньше `MIN_CONTEXT_WINDOW`.
    fn context_window(&self) -> Result<Option<u32>, String> {
        let raw: String = self
            .window
            .buffer
            .chars()
            .filter(|c| !matches!(c, ' ' | '_' | ','))
            .collect();
        if raw.is_empty() {
            return Ok(None);
        }
        let min = crate::provider::MIN_CONTEXT_WINDOW;
        match raw.parse::<u32>() {
            Ok(tokens) if tokens >= min => Ok(Some(tokens)),
            _ => Err(format!(
                "the context window is a number of tokens, at least {min}"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry() -> ProviderEntry {
        ProviderEntry {
            name: "qwen".into(),
            base_url: "http://h:8095/v1".into(),
            api_key: Some("resolved-value".into()),
            model: "old".into(),
            protocol: ProviderProtocol::Openai,
            tools: ToolProtocol::Prompt,
            keep_reasoning: true,
            context_window: None,
        }
    }

    #[test]
    fn the_form_starts_from_the_entry_and_never_shows_the_key() {
        let form = ProviderForm::for_entry(&entry());
        assert_eq!(form.base_url.buffer, "http://h:8095/v1");
        assert_eq!(form.model.buffer, "old");
        assert_eq!(form.shown(Field::Key), "(set, unchanged)");
        assert!(!format!("{form:?}").contains("resolved-value"));
    }

    #[test]
    fn a_model_typed_by_hand_and_cycled_choices_reach_the_entry() {
        let mut form = ProviderForm::for_entry(&entry());
        form.focus = 1;
        let model = form.text().unwrap();
        model.buffer.clear();
        model.cursor = 0;
        model.insert_str("qwen4-35b");
        form.focus = 2;
        form.text().unwrap().insert_str("131_072");
        form.focus = 4;
        form.cycle(true);
        form.focus = 5;
        form.cycle(true);
        form.focus = 6;
        form.cycle(true);
        let next = form.apply_to(&entry()).unwrap();
        assert_eq!(next.model, "qwen4-35b");
        assert_eq!(next.protocol, ProviderProtocol::Anthropic);
        assert_eq!(next.tools, ToolProtocol::Native);
        assert!(!next.keep_reasoning);
        assert_eq!(next.context_window, Some(131_072));
        assert_eq!(next.name, "qwen");
        assert_eq!(next.api_key.as_deref(), Some("resolved-value"));
    }

    #[test]
    fn a_tiny_or_wordy_window_is_refused_and_blank_asks_the_server() {
        let mut form = ProviderForm::for_entry(&entry());
        form.window.insert_str("12");
        assert!(form.apply_to(&entry()).is_err());
        form.window = InputState::default();
        form.window.insert_str("lots");
        assert!(form.apply_to(&entry()).is_err());
        form.window = InputState::default();
        assert_eq!(form.apply_to(&entry()).unwrap().context_window, None);
    }

    #[test]
    fn a_bad_address_is_refused() {
        let mut form = ProviderForm::for_entry(&entry());
        form.base_url.buffer = "not a url".into();
        assert!(form.apply_to(&entry()).is_err());
    }
}
