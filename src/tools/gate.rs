//! Какие инструменты доступны ходу: режим плана, список своего агента и
//! права из профиля пользователя.

use std::sync::Arc;

/// Инструменты, которые сами меняют файлы. В режиме плана их нет.
const WRITE_TOOLS: [&str; 2] = ["write", "edit"];
/// Команды оболочки и управление фоновыми процессами.
const SHELL_TOOLS: [&str; 6] = [
    "bash",
    "powershell",
    "shell_output",
    "shell_kill",
    "shell_list",
    "shell_input",
];
/// Профиль меняет права и тон: человек видит каждую такую запись.
pub const PROFILE_TOOL: &str = "apply_profile";

const PLAN_NOTE: &str = "PLAN MODE is on. Investigate and design only: do not create, edit or delete files, and do not run commands that change anything (installs, writes, git commits, migrations). The write and edit tools are disabled, and every shell command is shown to the user before it runs. End the turn with a concrete step-by-step plan; the user switches plan mode off to have it carried out.";
const NO_SHELL_NOTE: &str = "The user turned shell commands off in their profile: the bash/powershell tools are refused. Do not run commands; if one is really needed, tell the user what to run and why.";

/// Ограничения из профиля пользователя. Применяет приложение, а не промпт.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Limits {
    pub no_shell: bool,
    /// Запись файла подтверждается всегда, белый список не действует.
    pub confirm_writes: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ToolGate {
    pub plan: bool,
    /// `None` — все инструменты. MCP указывается полным именем или `mcp__<сервер>`.
    pub only: Option<Arc<[String]>>,
    pub limits: Limits,
}

impl ToolGate {
    pub fn plan(plan: bool) -> Self {
        Self {
            plan,
            ..Self::default()
        }
    }

    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    /// Тот же запрет плана и права профиля, но со списком своего агента.
    pub fn with_only(&self, only: Vec<String>) -> Self {
        Self {
            only: Some(only.into()),
            ..self.clone()
        }
    }

    pub fn refusal(&self, name: &str) -> Option<String> {
        if self.plan && WRITE_TOOLS.contains(&name) {
            return Some(format!(
                "'{name}' is disabled in plan mode: nothing may be changed until the user switches plan mode off. Describe the change in your plan instead."
            ));
        }
        if self.limits.no_shell && SHELL_TOOLS.contains(&name) {
            return Some(format!(
                "'{name}' is turned off: the user does not allow shell commands (their profile, /profile). Tell the user what to run instead."
            ));
        }
        let only = self.only.as_ref()?;
        if only.iter().any(|allowed| matches(allowed, name)) {
            return None;
        }
        Some(format!(
            "'{name}' is not available to this agent. Allowed tools: {}.",
            only.join(", ")
        ))
    }

    pub fn allows(&self, name: &str) -> bool {
        self.refusal(name).is_none()
    }

    /// Спрашивать человека, даже если инструмент в белом списке: команды в плане,
    /// запись файлов по профилю и сам профиль.
    pub fn always_ask(&self, name: &str) -> bool {
        (self.plan && matches!(name, "bash" | "powershell"))
            || (self.limits.confirm_writes && WRITE_TOOLS.contains(&name))
            || name == PROFILE_TOOL
    }

    /// Системный промпт с пояснением ограничений для модели.
    pub fn decorate(&self, system_prompt: &str) -> String {
        let mut out = system_prompt.to_string();
        if let Some(only) = &self.only {
            out.push_str(&format!(
                "\n\nThis run may use only these tools: {}. Calls to any other tool are refused.",
                only.join(", ")
            ));
        }
        if self.plan {
            out.push_str("\n\n");
            out.push_str(PLAN_NOTE);
        }
        if self.limits.no_shell {
            out.push_str("\n\n");
            out.push_str(NO_SHELL_NOTE);
        }
        out
    }
}

fn matches(allowed: &str, name: &str) -> bool {
    if allowed == name {
        return true;
    }
    // `mcp__github` открывает все инструменты сервера, а не `mcp__githubx__*`.
    allowed.starts_with("mcp__")
        && name
            .strip_prefix(allowed)
            .is_some_and(|rest| rest.starts_with("__"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn only(names: &[&str]) -> ToolGate {
        ToolGate::default().with_only(names.iter().map(|n| n.to_string()).collect())
    }

    #[test]
    fn the_default_gate_allows_everything_and_adds_nothing() {
        let gate = ToolGate::default();
        assert!(gate.allows("write") && gate.allows("mcp__x__y"));
        assert_eq!(gate.decorate("base"), "base");
    }

    #[test]
    fn plan_mode_refuses_file_writes_but_not_reading_or_shell() {
        let gate = ToolGate::plan(true);
        assert!(!gate.allows("write") && !gate.allows("edit"));
        assert!(gate.allows("read_file") && gate.allows("bash") && gate.allows("grep"));
        assert!(gate.always_ask("bash") && !gate.always_ask("read_file"));
        assert!(gate.decorate("base").contains("PLAN MODE"));
    }

    #[test]
    fn a_profile_without_shell_refuses_commands_and_background_jobs() {
        let gate = ToolGate::default().with_limits(Limits {
            no_shell: true,
            confirm_writes: false,
        });
        for name in ["bash", "powershell", "shell_output", "shell_kill"] {
            assert!(!gate.allows(name), "{name}");
        }
        assert!(gate.allows("write") && gate.allows("read_file"));
        assert!(gate.decorate("base").contains("turned shell commands off"));
    }

    #[test]
    fn confirm_writes_asks_for_every_write_and_the_profile_always_asks() {
        let gate = ToolGate::default().with_limits(Limits {
            no_shell: false,
            confirm_writes: true,
        });
        assert!(gate.always_ask("write") && gate.always_ask("edit"));
        assert!(!gate.always_ask("bash"));
        assert!(ToolGate::default().always_ask(PROFILE_TOOL));
        assert!(!ToolGate::default().always_ask("write"));
    }

    /// Свой агент сужает список, но права профиля не теряет.
    #[test]
    fn an_agent_list_keeps_the_profile_limits() {
        let limits = Limits {
            no_shell: true,
            confirm_writes: true,
        };
        let gate = ToolGate::default()
            .with_limits(limits)
            .with_only(vec!["bash".into(), "write".into()]);
        assert!(!gate.allows("bash"));
        assert!(gate.always_ask("write"));
    }

    #[test]
    fn an_agent_list_allows_only_what_it_names() {
        let gate = only(&["read_file", "grep"]);
        assert!(gate.allows("grep"));
        let refusal = gate.refusal("bash").unwrap();
        assert!(refusal.contains("read_file, grep"));
    }

    #[test]
    fn a_server_prefix_opens_that_server_only() {
        let gate = only(&["mcp__github"]);
        assert!(gate.allows("mcp__github__create_issue"));
        assert!(!gate.allows("mcp__githubx__create_issue"));
    }

    #[test]
    fn an_agent_inside_plan_mode_keeps_the_plan_ban() {
        let gate = ToolGate::plan(true).with_only(vec!["edit".into(), "read_file".into()]);
        assert!(!gate.allows("edit"));
        assert!(gate.allows("read_file"));
    }
}
