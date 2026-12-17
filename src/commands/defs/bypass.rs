use crate::app::AppState;
use crate::commands::{Command, CommandResult};
use crate::config::Config;

/// `/bypass` — инструменты без подтверждения до перезапуска.
pub struct BypassCommand;

const USAGE: &str = "/bypass [on|off]";

pub const BYPASS_ON: &str = "⚠ Bypass ON — every tool call runs without asking until restart, including plan-mode commands, profile-protected writes and calls in foreign markup. /bypass off to stop.";

impl Command for BypassCommand {
    fn name(&self) -> &str {
        "bypass"
    }

    fn description(&self) -> &str {
        "Run every tool without asking until restart (toggle)"
    }

    fn usage(&self) -> &str {
        USAGE
    }

    fn execute(&self, args: &str, state: &mut AppState, _config: &Config) -> CommandResult {
        let next = match args.trim() {
            "" => !state.bypass_approvals,
            "on" => true,
            "off" => false,
            other => {
                return CommandResult::Error(format!("Unknown argument '{other}'. Usage: {USAGE}"));
            }
        };
        state.bypass_approvals = next;
        state.push_ui_system(if next {
            BYPASS_ON
        } else {
            "Bypass OFF — tools ask for approval again."
        });
        CommandResult::Handled
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bypass_toggles_and_accepts_explicit_on_off() {
        let mut state = AppState::new(crate::app::conversation::Conversation::fresh_main(None));
        let config = Config::default();
        BypassCommand.execute("", &mut state, &config);
        assert!(state.bypass_approvals);
        BypassCommand.execute("on", &mut state, &config);
        assert!(state.bypass_approvals);
        BypassCommand.execute("off", &mut state, &config);
        assert!(!state.bypass_approvals);
        assert!(matches!(
            BypassCommand.execute("maybe", &mut state, &config),
            CommandResult::Error(_)
        ));
    }
}
