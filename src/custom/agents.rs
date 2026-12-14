//! Свои агенты из `.md`: роль и набор инструментов для `task`.
//! Формат Claude Code (`name`, `description`, `tools`); `model` пока не читается.

use super::frontmatter;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct AgentDef {
    pub name: String,
    pub description: String,
    /// `None` — все инструменты; пустой список — только ответ текстом.
    pub tools: Option<Vec<String>>,
    pub prompt: String,
}

impl AgentDef {
    /// Роль агента дописывается к общему промпту: формат вызовов в нём нужен всем.
    pub fn apply(&self, system_prompt: &str) -> String {
        format!(
            "{system_prompt}\n\n## Your role: {}\n\n{}",
            self.name,
            self.prompt.trim()
        )
    }
}

/// Папки по старшинству: проект раньше пользователя, своя раньше чужих.
fn agent_dirs(cwd: &Path, home: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = vec![
        cwd.join(".pooprusteek").join("agents"),
        cwd.join(".claude").join("agents"),
        cwd.join(".opencode").join("agent"),
        cwd.join(".opencode").join("agents"),
    ];
    if let Some(home) = home {
        dirs.push(home.join(".pooprusteek").join("agents"));
        dirs.push(home.join(".claude").join("agents"));
        dirs.push(home.join(".config").join("opencode").join("agent"));
        dirs.push(home.join(".config").join("opencode").join("agents"));
    }
    dirs
}

pub fn discover(cwd: &Path, home: Option<&Path>) -> Vec<AgentDef> {
    let mut found: Vec<AgentDef> = Vec::new();
    for dir in agent_dirs(cwd, home) {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.is_file() && path.extension().is_some_and(|ext| ext == "md"))
            .collect();
        paths.sort();
        for path in paths {
            let Ok(content) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Some(agent) = parse(&path, &content) else {
                continue;
            };
            if !found
                .iter()
                .any(|known| known.name.eq_ignore_ascii_case(&agent.name))
            {
                found.push(agent);
            }
        }
    }
    found
}

fn parse(path: &Path, content: &str) -> Option<AgentDef> {
    let fm = frontmatter::split(content);
    let stem = path.file_stem()?.to_string_lossy().to_string();
    let name = fm.get("name").unwrap_or(&stem).trim().to_string();
    if name.is_empty() || name.contains(char::is_whitespace) {
        return None;
    }
    let prompt = fm.body.trim().to_string();
    let description = fm
        .get("description")
        .map(str::to_string)
        .or_else(|| {
            prompt
                .lines()
                .find(|l| !l.trim().is_empty())
                .map(str::to_string)
        })
        .unwrap_or_default();
    let tools = fm.get("tools").map(|_| {
        let mut mapped: Vec<String> = Vec::new();
        for tool in fm.list("tools").iter().flat_map(|tool| map_tool_name(tool)) {
            if !mapped.contains(&tool) {
                mapped.push(tool);
            }
        }
        mapped
    });
    Some(AgentDef {
        name,
        description: crate::util::one_line_label(&description, 160),
        tools,
        prompt,
    })
}

/// Имена инструментов Claude Code в наши; свои и `mcp__*` проходят как есть.
fn map_tool_name(name: &str) -> Vec<String> {
    let ours: &[&str] = match name {
        "Read" => &["read_file"],
        "Write" => &["write"],
        "Edit" | "MultiEdit" => &["edit"],
        "Bash" => &["bash", "powershell"],
        "Grep" => &["grep"],
        "Glob" | "LS" => &["glob"],
        "WebFetch" => &["web_fetch"],
        "TodoWrite" => &["todo"],
        // Нет аналога или не нужно суб-агенту: поиск в сети, блокноты, `Task`.
        "WebSearch" | "NotebookEdit" | "NotebookRead" | "Task" => &[],
        // Карта OpenCode (`write: false`) не поддержана.
        other if other.contains(':') => &[],
        other => return vec![other.to_string()],
    };
    ours.iter().map(|name| name.to_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pooprusteek_agents_test_{tag}_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(dir: &Path, rel: &str, content: &str) {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    #[test]
    fn a_claude_code_agent_is_read_with_its_tools_mapped() {
        let root = temp_dir("claude");
        write(
            &root,
            ".claude/agents/reviewer.md",
            "---\nname: reviewer\ndescription: Reviews diffs\ntools: Read, Grep, Glob, Bash\n---\nYou review code.\n",
        );
        let agents = discover(&root, None);
        assert_eq!(agents.len(), 1);
        let agent = &agents[0];
        assert_eq!(agent.description, "Reviews diffs");
        assert_eq!(
            agent.tools.as_deref().unwrap(),
            ["read_file", "grep", "glob", "bash", "powershell"]
        );
        assert!(
            agent
                .apply("BASE")
                .starts_with("BASE\n\n## Your role: reviewer")
        );
    }

    #[test]
    fn without_a_tools_key_the_agent_gets_every_tool() {
        let root = temp_dir("all");
        write(&root, ".pooprusteek/agents/writer.md", "Writes docs.\n");
        let agents = discover(&root, None);
        assert_eq!(agents[0].name, "writer");
        assert_eq!(agents[0].description, "Writes docs.");
        assert!(agents[0].tools.is_none());
    }

    #[test]
    fn the_project_copy_wins_over_the_home_copy() {
        let project = temp_dir("project");
        let home = temp_dir("home");
        write(
            &project,
            ".claude/agents/x.md",
            "---\ndescription: project\n---\n",
        );
        write(
            &home,
            ".pooprusteek/agents/x.md",
            "---\ndescription: home\n---\n",
        );
        write(
            &home,
            ".pooprusteek/agents/y.md",
            "---\ndescription: only home\n---\n",
        );
        let agents = discover(&project, Some(&home));
        let names: Vec<_> = agents
            .iter()
            .map(|a| (a.name.as_str(), a.description.as_str()))
            .collect();
        assert_eq!(names, [("x", "project"), ("y", "only home")]);
    }

    #[test]
    fn tools_without_a_counterpart_leave_an_explicitly_empty_list() {
        let root = temp_dir("empty");
        write(
            &root,
            ".claude/agents/s.md",
            "---\ntools: WebSearch\n---\nbody",
        );
        assert_eq!(discover(&root, None)[0].tools.as_deref(), Some(&[][..]));
    }
}
