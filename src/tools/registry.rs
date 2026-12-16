use super::*;
use crate::skills::SkillDefinition;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub struct ToolRegistry {
    tools: Mutex<HashMap<String, Arc<dyn Tool>>>,
    pub skill_tool: Mutex<Option<Arc<skill::SkillTool>>>,
    /// Отложенные задачи процесса. Живут здесь, потому что взводит их
    /// вызов инструмента, а будит `App` — общий владелец только один.
    timers: Arc<timer::TimerStore>,
    /// Свои агенты для `task`; список меняет и описание инструмента.
    agents: Mutex<Arc<[crate::custom::agents::AgentDef]>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        let registry = Self {
            tools: Mutex::new(HashMap::new()),
            skill_tool: Mutex::new(None),
            timers: Arc::new(timer::TimerStore::default()),
            agents: Mutex::new(Arc::from(Vec::new())),
        };
        registry.register_default_tools();
        registry
    }

    fn register_default_tools(&self) {
        // PowerShell is Windows-only; on non-Windows only bash is on PATH.
        // Windows dev boxes commonly also have Git Bash, so register both there.
        if cfg!(windows) {
            self.register(Arc::new(shell::ShellTool::powershell()));
            self.register(Arc::new(shell::ShellTool::bash()));
        } else {
            self.register(Arc::new(shell::ShellTool::bash()));
        }
        self.register(Arc::new(question::QuestionTool));
        self.register(Arc::new(task::TaskTool::default()));
        self.register(Arc::new(shell_control::ShellOutputTool));
        self.register(Arc::new(shell_control::ShellKillTool));
        self.register(Arc::new(shell_control::ShellListTool));
        self.register(Arc::new(shell_control::ShellInputTool));
        self.register(Arc::new(read_file::ReadFileTool));
        self.register(Arc::new(grep::GrepTool));
        self.register(Arc::new(glob::GlobTool));
        self.register(Arc::new(web_fetch::WebFetchTool));
        self.register(Arc::new(edit::EditTool));
        self.register(Arc::new(edit::WriteTool));
        self.register(Arc::new(timer::TimerTool));
        self.register(Arc::new(todo::TodoTool));
        self.register(Arc::new(profile::ApplyProfileTool));
    }

    /// Общий хэндл на хранилище таймеров: его читает и тик приложения,
    /// и ветка вызова `timer` в цикле агента.
    pub fn timers(&self) -> Arc<timer::TimerStore> {
        Arc::clone(&self.timers)
    }

    pub fn register(&self, tool: Arc<dyn Tool>) {
        let name = tool.definition().name;
        self.tools.lock().unwrap().insert(name, tool);
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.lock().unwrap().get(name).cloned()
    }

    pub fn definitions(&self) -> Vec<ToolDefinition> {
        self.tools
            .lock()
            .unwrap()
            .values()
            .map(|t| t.definition())
            .collect()
    }

    pub async fn execute(&self, name: &str, args: Value) -> ToolResult {
        match self.get(name) {
            Some(tool) => tool.execute(args).await,
            // Список имён — единственная подсказка, по которой модель
            // исправит опечатку, а не повторит её.
            None => {
                let mut names: Vec<String> = self.tools.lock().unwrap().keys().cloned().collect();
                names.sort();
                ToolResult::error(&format!(
                    "Unknown tool: {name}. Available tools: {}. MCP tools are named mcp__<server>__<tool>.",
                    names.join(", ")
                ))
            }
        }
    }

    /// Register the semantic-backed tools (`tool_search`, `history_search`).
    /// One-time, at app startup (the service handle itself never changes;
    /// its corpora do).
    pub fn register_semantic_tools(
        &self,
        semantic: std::sync::Arc<crate::semantic::SemanticService>,
    ) {
        self.register(Arc::new(tool_search::ToolSearchTool {
            semantic: std::sync::Arc::clone(&semantic),
        }));
        self.register(Arc::new(history_search::HistorySearchTool { semantic }));
    }

    pub fn set_agents(&self, agents: Vec<crate::custom::agents::AgentDef>) {
        let agents: Arc<[crate::custom::agents::AgentDef]> = agents.into();
        *self.agents.lock().unwrap() = Arc::clone(&agents);
        self.register(Arc::new(task::TaskTool { agents }));
    }

    /// Свой агент по имени, без учёта регистра.
    pub fn agent(&self, name: &str) -> Option<crate::custom::agents::AgentDef> {
        let agents = Arc::clone(&self.agents.lock().unwrap());
        agents
            .iter()
            .find(|agent| agent.name.eq_ignore_ascii_case(name))
            .cloned()
    }

    pub fn update_skills(&self, skills: Vec<SkillDefinition>) {
        let shared = Arc::new(std::sync::RwLock::new(skills));
        let skill_tool = Arc::new(skill::SkillTool {
            skills: Arc::clone(&shared),
        });
        *self.skill_tool.lock().unwrap() = Some(Arc::clone(&skill_tool));
        self.tools
            .lock()
            .unwrap()
            .insert("skill".to_string(), skill_tool);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Опечатку модель исправит, только если увидит правильные имена.
    #[tokio::test]
    async fn an_unknown_tool_lists_the_real_names() {
        let result = ToolRegistry::new()
            .execute("read_flie", serde_json::json!({}))
            .await;
        assert!(result.is_error);
        assert!(result.content.contains("read_file"), "{}", result.content);
    }

    #[test]
    fn bash_is_always_registered() {
        // bash is on PATH on every supported platform (Git Bash on Windows
        // dev boxes, native bash elsewhere) — registered unconditionally.
        let registry = ToolRegistry::new();
        assert!(registry.get("bash").is_some());
    }

    #[test]
    fn powershell_registration_matches_the_host_platform() {
        // PowerShell only exists on Windows; on non-Windows hosts it must
        // not be registered (there's no interpreter on PATH to run it).
        let registry = ToolRegistry::new();
        assert_eq!(registry.get("powershell").is_some(), cfg!(windows));
    }

    #[test]
    fn the_file_editing_tools_are_registered() {
        // Инвариант 7: новый инструмент виден модели только через реестр.
        let registry = ToolRegistry::new();
        assert!(registry.get("edit").is_some());
        assert!(registry.get("write").is_some());
        assert!(registry.get("read_file").is_some());
    }

    /// Prompt-bloat budget for the formatted builtin definitions — they are
    /// injected verbatim into every system prompt. Measured on the worst
    /// case (Windows: both shells + the skill tool; the semantic pair adds
    /// ~1.5 KB more at runtime). Bump only deliberately.
    /// 2026-12-14: 10 000 → 12 000 за `grep`, `glob`, `web_fetch` (~1.8 КБ).
    /// 2026-12-16: 12 000 → 12 500 за `apply_profile` (~500 байт, 12 347 итого).
    #[test]
    fn builtin_tool_definitions_stay_within_byte_budget() {
        let registry = ToolRegistry::new();
        registry.update_skills(Vec::new());
        let total: usize = registry
            .definitions()
            .iter()
            .map(|tool| {
                crate::util::format_tool_definition(&tool.name, &tool.description, &tool.parameters)
                    .len()
            })
            .sum();
        assert!(
            total < 12_500,
            "formatted builtin tool definitions grew to {total} bytes (budget 12500)"
        );
    }
}
