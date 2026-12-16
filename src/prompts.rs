/// Embedded copies of the core prompts so an installed binary works with no
/// `assets/` folder nearby (same rationale as the embedded PoW wasm in
/// `provider::pow`). A debug build prefers the source checkout — see [`load_asset_text`].
const EMBEDDED_BASE_PROMPT: &str = include_str!("../assets/prompts/base.prompt.md");
const EMBEDDED_TOOLS_PROMPT: &str = include_str!("../assets/prompts/tools.prompt.md");
/// Промптовый путь вызовов: формат `<tool_use>` и список инструментов. На
/// родном протоколе обе части не нужны — инструменты уходят полем API.
const EMBEDDED_TOOL_CALLS_PROMPT: &str = include_str!("../assets/prompts/tool-calls.prompt.md");
const EMBEDDED_TOOL_LIST_PROMPT: &str = include_str!("../assets/prompts/tool-list.prompt.md");
const EMBEDDED_GOAL_EVALUATOR_PROMPT: &str =
    include_str!("../assets/prompts/goal-evaluator.prompt.md");

#[derive(Debug, Clone)]
pub struct PromptFiles {
    pub base_prompt: String,
    pub tools_prompt: String,
    /// Подставляется в `{{call_format}}` шаблона `tools_prompt`.
    pub tool_calls_prompt: String,
    /// Подставляется в `{{tool_list}}` шаблона `tools_prompt`.
    pub tool_list_prompt: String,
    pub goal_evaluator_prompt: String,
}

pub fn load_prompt_files() -> PromptFiles {
    PromptFiles {
        base_prompt: load_asset_text("prompts/base.prompt.md", EMBEDDED_BASE_PROMPT),
        tools_prompt: load_asset_text("prompts/tools.prompt.md", EMBEDDED_TOOLS_PROMPT),
        tool_calls_prompt: load_asset_text(
            "prompts/tool-calls.prompt.md",
            EMBEDDED_TOOL_CALLS_PROMPT,
        ),
        tool_list_prompt: load_asset_text("prompts/tool-list.prompt.md", EMBEDDED_TOOL_LIST_PROMPT),
        goal_evaluator_prompt: load_asset_text(
            "prompts/goal-evaluator.prompt.md",
            EMBEDDED_GOAL_EVALUATOR_PROMPT,
        ),
    }
}

/// Живая копия из исходников в debug-сборке, иначе встроенная.
fn load_asset_text(relative_path: &str, embedded: &str) -> String {
    let Some(path) = crate::util::dev_assets_dir().map(|dir| dir.join(relative_path)) else {
        return embedded.to_string();
    };
    match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) => {
            tracing::warn!(
                "Failed to read {}: {error}; using embedded copy",
                path.display()
            );
            embedded.to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Prompt-bloat budget. The two core templates are fixed per-session
    /// overhead every DeepSeek session pays up front as flat text (the web
    /// API has no system role), and an oversized instruction block measurably
    /// degrades a weak model's adherence. Deliberate growth is fine — trim
    /// something else or bump the budget consciously in the same commit.
    #[test]
    fn core_prompt_templates_stay_within_byte_budget() {
        assert!(
            EMBEDDED_BASE_PROMPT.len() < 5_000,
            "base.prompt.md grew to {} bytes (budget 5000)",
            EMBEDDED_BASE_PROMPT.len()
        );
        // Поднято 4500 → 5500 вместе с секцией «План работы» (`todo`):
        // дисциплина обновления плана — это и есть сам инструмент, коротким
        // абзацем она не задаётся. Дальше — только за счёт урезания другого.
        // Промптовый путь несёт все три части — бюджет на их сумму.
        let tools = EMBEDDED_TOOLS_PROMPT.len()
            + EMBEDDED_TOOL_CALLS_PROMPT.len()
            + EMBEDDED_TOOL_LIST_PROMPT.len();
        assert!(
            tools < 5_500,
            "tools prompt parts grew to {tools} bytes (budget 5500). Trim something \
             else rather than raising this number."
        );
    }

    /// Потолок на то, что реально уходит модели: промпт, собранный `build` из
    /// шаблонов и определений всех встроенных инструментов, без навыков и MCP.
    #[tokio::test]
    async fn assembled_system_prompt_stays_within_byte_budget() {
        use crate::app::system_prompt::{PromptInputs, build};
        // 18 871 байт на 2026-12-14 плюс около 10% запаса.
        // 2026-12-16: 21 000 → 22 000 за `apply_profile` (~500 байт, 21 508 итого).
        const BUDGET: usize = 22_000;
        let prompts = load_prompt_files();
        let tools = crate::tools::registry::ToolRegistry::new();
        let mcp = tokio::sync::Mutex::new(crate::mcp::MCPManager::new());
        let prompt = build(PromptInputs {
            prompts: &prompts,
            skills: &[],
            skills_injection: Default::default(),
            tools: &tools,
            mcp: &mcp,
            mcp_schema_mode: Default::default(),
            workspace: "/work",
            project_instructions: "",
            profile: "",
            native_tools: false,
        })
        .await;
        assert!(
            prompt.len() < BUDGET,
            "assembled system prompt is {} bytes (budget {BUDGET}); set BUDGET to size + ~10%",
            prompt.len()
        );
    }

    #[test]
    fn debug_build_reads_the_source_checkout() {
        // Тесты — debug-сборка: файл из исходников совпадает со встроенным.
        let text = load_asset_text("prompts/base.prompt.md", "embedded-marker");
        assert_eq!(text, EMBEDDED_BASE_PROMPT);
        let missing = load_asset_text("prompts/no-such.prompt.md", "embedded-marker");
        assert_eq!(missing, "embedded-marker");
    }
}
