use crate::app::AppState;
use crate::commands::{Command, CommandResult};
use crate::config::Config;

/// `/bypass` — инструменты без подтверждения; состояние сохраняется в общий конфиг.
pub struct BypassCommand;

const USAGE: &str = "/bypass [on|off]";

pub const BYPASS_ON: &str = "⚠ Bypass ON — every tool call runs without asking, including plan-mode commands, profile-protected writes and calls in foreign markup. Saved: it stays on after a restart. /bypass off to stop.";

pub const BYPASS_OFF: &str = "Bypass OFF — tools ask for approval again.";

impl Command for BypassCommand {
    fn name(&self) -> &str {
        "bypass"
    }

    fn description(&self) -> &str {
        "Run every tool without asking, kept across restarts (toggle)"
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
        CommandResult::SetBypass(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bypass_toggles_and_accepts_explicit_on_off() {
        let mut state = AppState::new(crate::app::conversation::Conversation::fresh_main(None));
        let config = Config::default();
        let set = |result| match result {
            CommandResult::SetBypass(on) => on,
            _ => panic!("expected SetBypass"),
        };
        assert!(set(BypassCommand.execute("", &mut state, &config)));
        state.bypass_approvals = true;
        assert!(
            !set(BypassCommand.execute("", &mut state, &config)),
            "toggles"
        );
        assert!(set(BypassCommand.execute("on", &mut state, &config)));
        assert!(!set(BypassCommand.execute("off", &mut state, &config)));
        assert!(matches!(
            BypassCommand.execute("maybe", &mut state, &config),
            CommandResult::Error(_)
        ));
    }
}
