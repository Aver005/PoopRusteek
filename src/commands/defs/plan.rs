use crate::app::AppState;
use crate::commands::{Command, CommandResult};
use crate::config::Config;

/// `/plan` — режим плана для текущего чата: агент читает и предлагает, но не правит.
pub struct PlanCommand;

impl Command for PlanCommand {
    fn name(&self) -> &str {
        "plan"
    }

    fn description(&self) -> &str {
        "Plan mode: the agent investigates and proposes, write/edit are disabled"
    }

    fn usage(&self) -> &str {
        "/plan [on|off]"
    }

    fn execute(&self, args: &str, state: &mut AppState, _config: &Config) -> CommandResult {
        let current = state.focused().plan_mode;
        let next = match args.trim() {
            "" => !current,
            "on" => true,
            "off" => false,
            other => {
                return CommandResult::Error(format!(
                    "Unknown argument '{other}'. Usage: /plan [on|off]"
                ));
            }
        };
        state.focused_mut().set_plan_mode(next);
        state.push_ui_system(if next {
            "📋 Plan mode ON — the agent reads and proposes; write and edit are disabled, every command asks first. A running turn follows from its next step. /plan to leave."
        } else {
            "📋 Plan mode OFF — the agent may change files again."
        });
        CommandResult::Handled
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_toggles_and_accepts_explicit_on_off() {
        let mut state = AppState::new(crate::app::conversation::Conversation::fresh_main(None));
        let config = Config::default();
        PlanCommand.execute("", &mut state, &config);
        assert!(state.focused().plan_mode);
        PlanCommand.execute("on", &mut state, &config);
        assert!(state.focused().plan_mode);
        PlanCommand.execute("off", &mut state, &config);
        assert!(!state.focused().plan_mode);
        assert!(matches!(
            PlanCommand.execute("maybe", &mut state, &config),
            CommandResult::Error(_)
        ));
    }
}
