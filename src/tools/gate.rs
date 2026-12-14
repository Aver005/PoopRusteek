//! Какие инструменты доступны ходу: режим плана и список своего агента.

use std::sync::Arc;

/// Инструменты, которые сами меняют файлы. В режиме плана их нет.
const WRITE_TOOLS: [&str; 2] = ["write", "edit"];

const PLAN_NOTE: &str = "PLAN MODE is on. Investigate and design only: do not create, edit or delete files, and do not run commands that change anything (installs, writes, git commits, migrations). The write and edit tools are disabled, and every shell command is shown to the user before it runs. End the turn with a concrete step-by-step plan; the user switches plan mode off to have it carried out.";

#[derive(Debug, Clone, Default)]
pub struct ToolGate {
    pub plan: bool,
    /// `None` — все инструменты. MCP указывается полным именем или `mcp__<сервер>`.
    pub only: Option<Arc<[String]>>,
}

impl ToolGate {
    pub fn plan(plan: bool) -> Self {
        Self { plan, only: None }
    }

    /// Тот же запрет плана, но со списком своего агента.
    pub fn with_only(&self, only: Vec<String>) -> Self {
        Self {
            plan: self.plan,
            only: Some(only.into()),
        }
    }

    pub fn refusal(&self, name: &str) -> Option<String> {
        if self.plan && WRITE_TOOLS.contains(&name) {
            return Some(format!(
                "'{name}' is disabled in plan mode: nothing may be changed until the user switches plan mode off. Describe the change in your plan instead."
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

    /// Строже ли обычного подтверждение команд: в плане белый список не действует.
    pub fn always_ask_shell(&self) -> bool {
        self.plan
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
        assert!(gate.always_ask_shell());
        assert!(gate.decorate("base").contains("PLAN MODE"));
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
