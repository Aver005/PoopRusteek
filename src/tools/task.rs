use super::*;
use crate::custom::agents::AgentDef;
use serde_json::{Value, json};
use std::sync::Arc;

/// `task` — spawn an isolated sub-agent. This struct only carries the schema the
/// model sees; the actual spawn is special-cased in the agent loop (like
/// `question`), so a foreground sub-agent's result can be returned inline and a
/// background one can be tracked. If it is ever executed directly it means a
/// sub-agent tried to spawn another — which is not allowed.
#[derive(Default)]
pub struct TaskTool {
    /// Свои агенты пользователя: их имена и описания модель видит в схеме.
    pub agents: Arc<[AgentDef]>,
}

const BASE_DESCRIPTION: &str = "Delegate a focused subtask to an isolated sub-agent with its own fresh context. The sub-agent has the same tools, works independently, and returns only its final answer (its intermediate steps don't clutter this conversation). Use for self-contained research/analysis/multi-step work. By default it runs to completion and returns the result here; set background=true to launch it without waiting (you'll be notified when it finishes).";

impl TaskTool {
    fn description(&self) -> String {
        if self.agents.is_empty() {
            return BASE_DESCRIPTION.to_string();
        }
        let list: Vec<String> = self
            .agents
            .iter()
            .map(|agent| format!("- {}: {}", agent.name, agent.description))
            .collect();
        format!(
            "{BASE_DESCRIPTION}\n\nSpecialised agents (pass the name as `agent`; each has its own instructions and may have fewer tools):\n{}",
            list.join("\n")
        )
    }
}

#[async_trait]
impl Tool for TaskTool {
    fn definition(&self) -> ToolDefinition {
        let mut properties = json!({
            "description": {
                "type": "string",
                "description": "A short label for the subtask (a few words)."
            },
            "prompt": {
                "type": "string",
                "description": "The full task / instructions for the sub-agent."
            },
            "background": {
                "type": "boolean",
                "description": "If true, launch detached and return immediately instead of waiting for the result."
            }
        });
        if !self.agents.is_empty() {
            let names: Vec<&str> = self
                .agents
                .iter()
                .map(|agent| agent.name.as_str())
                .collect();
            properties["agent"] = json!({
                "type": "string",
                "enum": names,
                "description": "Optional: name of a specialised agent to run the subtask."
            });
        }
        ToolDefinition {
            name: crate::tools::TASK_TOOL_NAME.to_string(),
            description: self.description(),
            parameters: json!({
                "type": "object",
                "properties": properties,
                "required": ["prompt"]
            }),
        }
    }

    async fn execute(&self, _args: Value) -> ToolResult {
        ToolResult::error("Sub-agents cannot spawn further sub-agents.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(name: &str) -> AgentDef {
        AgentDef {
            name: name.to_string(),
            description: format!("{name} does things"),
            tools: None,
            prompt: String::new(),
        }
    }

    #[test]
    fn without_agents_the_schema_has_no_agent_field() {
        let definition = TaskTool::default().definition();
        assert!(definition.parameters["properties"].get("agent").is_none());
        assert_eq!(definition.description, BASE_DESCRIPTION);
    }

    #[test]
    fn known_agents_are_listed_and_offered_as_an_enum() {
        let tool = TaskTool {
            agents: vec![agent("reviewer"), agent("writer")].into(),
        };
        let definition = tool.definition();
        assert!(
            definition
                .description
                .contains("- reviewer: reviewer does things")
        );
        assert_eq!(
            definition.parameters["properties"]["agent"]["enum"],
            json!(["reviewer", "writer"])
        );
    }
}
