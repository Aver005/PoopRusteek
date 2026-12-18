pub mod defs;

use crate::app::AppState;
use crate::config::Config;
use std::collections::HashMap;

pub struct CommandRegistry {
    commands: HashMap<String, Box<dyn Command>>,
}

pub trait Command: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn usage(&self) -> &str {
        ""
    }
    fn execute(&self, args: &str, state: &mut AppState, config: &Config) -> CommandResult;
}

/// Что делать с командой, набранной во время хода.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DuringTurn {
    /// Выполнить сразу: команда не переписывает историю и рабочее место хода.
    Now,
    /// Спросить, остановить ход и выполнить.
    Interrupt,
}

/// Команды, которые во время хода выполняются сразу. Новая команда сюда не
/// попадает сама: по умолчанию ход останавливается, это безопасно.
const RUN_DURING_TURN: &[&str] = &[
    "accounts",
    "agent",
    "agents",
    "attach",
    "autoupdate",
    "btw",
    "bypass",
    "cache-providers",
    "chats",
    "debug",
    "default-compact",
    "doctor",
    "export",
    "help",
    "instructions",
    "jobs",
    "landing",
    "logout",
    "mcp",
    "models",
    "new",
    "panel",
    "pin",
    "plan",
    "profile",
    "providers",
    "ps",
    "quit",
    "rag",
    "rag-limit",
    "rate",
    "refetch-providers",
    "roles",
    "routes",
    "search",
    "secrets",
    "serve",
    "server",
    "session",
    "skills",
    "themes",
    "timers",
    "tools",
    "update",
    "usage",
    "version",
    "whitelist",
    "wipe",
];

pub enum JobCommandAction {
    List,
    Kill(u64),
    Prune,
}

/// `/timers` — отложенные задачи агента. Взводит их инструмент `timer`,
/// человеку остаётся посмотреть список и снять лишнее.
pub enum TimerCommandAction {
    List,
    Cancel(u64),
}

/// `/rag` subcommand intents — interpreted in `apply_command_result`,
/// which has the `App`-level access (semantic service, mutable config)
/// these effects need.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RagAction {
    /// `/rag` — short how-it-works + live status + subcommand list.
    Status,
    /// `/rag on` / `/rag off` — persist the flag and flip the service.
    SetEnabled(bool),
    /// `/rag reload` — re-verify the model (re-download missing files)
    /// and re-embed every corpus.
    Reload,
    /// `/rag-limit` — show the embedder batch cap, its resolved value, and
    /// detected RAM.
    LimitStatus,
    /// `/rag-limit <n|auto|off>` — set the embedder batch cap (memory guard).
    SetLimit(crate::config::RagLimit),
}

/// `/serve` + `/server` intents — interpreted in `app/serve.rs`, which
/// owns the server handle and the mutable config these effects need.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServeAction {
    /// `/serve` — running state, address, counters, exposed models.
    Status,
    /// `/serve on` — launch the API server.
    Start,
    /// `/serve off` — shut the API server down.
    Stop,
    /// `/server <port>` — persist the port; restarts a running server.
    SetPort(u16),
    /// `/serve api <dialect>` — persist the wire dialect; restarts a
    /// running server.
    SetApi(crate::config::ServerApi),
}

/// `/update` + `/autoupdate` intents — interpreted in
/// `apply_update_action` (app::keys::dispatch), which owns the in-flight
/// guard, the event channel, and the mutable config these effects need.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateAction {
    /// `/update` — check the configured channel and install a newer build.
    Run,
    /// `/autoupdate` — show whether the startup check is enabled.
    AutoStatus,
    /// `/autoupdate on` / `/autoupdate off` — persist the flag.
    SetAuto(bool),
    /// `/update channel` — show the channel and running version.
    ChannelStatus,
    /// `/update channel stable|dev` — persist the channel.
    SetChannel(crate::config::UpdateChannel),
}

/// `/refetch-providers` + `/cache-providers` intents — interpreted in
/// `app/providers.rs::apply_provider_models_action`, which owns the model
/// cache handle and mutable config.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderModelsAction {
    /// Bare command — current periods + per-provider fetch state.
    Show,
    /// `/refetch-providers <ms>` — background refetch period (0 = off).
    SetRefetch(u64),
    /// `/cache-providers <ms>` — persisted-cache validity (0 = off).
    SetCache(u64),
}

pub enum CommandResult {
    Handled,
    /// Работа вне цикла событий (хранилище ключей, чтение файлов): задание идёт на
    /// `spawn_blocking`, текст результата приходит в чат событием.
    Detached(Box<dyn FnOnce() -> String + Send>),
    LoadSession(String),
    /// `/panel` — показать, скрыть, автомат; `None` — переключить.
    SetPanel(Option<crate::config::PanelMode>),
    /// `/bypass` — снять подтверждения и записать это в общий конфиг.
    SetBypass(bool),
    /// `/landing` — вид главной; `None` — переключить.
    SetLanding(Option<crate::config::LandingStyle>),
    /// `/resume`, `/sessions` — экран выбора сессии.
    OpenResume,
    /// `/home` — на главную: пустая беседа вместо текущей, та остаётся в `/resume`.
    GoHome,
    ResetProvider,
    Quit,
    Error(String),
    TtlUpdate(u64),
    ReloadMcp,
    /// `/mcp auth` / `/mcp oauth` — open the authorization picker (servers
    /// currently `AuthRequired`).
    OpenMcpAuth,
    /// `/mcp add [args]` — with no args, opens the method-choice modal
    /// (paste JSON vs. step-by-step wizard); with args, the handler tries
    /// `mcp_add::parse_quick_add` first and falls back to the same
    /// method-choice modal on any parse failure.
    OpenMcpAdd(Option<String>),
    ShowTools,
    Jobs(JobCommandAction),
    Timers(TimerCommandAction),
    OpenWhitelist,
    ShowSkills,
    ToggleSkill(String, bool),
    /// `/btw <question>` — run a one-shot side-answer in the background.
    Sidechat(String),
    /// `/compact [1|2|3]` — run the compaction ladder by hand. `Some(mode)`
    /// sets the focused chat's mode as well as running with it; `None` runs
    /// with whatever the chat already has (falling back to
    /// `[context] compact_mode`). Summarising needs a model call, which a
    /// synchronous command cannot make — the work belongs to the interpreter.
    Compact(Option<u8>),
    /// `/new` — open a fresh parallel chat and focus it.
    NewChat,
    /// `/chats` — open the chat switcher picker.
    OpenChats,
    /// `/agent <prompt>` — launch a background sub-agent.
    SpawnAgent(String),
    /// `/agents` — open the running-agents picker (to stop them).
    OpenAgents,
    /// `/delete` / `/delete-local` — open the session-deletion picker (or,
    /// with an explicit id, jump straight to its confirmation step).
    OpenDeleteSessions {
        scope: crate::app::events::SessionScope,
        session_id: Option<String>,
    },
    /// `/logout` and `/wipe` — open the generic confirmation modal.
    OpenConfirm(crate::app::events::ConfirmAction),
    /// `/accounts`, `/routes`, `/roles`, `/providers` — экран аккаунтов с нужным фокусом.
    OpenAccounts(crate::app::gateway_view::Focus),
    /// `/accounts add`, `/providers add [args]` — мастер аккаунта; в быстрой форме
    /// `<name> <base_url> [model] [api_key]` поля заполнены, при ошибке мастер пустой.
    OpenAccountAdd(Option<String>),
    /// `/accounts enable` — включить шлюз: старые записи становятся аккаунтами.
    EnableGateway,
    /// `/accounts disable` — выключить шлюз (с вопросом): `[[providers]]` снова ведут.
    DisableGateway,
    /// `/pin <аккаунт>` и `/pin off`.
    Pin(String),
    /// `/usage` — расход за сутки.
    ShowUsage,
    /// `/secrets set <имя>` без значения — скрытый ввод в модалке.
    PromptSecret(String),
    /// Перечитать конфиг вне цикла событий (после правки, `/cd`).
    ReloadConfig,
    /// `/providers tools <name> <native|prompt>` — как запись объявляет инструменты.
    SetProviderTools {
        name: String,
        tools: crate::config::ToolProtocol,
    },
    /// `/models` — fetch the active provider's models and open the picker.
    OpenModels,
    /// `/models <id>` — validate the id against the provider's model list
    /// and switch to it (404-style error when it doesn't exist).
    SwitchModel(String),
    /// `/rag [on|off|reload]` — semantic-matching control.
    Rag(RagAction),
    /// `/undo` — показать подтверждение отката последней правки. Сама работа
    /// идёт off-loop после «да»: чтение копии и запись файла блокирующие.
    ConfirmUndo {
        target: String,
        destructive: bool,
    },
    /// `/instructions on|off` — включить или выключить вклейку правил из
    /// `AGENTS.md`. Эффект применяет `apply_instructions_action`: пишет
    /// конфиг и перечитывает кэш секции.
    Instructions(bool),
    /// `/search <query>` — history search; results flush back as a
    /// UI-only message once the off-loop lookup completes.
    SearchHistory(String),
    /// `/themes` — open the theme gallery (live preview, instant apply).
    OpenThemes,
    /// `/themes new` — open the step-by-step theme-creation wizard.
    OpenThemeWizard,
    /// `/themes <name>` — validate the name against presets + custom
    /// themes and switch to it.
    SetTheme(String),
    /// `/serve [on|off|api <dialect>]` and `/server <port>` — API-server
    /// control.
    Serve(ServeAction),
    /// `/refetch-providers` + `/cache-providers` — provider model-list
    /// freshness knobs.
    ProviderModels(ProviderModelsAction),
    /// `/update` + `/autoupdate` — self-update control.
    Update(UpdateAction),
    /// Своя команда из markdown: в ленте `display`, модели уходит `prompt`.
    SendPrompt {
        display: String,
        prompt: String,
    },
}

/// Своя команда пользователя как обычная: имя и справка берутся из файла.
struct CustomCommandAdapter {
    name: String,
    description: String,
    usage: String,
    command: crate::custom::commands::CustomCommand,
}

impl CustomCommandAdapter {
    fn new(command: crate::custom::commands::CustomCommand) -> Self {
        let usage = command
            .argument_hint
            .as_ref()
            .map(|hint| format!("/{} {hint}", command.name))
            .unwrap_or_default();
        Self {
            name: command.name.clone(),
            description: format!("{} (custom)", command.description),
            usage,
            command,
        }
    }
}

impl Command for CustomCommandAdapter {
    fn name(&self) -> &str {
        &self.name
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn usage(&self) -> &str {
        &self.usage
    }
    fn execute(&self, args: &str, _state: &mut AppState, _config: &Config) -> CommandResult {
        let args = args.trim();
        CommandResult::SendPrompt {
            display: format!("/{} {args}", self.name).trim_end().to_string(),
            prompt: self.command.expand(args),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CommandSuggestion {
    pub name: String,
    pub description: String,
    pub usage: String,
}

/// A single command's metadata as shown by `/help`. Separate from
/// `CommandSuggestion` even though the shape matches — this one is the
/// contract with `HelpCommand`, that one is the contract with autocomplete;
/// keeping them distinct lets either evolve independently.
#[derive(Debug, Clone)]
pub struct HelpEntry {
    pub name: String,
    pub description: String,
    pub usage: String,
}

/// Parse a raw input line into `(command_name, args)`. Returns `None` if the
/// input isn't a slash command (doesn't start with `/`), in which case the
/// caller should treat it as a prompt for the agent. The name is always
/// returned bare (no leading `/`) to match `Command::name()` and the
/// registry's lookup key.
fn parse_input(input: &str) -> Option<(&str, &str)> {
    let rest = input.strip_prefix('/')?;
    let mut parts = rest.splitn(2, ' ');
    let name = parts.next().unwrap_or("");
    let args = parts.next().unwrap_or("");
    Some((name, args))
}

/// Run `body` with the trimmed, non-empty `args`. If the command was invoked
/// without an argument, return the canonical `Usage: {usage}` error instead —
/// the shared prologue for every command that requires one.
fn with_args(args: &str, usage: &str, body: impl FnOnce(&str) -> CommandResult) -> CommandResult {
    let args = args.trim();
    if args.is_empty() {
        return CommandResult::Error(format!("Usage: {usage}"));
    }
    body(args)
}

/// Persist `config`, then run `then` for the success result. `then` only runs
/// after the save landed, so success-only side effects (confirmation messages,
/// …) stay gated behind it; a failed write becomes the canonical
/// "Failed to save config" error.
fn save_config_then(config: &Config, then: impl FnOnce() -> CommandResult) -> CommandResult {
    match crate::config::save_or_message(config) {
        Ok(()) => then(),
        Err(message) => CommandResult::Error(message),
    }
}

impl CommandRegistry {
    pub fn new() -> Self {
        let mut registry = Self {
            commands: HashMap::new(),
        };
        registry.register_defaults();
        registry
    }

    fn register_defaults(&mut self) {
        self.register(Box::new(defs::attach::AttachCommand));
        self.register(Box::new(defs::home::HomeCommand));
        self.register(Box::new(defs::cwd::CwdCommand { name: "cwd" }));
        self.register(Box::new(defs::cwd::CwdCommand { name: "cd" }));
        self.register(Box::new(defs::cwd::CwdCommand { name: "move" }));
        self.register(Box::new(defs::clear::ClearCommand));
        self.register(Box::new(defs::quit::QuitCommand));
        self.register(Box::new(defs::version::VersionCommand));
        self.register(Box::new(defs::compact::CompactCommand));
        self.register(Box::new(defs::default_compact::DefaultCompactCommand));
        self.register(Box::new(defs::last::LastCommand));
        self.register(Box::new(defs::load::LoadCommand));
        self.register(Box::new(defs::session_info::SessionInfoCommand));
        self.register(Box::new(defs::session_list::SessionListCommand {
            name: "resume",
        }));
        self.register(Box::new(defs::session_list::SessionListCommand {
            name: "sessions",
        }));
        self.register(Box::new(defs::reset::ResetCommand));
        self.register(Box::new(defs::rate::RateCommand));
        self.register(Box::new(defs::retry::RetryCommand));
        self.register(Box::new(defs::mcp::McpCommand));
        self.register(Box::new(defs::accounts::AccountsCommand));
        self.register(Box::new(defs::routes::RoutesCommand));
        self.register(Box::new(defs::roles::RolesCommand));
        self.register(Box::new(defs::usage::UsageCommand));
        self.register(Box::new(defs::pin::PinCommand));
        self.register(Box::new(defs::providers::ProvidersCommand));
        self.register(Box::new(defs::models::ModelsCommand));
        self.register(Box::new(defs::tools::ToolsCommand));
        self.register(Box::new(defs::instructions::InstructionsCommand));
        self.register(Box::new(defs::plan::PlanCommand));
        self.register(Box::new(defs::bypass::BypassCommand));
        self.register(Box::new(defs::undo::UndoCommand));
        self.register(Box::new(defs::whitelist::WhitelistCommand));
        self.register(Box::new(defs::skills::SkillsCommand));
        self.register(Box::new(defs::export::ExportCommand));
        self.register(Box::new(defs::goal::GoalCommand));
        self.register(Box::new(defs::import::ImportCommand));
        self.register(Box::new(defs::ps::PsCommand));
        self.register(Box::new(defs::jobs::JobsCommand));
        self.register(Box::new(defs::timers::TimersCommand));
        self.register(Box::new(defs::btw::BtwCommand));
        self.register(Box::new(defs::chats::NewChatCommand));
        self.register(Box::new(defs::chats::ChatsCommand));
        self.register(Box::new(defs::agent::AgentCommand));
        self.register(Box::new(defs::agent::AgentsCommand));
        self.register(Box::new(defs::delete::DeleteCommand));
        self.register(Box::new(defs::delete::DeleteLocalCommand));
        self.register(Box::new(defs::logout::LogoutCommand));
        self.register(Box::new(defs::wipe::WipeCommand));
        self.register(Box::new(defs::debug::DebugCommand));
        self.register(Box::new(defs::rag::RagCommand));
        self.register(Box::new(defs::rag_limit::RagLimitCommand));
        self.register(Box::new(defs::search::SearchCommand));
        self.register(Box::new(defs::themes::ThemesCommand));
        self.register(Box::new(defs::view::PanelCommand));
        self.register(Box::new(defs::view::LandingCommand));
        self.register(Box::new(defs::serve::ServeCommand));
        self.register(Box::new(defs::serve::ServerCommand));
        self.register(Box::new(defs::provider_models::RefetchProvidersCommand));
        self.register(Box::new(defs::provider_models::CacheProvidersCommand));
        self.register(Box::new(defs::secrets::SecretsCommand));
        self.register(Box::new(defs::doctor::DoctorCommand));
        self.register(Box::new(defs::update::UpdateCommand));
        self.register(Box::new(defs::update::AutoUpdateCommand));
        self.register(Box::new(defs::profile::ProfileCommand));
        self.register(Box::new(defs::profile::OnboardingCommand));

        // Registered last so its own entry is included in the generated list.
        let help = Box::new(defs::help::HelpCommand::new(self.help_entries()));
        self.register(help);
    }

    /// Snapshot of `(name, description, usage)` for every command registered
    /// so far, sorted by name. Used to build `/help` from the live registry
    /// instead of a hand-maintained list that drifts out of sync.
    fn help_entries(&self) -> Vec<HelpEntry> {
        let mut entries: Vec<HelpEntry> = self
            .commands
            .values()
            .map(|c| HelpEntry {
                name: c.name().to_string(),
                description: c.description().to_string(),
                usage: c.usage().to_string(),
            })
            .collect();
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        entries
    }

    pub fn register(&mut self, cmd: Box<dyn Command>) {
        self.commands.insert(cmd.name().to_string(), cmd);
    }

    /// Свои команды из файлов; встроенная с тем же именем побеждает.
    pub fn register_custom(&mut self, commands: Vec<crate::custom::commands::CustomCommand>) {
        let mut added = false;
        for command in commands {
            if self.commands.contains_key(&command.name) {
                tracing::warn!(name = %command.name, path = %command.path.display(),
                    "custom command skipped: the name is taken");
                continue;
            }
            self.register(Box::new(CustomCommandAdapter::new(command)));
            added = true;
        }
        if added {
            // Справка собрана до этого: пересобрать, чтобы в ней были и свои.
            let help = Box::new(defs::help::HelpCommand::new(self.help_entries()));
            self.register(help);
        }
    }

    pub fn execute(&self, input: &str, state: &mut AppState, config: &Config) -> CommandResult {
        let input = input.trim();
        let Some((name, args)) = parse_input(input) else {
            return CommandResult::Error(format!("Not a command: {input}"));
        };

        match self.commands.get(name) {
            Some(cmd) => cmd.execute(args, state, config),
            None => CommandResult::Error(format!("Unknown command: /{name}")),
        }
    }

    /// Что делать с набранной командой, пока идёт ход. Неизвестная — сразу: она лишь сообщит об ошибке.
    pub fn during_turn(&self, input: &str) -> DuringTurn {
        match parse_input(input.trim()) {
            Some((name, _))
                if self.commands.contains_key(name) && !RUN_DURING_TURN.contains(&name) =>
            {
                DuringTurn::Interrupt
            }
            _ => DuringTurn::Now,
        }
    }

    pub fn suggest(&self, query: &str) -> Vec<CommandSuggestion> {
        let q = query.trim_start_matches('/').to_ascii_lowercase();
        let mut out: Vec<CommandSuggestion> = self
            .commands
            .values()
            .map(|c| CommandSuggestion {
                name: c.name().to_string(),
                description: c.description().to_string(),
                usage: c.usage().to_string(),
            })
            .filter(|s| q.is_empty() || s.name.to_ascii_lowercase().starts_with(&q))
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_input_strips_leading_slash_and_splits_args() {
        assert_eq!(parse_input("/goal"), Some(("goal", "")));
        assert_eq!(parse_input("/load abc123"), Some(("load", "abc123")));
        assert_eq!(
            parse_input("/attach a.txt b.txt"),
            Some(("attach", "a.txt b.txt"))
        );
    }

    fn custom(name: &str) -> crate::custom::commands::CustomCommand {
        crate::custom::commands::CustomCommand {
            name: name.to_string(),
            description: "my command".to_string(),
            argument_hint: Some("<file>".to_string()),
            template: "Review $ARGUMENTS".to_string(),
            path: std::path::PathBuf::from(format!("{name}.md")),
        }
    }

    #[test]
    fn a_custom_command_never_replaces_a_built_in_one() {
        let mut registry = CommandRegistry::new();
        let before = registry.commands.len();
        registry.register_custom(vec![custom("clear")]);
        assert_eq!(registry.commands.len(), before);
        let description = registry.commands["clear"].description();
        assert!(!description.contains("(custom)"), "{description}");
    }

    #[test]
    fn a_custom_command_is_suggested_and_listed_in_help() {
        let mut registry = CommandRegistry::new();
        registry.register_custom(vec![custom("review-it")]);
        let suggestions = registry.suggest("/review-");
        assert_eq!(suggestions.len(), 1);
        assert_eq!(suggestions[0].description, "my command (custom)");
        assert_eq!(suggestions[0].usage, "/review-it <file>");
        let help = registry.help_entries();
        assert!(help.iter().any(|entry| entry.name == "review-it"));
    }

    #[test]
    fn parse_input_rejects_non_slash_input() {
        assert_eq!(parse_input("hello there"), None);
        assert_eq!(parse_input(""), None);
    }

    /// (a) After `register_defaults`, no registered command name starts with
    /// `/`. The registry key is always the bare name — a leading slash here
    /// would make the command unreachable via `execute`, exactly like the
    /// `/goal` regression this test guards against.
    #[test]
    fn no_registered_command_name_starts_with_slash() {
        let registry = CommandRegistry::new();
        for name in registry.commands.keys() {
            assert!(
                !name.starts_with('/'),
                "command name {name:?} must not start with '/'"
            );
        }
    }

    /// (b) For every registered name, dispatching `"/{name}"` through the same
    /// parse path `execute` uses resolves to a real command in the registry.
    #[test]
    fn every_registered_command_is_reachable_via_dispatch_parse() {
        let registry = CommandRegistry::new();
        let names: Vec<String> = registry.commands.keys().cloned().collect();
        assert!(!names.is_empty(), "registry should not be empty");

        for name in names {
            let input = format!("/{name}");
            let (parsed_name, _args) = parse_input(&input)
                .unwrap_or_else(|| panic!("{input:?} should parse as a command"));
            assert!(
                registry.commands.contains_key(parsed_name),
                "parsed name {parsed_name:?} from {input:?} should resolve in the registry"
            );
        }
    }

    /// (c) `suggest("")` lists every registered command.
    /// Список «сразу» не отстаёт от реестра: опечатка или переименование видны тут.
    #[test]
    fn every_command_run_during_a_turn_is_registered() {
        let registry = CommandRegistry::new();
        for name in RUN_DURING_TURN {
            assert!(registry.commands.contains_key(*name), "/{name}");
        }
        assert_eq!(registry.during_turn("/help"), DuringTurn::Now);
        assert_eq!(registry.during_turn("/clear"), DuringTurn::Interrupt);
        assert_eq!(registry.during_turn("/compact 2"), DuringTurn::Interrupt);
        assert_eq!(registry.during_turn("/nope"), DuringTurn::Now);
    }

    #[test]
    fn suggest_empty_query_returns_every_registered_command() {
        let registry = CommandRegistry::new();
        let suggestions = registry.suggest("");
        assert_eq!(suggestions.len(), registry.commands.len());

        let suggested_names: std::collections::HashSet<&str> =
            suggestions.iter().map(|s| s.name.as_str()).collect();
        for name in registry.commands.keys() {
            assert!(
                suggested_names.contains(name.as_str()),
                "suggest(\"\") is missing registered command {name:?}"
            );
        }
    }

    /// `/help`'s entries are built from `help_entries()` before `HelpCommand`
    /// is constructed, so this checks the same snapshot every registered
    /// command name ends up in the generated help text.
    #[test]
    fn help_entries_mention_every_registered_command() {
        let registry = CommandRegistry::new();
        let entries = registry.help_entries();
        let entry_names: std::collections::HashSet<&str> =
            entries.iter().map(|e| e.name.as_str()).collect();

        for name in registry.commands.keys() {
            assert!(
                entry_names.contains(name.as_str()),
                "help_entries() is missing registered command {name:?}"
            );
        }
    }
}
