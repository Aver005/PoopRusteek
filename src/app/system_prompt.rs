//! System-prompt assembly.
//!
//! Builds the agent's system prompt from its actual inputs — the prompt
//! templates, enabled skills, the tool registry, the MCP manager, and the
//! workspace path — taken as explicit narrow parameters rather than reaching
//! into all of `App`. One section-builder per template slot; `build` only
//! gathers inputs and substitutes.

use crate::config::{McpSchemaMode, SkillInjectionMode};
use crate::mcp::MCPManager;
use crate::mcp::manager::FullMCPTool;
use crate::mcp::types::MCPResource;
use crate::prompts::PromptFiles;
use crate::skills::SkillDefinition;
use crate::tools::registry::ToolRegistry;

/// Входы сборки промпта. Восемь позиционных аргументов на месте вызова уже не
/// читаются — та же болезнь, что `TurnSpec` лечит уровнем выше.
pub struct PromptInputs<'a> {
    pub prompts: &'a PromptFiles,
    pub skills: &'a [SkillDefinition],
    pub skills_injection: SkillInjectionMode,
    pub tools: &'a ToolRegistry,
    pub mcp: &'a tokio::sync::Mutex<MCPManager>,
    pub mcp_schema_mode: McpSchemaMode,
    pub workspace: &'a str,
    /// Секция из `AGENTS.md` рабочей папки; пустая строка, если её нет.
    pub project_instructions: &'a str,
    /// Секция профиля пользователя; пустая, если профиля нет.
    pub profile: &'a str,
    /// Провайдер получает инструменты полем API (`LLMProvider::native_tools`):
    /// формат `<tool_use>` и список инструментов в промпте тогда лишние.
    pub native_tools: bool,
}

pub async fn build(input: PromptInputs<'_>) -> String {
    let PromptInputs {
        prompts,
        skills,
        skills_injection,
        tools,
        mcp,
        mcp_schema_mode,
        workspace,
        project_instructions,
        profile,
        native_tools,
    } = input;
    let user = std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "user".to_string());
    let os = std::env::consts::OS.to_string();

    // Snapshot the manager's lists and drop the lock before building any
    // text — the sections are pure, so there is no reason to hold it.
    let (all_mcp_tools, all_mcp_resources) = {
        let mcp_guard = mcp.lock().await;
        (mcp_guard.get_all_tools(), mcp_guard.get_all_resources())
    };
    let mcp_deferred = mcp_schema_mode.deferred_for(all_mcp_tools.len());

    let builtin_section = builtin_section(tools);
    let mcp_section = format!(
        "{}{}",
        mcp_tool_section(&all_mcp_tools, mcp_deferred),
        mcp_resource_section(&all_mcp_resources, mcp_deferred)
    );

    let base_prompt = prompts
        .base_prompt
        .replace("{{user}}", &user)
        .replace("{{folder}}", workspace)
        .replace("{{os}}", &os);
    let tools_prompt = if native_tools {
        prompts
            .tools_prompt
            .replace("{{call_format}}", "")
            .replace("{{tool_list}}", "")
    } else {
        prompts
            .tools_prompt
            .replace("{{call_format}}", &prompts.tool_calls_prompt)
            .replace("{{tool_list}}", &prompts.tool_list_prompt)
            .replace("{{builtin_tools}}", &builtin_section)
            .replace("{{mcp_tools}}", &mcp_section)
    };

    let skills_section =
        crate::skills::discovery::load_enabled_skills_content(skills, skills_injection);

    // Инструкции проекта идут последними: recency работает на правила проекта,
    // а абсолютные правила пере-заякорены внутри самой секции.
    let assembled = format!(
        "{}\n\n{}{}{}{}",
        base_prompt.trim(),
        tools_prompt.trim(),
        skills_section,
        profile,
        project_instructions
    );
    // Prompt-size telemetry: every DeepSeek session pays this up front as
    // flat text, so section growth is worth noticing before users do.
    crate::debug_log::log(
        "system_prompt.assembled",
        format!(
            "bytes: base={} tools={} builtin_defs={} mcp={} skills={} profile={} instructions={} total={}",
            base_prompt.len(),
            tools_prompt.len(),
            builtin_section.len(),
            mcp_section.len(),
            skills_section.len(),
            profile.len(),
            project_instructions.len(),
            assembled.len()
        ),
    );
    assembled
}

/// `{{builtin_tools}}`: full definitions of every builtin tool.
fn builtin_section(tools: &ToolRegistry) -> String {
    let builtin_tools = tools.definitions();
    if builtin_tools.is_empty() {
        return "- none".to_string();
    }
    builtin_tools
        .iter()
        .map(|tool| {
            crate::util::format_tool_definition(&tool.name, &tool.description, &tool.parameters)
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Tool half of `{{mcp_tools}}`: full definitions — or, deferred, a
/// server-level summary ONLY. Individual tools are not listed at all:
/// semantic hints attach full definitions of the tools relevant to each
/// request, and `tool_search` covers explicit lookup, so up-front
/// enumeration is pure context waste (a couple of servers is already 50+
/// lines).
fn mcp_tool_section(all_mcp_tools: &[FullMCPTool], deferred: bool) -> String {
    if all_mcp_tools.is_empty() {
        return "- none".to_string();
    }
    if deferred {
        let mut per_server: std::collections::BTreeMap<&str, usize> =
            std::collections::BTreeMap::new();
        for full in all_mcp_tools {
            let server = full
                .full_name
                .strip_prefix(crate::mcp::MCP_TOOL_PREFIX)
                .and_then(|rest| rest.split("__").next())
                .unwrap_or("?");
            *per_server.entry(server).or_default() += 1;
        }
        let mut lines = vec![format!(
            "{} MCP tools from {} connected server(s) are available but NOT listed here. Relevant tools (with full parameter schemas) are suggested to you automatically per request. To find one yourself, call `tool_search` with a short description of the capability you need (any language) — it returns exact tool names (`mcp__<server>__<tool>`) and their schemas. Never guess or invent MCP tool names.\n\nConnected servers:",
            all_mcp_tools.len(),
            per_server.len(),
        )];
        for (server, count) in &per_server {
            lines.push(format!("- {server} ({count} tools)"));
        }
        return lines.join("\n");
    }
    all_mcp_tools
        .iter()
        .map(|full| {
            crate::util::format_tool_definition(
                &full.full_name,
                &full.tool.description,
                &full.tool.input_schema,
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Resource half of `{{mcp_tools}}`: an itemized catalog — or, deferred, a
/// count. Same rationale as deferred tool schemas: an itemized resource
/// catalog is up-front context spend with no read path in the agent loop
/// today.
fn mcp_resource_section(all_mcp_resources: &[MCPResource], deferred: bool) -> String {
    if all_mcp_resources.is_empty() {
        return String::new();
    }
    if deferred {
        return format!(
            "\n\n{} MCP resource(s) from the connected servers exist but are not listed here.",
            all_mcp_resources.len()
        );
    }
    let mut lines = vec!["\n\n### Available MCP resources:".to_string()];
    for r in all_mcp_resources {
        let desc = r.description.as_deref().unwrap_or("");
        let name = if r.name.is_empty() { &r.uri } else { &r.name };
        lines.push(format!("- `{}`: {} ({})", name, desc, r.uri));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn assembled(native_tools: bool) -> String {
        let prompts = crate::prompts::load_prompt_files();
        let tools = ToolRegistry::new();
        let mcp = tokio::sync::Mutex::new(MCPManager::new());
        build(PromptInputs {
            prompts: &prompts,
            skills: &[],
            skills_injection: SkillInjectionMode::default(),
            tools: &tools,
            mcp: &mcp,
            mcp_schema_mode: McpSchemaMode::default(),
            workspace: "/work",
            project_instructions: "",
            profile: "",
            native_tools,
        })
        .await
    }

    /// Родной протокол: формат `<tool_use>` и список инструментов не нужны,
    /// советы по работе с инструментами остаются.
    #[tokio::test]
    async fn a_native_provider_gets_no_call_format_and_no_tool_list() {
        let prompt = assembled(false).await;
        assert!(prompt.contains("<tool_use>"));
        assert!(prompt.contains("# Доступные инструменты"));
        let native = assembled(true).await;
        assert!(!native.contains("<tool_use>"), "{native}");
        assert!(!native.contains("# Доступные инструменты"));
        assert!(!native.contains("{{"), "no slot left unfilled: {native}");
        assert!(native.contains("## План работы"));
    }
}
