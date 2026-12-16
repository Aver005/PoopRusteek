use crate::app::AppState;
use crate::commands::{Command, CommandResult};
use crate::config::Config;

/// Рамка интервью: язык, пачка вопросов, лимит раундов, вызов `apply_profile`.
/// Лежит вне `assets/prompts/`: там каждый файл — встроенная роль.
const ONBOARDING_PROMPT: &str = include_str!("../../../assets/onboarding.prompt.md");

/// `/profile` — показать профиль и пути к файлам; `/profile trust` — принять
/// проектный профиль, изменённый вне приложения.
pub struct ProfileCommand;

impl Command for ProfileCommand {
    fn name(&self) -> &str {
        "profile"
    }

    fn description(&self) -> &str {
        "Show your profile (who you are, tone, permissions) and where its files are"
    }

    fn usage(&self) -> &str {
        "/profile [trust]"
    }

    fn execute(&self, args: &str, state: &mut AppState, _config: &Config) -> CommandResult {
        match args.trim() {
            "" => {
                crate::app::reload_profile(state);
                state.push_ui_system(&state.profile.describe());
                CommandResult::Handled
            }
            "trust" => {
                let workspace = std::path::PathBuf::from(&state.workspace_path);
                CommandResult::Detached(Box::new(move || {
                    let paths = crate::profile::Paths::current(&workspace);
                    match crate::profile::trust_project(&paths) {
                        Ok(()) => "Project profile accepted — /profile applies it now".to_string(),
                        Err(error) => format!("Project profile not accepted: {error}"),
                    }
                }))
            }
            other => CommandResult::Error(format!(
                "Unknown argument '{other}'. Usage: /profile [trust]"
            )),
        }
    }
}

/// `/onboarding` — короткое интервью, после которого агент подстроится под человека.
pub struct OnboardingCommand;

impl Command for OnboardingCommand {
    fn name(&self) -> &str {
        "onboarding"
    }

    fn description(&self) -> &str {
        "A short interview so the agent knows who you are and how to work with you"
    }

    fn execute(&self, _args: &str, state: &mut AppState, _config: &Config) -> CommandResult {
        crate::app::reload_profile(state);
        let current = if state.profile_section.trim().is_empty() {
            "Профиля ещё нет.".to_string()
        } else {
            state.profile_section.trim().to_string()
        };
        CommandResult::SendPrompt {
            display: "/onboarding".to_string(),
            prompt: format!("{}\n\n{current}", ONBOARDING_PROMPT.trim()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn onboarding_sends_the_interview_frame_and_hides_it_from_the_chat() {
        let mut state = AppState::new(crate::app::conversation::Conversation::fresh_main(None));
        let result = OnboardingCommand.execute("", &mut state, &Config::default());
        let CommandResult::SendPrompt { display, prompt } = result else {
            panic!("onboarding starts a turn");
        };
        assert_eq!(display, "/onboarding");
        assert!(prompt.contains("apply_profile"), "{prompt}");
        assert!(prompt.contains("5–7"), "{prompt}");
    }

    #[test]
    fn an_unknown_argument_is_an_error() {
        let mut state = AppState::new(crate::app::conversation::Conversation::fresh_main(None));
        assert!(matches!(
            ProfileCommand.execute("wipe", &mut state, &Config::default()),
            CommandResult::Error(_)
        ));
    }
}
