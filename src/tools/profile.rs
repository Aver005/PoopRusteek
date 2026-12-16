//! `apply_profile`: модель записывает профиль, собранный в `/onboarding`.
//! Набор полей закрыт схемой; человек видит сводку и подтверждает каждый раз.

use super::*;
use crate::profile::{self, Loaded, Paths, Profile, ProjectProfile};
use serde::Deserialize;
use serde_json::{Value, json};

pub struct ApplyProfileTool;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    language: Option<String>,
    role: Option<String>,
    domain: Option<String>,
    tone: Option<String>,
    verbosity: Option<String>,
    shell: Option<bool>,
    confirm_writes: Option<bool>,
    about: Option<String>,
    project: Option<ProjectArgs>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectArgs {
    task: Option<String>,
    template: Option<String>,
    deadline: Option<String>,
    notes: Option<String>,
}

/// Пустая строка стирает поле, отсутствие — оставляет как было.
fn set(field: &mut Option<String>, value: &Option<String>) {
    if let Some(value) = value {
        let value = value.trim();
        *field = (!value.is_empty()).then(|| value.to_string());
    }
}

/// Итог слияния с тем, что уже лежит на диске.
struct Merged {
    global: Profile,
    about: Option<String>,
    project: Option<(ProjectProfile, Option<String>)>,
}

fn merge(args: &Args, current: &Loaded) -> Merged {
    let mut global = current.global.clone().unwrap_or_default();
    set(&mut global.language, &args.language);
    set(&mut global.role, &args.role);
    set(&mut global.domain, &args.domain);
    set(&mut global.tone, &args.tone);
    set(&mut global.verbosity, &args.verbosity);
    if let Some(shell) = args.shell {
        global.permissions.shell = shell;
    }
    if let Some(confirm) = args.confirm_writes {
        global.permissions.confirm_writes = confirm;
    }
    global.draft = false;
    let project = args.project.as_ref().map(|wanted| {
        let mut project = current.project.clone().unwrap_or_default();
        set(&mut project.task, &wanted.task);
        set(&mut project.template, &wanted.template);
        set(&mut project.deadline, &wanted.deadline);
        (project, wanted.notes.as_ref().map(|n| n.trim().to_string()))
    });
    Merged {
        global,
        about: args.about.as_ref().map(|a| a.trim().to_string()),
        project,
    }
}

fn parse(args: &Value) -> Result<Args, String> {
    serde_json::from_value(args.clone()).map_err(|e| format!("apply_profile: {e}"))
}

fn current_paths() -> Result<Paths, String> {
    let workspace = std::env::current_dir().map_err(|e| format!("no working folder: {e}"))?;
    Ok(Paths::current(&workspace))
}

#[async_trait]
impl Tool for ApplyProfileTool {
    fn definition(&self) -> ToolDefinition {
        // Схема в каждом системном промпте: имена полей говорят сами за себя.
        let text = json!({ "type": "string" });
        let flag = json!({ "type": "boolean" });
        ToolDefinition {
            name: crate::tools::gate::PROFILE_TOOL.to_string(),
            description: "Only during /onboarding: save the user's profile. Pass only what changed; \"\" clears a field. language is a code (ru, en); about/notes are markdown; project is the work in this folder.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "language": text, "role": text, "domain": text, "tone": text,
                    "verbosity": text, "shell": flag, "confirm_writes": flag, "about": text,
                    "project": {
                        "type": "object",
                        "properties": {
                            "task": text, "template": text, "deadline": text, "notes": text
                        }
                    }
                }
            }),
        }
    }

    fn result_is_its_own_summary(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value) -> ToolResult {
        let result = tokio::task::spawn_blocking(move || {
            let args = parse(&args)?;
            let paths = current_paths()?;
            let merged = merge(&args, &Loaded::load(paths.clone()));
            let project = merged
                .project
                .as_ref()
                .map(|(project, notes)| (project, notes.as_deref()));
            profile::save(
                &paths,
                profile::Update {
                    global: Some((&merged.global, merged.about.as_deref())),
                    project,
                },
            )
        })
        .await;
        match result {
            Ok(Ok(written)) => {
                let files: Vec<String> = written.iter().map(|p| p.display().to_string()).collect();
                ToolResult::success(&format!(
                    "Profile saved: {}. Language, tone and permissions apply from the next message.",
                    files.join(", ")
                ))
            }
            Ok(Err(error)) => ToolResult::error(&format!("Profile not saved: {error}")),
            Err(error) => ToolResult::error(&format!("Profile not saved: {error}")),
        }
    }
}

fn on_off(value: bool) -> &'static str {
    if value { "on" } else { "off" }
}

/// Сводка для окна подтверждения: что понято и что будет настроено.
pub fn preview(args: &Value) -> String {
    let args = match parse(args) {
        Ok(args) => args,
        Err(error) => {
            return format!(
                "{error}\n\n{}",
                serde_json::to_string_pretty(args).unwrap_or_default()
            );
        }
    };
    let current = current_paths().map(Loaded::load).unwrap_or_default();
    let merged = merge(&args, &current);
    let was = current.permissions();
    let now = merged.global.permissions;
    let mut out = String::from(
        "Save your profile: how the agent talks to you and what it may do.\n\nAbout you\n",
    );
    let global = &merged.global;
    for (title, value) in [
        ("language", &global.language),
        ("role", &global.role),
        ("field", &global.domain),
        ("tone", &global.tone),
        ("detail", &global.verbosity),
    ] {
        if let Some(value) = value {
            out.push_str(&format!("  {title:<10} {value}\n"));
        }
    }
    out.push_str("\nPermissions\n");
    let widened = |before: bool, after: bool| {
        if !before && after {
            "   ⚠ turns ON"
        } else {
            ""
        }
    };
    out.push_str(&format!(
        "  shell commands       {}{}\n",
        on_off(now.shell),
        widened(was.shell, now.shell)
    ));
    out.push_str(&format!(
        "  confirm every write  {}{}\n",
        on_off(now.confirm_writes),
        if was.confirm_writes && !now.confirm_writes {
            "   ⚠ turns OFF"
        } else {
            ""
        }
    ));
    if let Some(about) = merged.about.as_deref().filter(|a| !a.is_empty()) {
        out.push_str("\nNotes about you\n");
        for line in about.lines() {
            out.push_str(&format!("  {line}\n"));
        }
    }
    if let Some((project, notes)) = &merged.project {
        out.push_str(&format!(
            "\nThis folder ({})\n",
            current.paths.project_toml.display()
        ));
        for (title, value) in [
            ("task", &project.task),
            ("template", &project.template),
            ("deadline", &project.deadline),
        ] {
            if let Some(value) = value {
                out.push_str(&format!("  {title:<10} {value}\n"));
            }
        }
        for line in notes.as_deref().unwrap_or_default().lines() {
            out.push_str(&format!("  {line}\n"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_keys_are_refused() {
        let error = parse(&json!({ "language": "ru", "config_path": "/etc" })).unwrap_err();
        assert!(error.contains("config_path"), "{error}");
    }

    #[test]
    fn only_passed_fields_change_and_an_empty_string_clears() {
        let current = Loaded {
            global: Some(Profile {
                language: Some("en".into()),
                tone: Some("formal".into()),
                role: Some("student".into()),
                ..Profile::default()
            }),
            ..Loaded::default()
        };
        let args = parse(&json!({ "language": "ru", "tone": "", "shell": false })).unwrap();
        let merged = merge(&args, &current);
        assert_eq!(merged.global.language.as_deref(), Some("ru"));
        assert_eq!(merged.global.tone, None);
        assert_eq!(merged.global.role.as_deref(), Some("student"));
        assert!(!merged.global.permissions.shell);
        assert!(merged.project.is_none() && merged.about.is_none());
    }

    #[test]
    fn the_summary_flags_rights_that_widen() {
        let summary = preview(&json!({ "language": "ru", "shell": true, "role": "студент" }));
        assert!(summary.contains("language   ru"), "{summary}");
        assert!(summary.contains("shell commands       on"), "{summary}");
        let narrowed = preview(&json!({ "shell": false }));
        assert!(narrowed.contains("shell commands       off"), "{narrowed}");
        assert!(!narrowed.contains("turns ON"), "{narrowed}");
    }
}
