//! Свои слэш-команды из markdown-файлов; формат совместим с Claude Code и OpenCode.
//! Чистая часть: поиск файлов и подстановка аргументов, без обращения к `app`.

use super::frontmatter;
use std::path::{Path, PathBuf};

const DESCRIPTION_CHARS: usize = 80;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomCommand {
    pub name: String,
    pub description: String,
    pub argument_hint: Option<String>,
    pub template: String,
    pub path: PathBuf,
}

/// Папки с командами по убыванию старшинства: сначала проект, затем пользователь.
fn command_dirs(cwd: &Path, home: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = [
        ".pooprusteek/commands",
        ".claude/commands",
        ".opencode/command",
        ".opencode/commands",
    ]
    .iter()
    .map(|rel| cwd.join(rel))
    .collect();
    if let Some(home) = home {
        dirs.extend(
            [
                ".pooprusteek/commands",
                ".claude/commands",
                ".config/opencode/command",
                ".config/opencode/commands",
            ]
            .iter()
            .map(|rel| home.join(rel)),
        );
    }
    dirs
}

/// Найти команды; при совпадении имён побеждает папка старше, внутри папки — имя файла.
pub fn discover(cwd: &Path, home: Option<&Path>) -> Vec<CustomCommand> {
    let mut found: Vec<CustomCommand> = Vec::new();
    for dir in command_dirs(cwd, home) {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.is_file()
                    && path
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
            })
            .collect();
        files.sort();
        for path in files {
            let Some(command) = load(&path) else {
                continue;
            };
            if found.iter().all(|known| known.name != command.name) {
                found.push(command);
            }
        }
    }
    found
}

fn load(path: &Path) -> Option<CustomCommand> {
    let name = path.file_stem()?.to_str()?.to_string();
    if name.trim().is_empty() || name.contains(char::is_whitespace) || name.contains('/') {
        return None;
    }
    let content = std::fs::read_to_string(path).ok()?;
    let head = frontmatter::split(&content);
    let description = head
        .get("description")
        .map(str::to_string)
        .or_else(|| first_line(head.body))
        .unwrap_or_default();
    Some(CustomCommand {
        name,
        description,
        argument_hint: head.get("argument-hint").map(str::to_string),
        template: head.body.trim().to_string(),
        path: path.to_path_buf(),
    })
}

/// Первая непустая строка, усечённая по символам, а не по байтам.
fn first_line(body: &str) -> Option<String> {
    let line = body.lines().map(str::trim).find(|line| !line.is_empty())?;
    Some(line.chars().take(DESCRIPTION_CHARS).collect())
}

impl CustomCommand {
    /// Шаблон с аргументами: `$ARGUMENTS` — вся строка, `$1`…`$9` — по словам.
    /// Без подстановок аргументы дописываются в конец; `!`команда`` не исполняется.
    pub fn expand(&self, args: &str) -> String {
        let args = args.trim();
        let words: Vec<&str> = args.split_whitespace().collect();
        let mut out = String::with_capacity(self.template.len() + args.len());
        let mut used = false;
        let mut rest = self.template.as_str();
        while let Some(at) = rest.find('$') {
            out.push_str(&rest[..at]);
            let tail = &rest[at..];
            if let Some(after) = tail.strip_prefix("$ARGUMENTS") {
                out.push_str(args);
                used = true;
                rest = after;
                continue;
            }
            let digit = tail[1..].chars().next().and_then(|c| c.to_digit(10));
            match digit {
                Some(n @ 1..=9) => {
                    out.push_str(words.get(n as usize - 1).copied().unwrap_or(""));
                    used = true;
                    rest = &tail[2..];
                }
                _ => {
                    out.push('$');
                    rest = &tail[1..];
                }
            }
        }
        out.push_str(rest);
        if !used && !args.is_empty() {
            out.push_str("\n\n");
            out.push_str(args);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(test: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .join("pooprusteek_custom_commands")
            .join(test);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn put(root: &Path, rel: &str, content: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn command(template: &str) -> CustomCommand {
        CustomCommand {
            name: "t".into(),
            description: String::new(),
            argument_hint: None,
            template: template.into(),
            path: PathBuf::new(),
        }
    }

    #[test]
    fn folders_win_in_the_documented_order() {
        let cwd = scratch("order_cwd");
        let home = scratch("order_home");
        put(&cwd, ".opencode/commands/x.md", "opencode");
        put(&cwd, ".claude/commands/x.md", "claude");
        put(&home, ".pooprusteek/commands/x.md", "home");
        put(&home, ".pooprusteek/commands/y.md", "only home");
        let found = discover(&cwd, Some(&home));
        let by_name = |name: &str| found.iter().find(|c| c.name == name).unwrap();
        assert_eq!(by_name("x").template, "claude");
        assert_eq!(by_name("y").template, "only home");
        assert_eq!(found.len(), 2);
    }

    #[test]
    fn project_beats_user_even_in_a_later_folder() {
        let cwd = scratch("layers_cwd");
        let home = scratch("layers_home");
        put(&cwd, ".opencode/commands/x.md", "project");
        put(&home, ".pooprusteek/commands/x.md", "user");
        let found = discover(&cwd, Some(&home));
        assert_eq!(found[0].template, "project");
    }

    #[test]
    fn only_top_level_md_files_count() {
        let cwd = scratch("filter");
        put(&cwd, ".claude/commands/ok.md", "text");
        put(&cwd, ".claude/commands/notes.txt", "text");
        put(&cwd, ".claude/commands/sub/deep.md", "text");
        put(&cwd, ".claude/commands/with space.md", "text");
        let names: Vec<String> = discover(&cwd, None).into_iter().map(|c| c.name).collect();
        assert_eq!(names, ["ok"]);
    }

    #[test]
    fn description_comes_from_the_header_or_the_first_body_line() {
        let cwd = scratch("description");
        put(
            &cwd,
            ".claude/commands/a.md",
            "---\ndescription: From header\nargument-hint: <file>\n---\nBody\n",
        );
        put(
            &cwd,
            ".claude/commands/b.md",
            "\n\n  First line  \nSecond\n",
        );
        let found = discover(&cwd, None);
        assert_eq!(found[0].description, "From header");
        assert_eq!(found[0].argument_hint.as_deref(), Some("<file>"));
        assert_eq!(found[0].template, "Body");
        assert_eq!(found[1].description, "First line");
        assert_eq!(found[1].argument_hint, None);
    }

    #[test]
    fn a_long_cyrillic_description_is_cut_on_a_char_boundary() {
        let cwd = scratch("cyrillic");
        put(&cwd, ".claude/commands/r.md", &"ж".repeat(200));
        let found = discover(&cwd, None);
        assert_eq!(found[0].description.chars().count(), 80);
    }

    #[test]
    fn arguments_placeholder_takes_the_whole_line() {
        let out = command("Review $ARGUMENTS now, $ARGUMENTS").expand("src/x.rs  --deep");
        assert_eq!(out, "Review src/x.rs  --deep now, src/x.rs  --deep");
    }

    #[test]
    fn numbered_placeholders_take_words_and_missing_ones_are_empty() {
        let out = command("a=$1 b=$2 c=$3 cost $ and $x").expand("one two");
        assert_eq!(out, "a=one b=two c= cost $ and $x");
    }

    #[test]
    fn arguments_without_a_placeholder_are_appended() {
        assert_eq!(command("Do it").expand("src/x.rs"), "Do it\n\nsrc/x.rs");
        assert_eq!(command("Do it").expand("  "), "Do it");
    }

    #[test]
    fn shell_lines_are_left_as_they_are() {
        let template = "Status:\n!`git status`\n$ARGUMENTS";
        assert_eq!(command(template).expand("x"), "Status:\n!`git status`\nx");
    }
}
