use super::*;
use globset::{GlobBuilder, GlobMatcher};
use ignore::WalkBuilder;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

/// Поиск файлов по маске: рядом с `grep`, без вызова оболочки.
pub struct GlobTool;

const DEFAULT_MAX_RESULTS: usize = 200;
const MAX_RESULTS_CEILING: usize = 2000;

#[async_trait]
impl Tool for GlobTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "glob".to_string(),
            description: "Find files by name pattern, newest first. Faster and more reliable than running find, ls -R or Get-ChildItem through the shell; respects .gitignore and skips hidden files and .git."
                .to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "pattern": {
                        "type": "string",
                        "description": "Glob pattern, e.g. \"**/*.rs\" or \"src/**/mod.rs\". Without a '/' it is matched against file names at any depth"
                    },
                    "path": {
                        "type": "string",
                        "description": "Directory to search in (default: current directory)"
                    },
                    "max_results": {
                        "type": "number",
                        "description": "Max paths to return (default 200, at most 2000)"
                    }
                },
                "required": ["pattern"]
            }),
        }
    }

    fn requires_approval(&self) -> bool {
        false
    }

    async fn execute(&self, args: Value) -> ToolResult {
        let Some(pattern) = args["pattern"].as_str().filter(|p| !p.trim().is_empty()) else {
            return ToolResult::error("Missing 'pattern' argument");
        };
        let root = match resolve_root(&args) {
            Ok(root) => root,
            Err(msg) => return ToolResult::error(&msg),
        };
        let max = limit_arg(
            &args,
            "max_results",
            DEFAULT_MAX_RESULTS,
            MAX_RESULTS_CEILING,
        );

        let pattern = pattern.to_string();
        // Обход диска блокирующий: не держим им асинхронный поток (инвариант 9).
        let result = tokio::task::spawn_blocking(move || glob_blocking(&root, &pattern, max))
            .await
            .unwrap_or_else(|e| Err(format!("Internal error searching files: {e}")));

        match result {
            Ok(body) => ToolResult::success(&body),
            Err(msg) => ToolResult::error(&msg),
        }
    }
}

/// Число из JSON-аргумента: целое или дробное (`3.0`), в пределах `1..=ceiling`.
pub(super) fn limit_arg(args: &Value, key: &str, default: usize, ceiling: usize) -> usize {
    args[key]
        .as_i64()
        .or_else(|| args[key].as_f64().map(|f| f as i64))
        .filter(|&v| v > 0)
        .map_or(default, |v| (v as usize).min(ceiling))
}

/// Корень поиска из `path` (по умолчанию текущая папка); пути нет — ошибка.
pub(super) fn resolve_root(args: &Value) -> Result<PathBuf, String> {
    let raw = args["path"]
        .as_str()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .unwrap_or(".");
    let root = crate::util::expand_tilde(raw);
    if root.exists() {
        Ok(root)
    } else {
        Err(format!("Path not found: {raw}"))
    }
}

/// Обход с `.gitignore` и без скрытых файлов; `.git` не заходим даже под флагом.
pub(super) fn walker(root: &Path) -> WalkBuilder {
    let mut builder = WalkBuilder::new(root);
    // Без репозитория `.gitignore` тоже действует: агент часто работает в чистой папке.
    builder.require_git(false);
    builder.filter_entry(|entry| entry.depth() == 0 || entry.file_name() != ".git");
    builder
}

/// Путь относительно корня с разделителем `/` на любой платформе.
pub(super) fn rel_slash(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// Маска имён: `*` не переходит через `/`, маска без `/` бьёт по имени файла.
pub(super) struct Mask {
    matcher: GlobMatcher,
    by_name: bool,
}

impl Mask {
    pub(super) fn new(pattern: &str) -> Result<Self, String> {
        let pattern = pattern.trim().trim_start_matches("./");
        let matcher = GlobBuilder::new(pattern)
            .literal_separator(true)
            .build()
            .map_err(|e| format!("Invalid glob pattern: {e}"))?
            .compile_matcher();
        Ok(Self {
            matcher,
            by_name: !pattern.contains('/'),
        })
    }

    pub(super) fn matches(&self, rel: &str) -> bool {
        if self.by_name {
            let name = rel.rsplit('/').next().unwrap_or(rel);
            self.matcher.is_match(name)
        } else {
            self.matcher.is_match(rel)
        }
    }
}

fn glob_blocking(root: &Path, pattern: &str, max: usize) -> Result<String, String> {
    let mask = Mask::new(pattern)?;
    if !root.is_dir() {
        return Err(format!("{} is not a directory", root.display()));
    }

    let mut found: Vec<(String, SystemTime)> = Vec::new();
    for entry in walker(root).build().flatten() {
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let rel = rel_slash(root, entry.path());
        if !mask.matches(&rel) {
            continue;
        }
        let mtime = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .unwrap_or(UNIX_EPOCH);
        found.push((rel, mtime));
    }
    if found.is_empty() {
        return Ok("No files matched.".to_string());
    }

    found.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let more = found.len().saturating_sub(max);
    let mut lines: Vec<String> = found.into_iter().take(max).map(|(path, _)| path).collect();
    if more > 0 {
        lines.push(format!(
            "... {more} more (narrow the pattern or raise max_results)"
        ));
    }
    Ok(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pooprusteek_glob_test_{tag}_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(dir: &Path, rel: &str, content: &str) -> PathBuf {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, content).unwrap();
        path
    }

    fn set_age(path: &Path, seconds_ago: u64) {
        let time = SystemTime::now() - Duration::from_secs(seconds_ago);
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(time)
            .unwrap();
    }

    #[test]
    fn recursive_pattern_lists_matching_files_with_forward_slashes() {
        let dir = temp_dir("recursive");
        write(&dir, "main.rs", "");
        write(&dir, "src/lib.rs", "");
        write(&dir, "src/deep/mod.rs", "");
        write(&dir, "notes.txt", "");

        let out = glob_blocking(&dir, "**/*.rs", 200).unwrap();
        let mut lines: Vec<&str> = out.lines().collect();
        lines.sort();
        assert_eq!(lines, ["main.rs", "src/deep/mod.rs", "src/lib.rs"]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pattern_without_slash_finds_files_in_subfolders() {
        let dir = temp_dir("byname");
        write(&dir, "a/b/c/target.rs", "");
        write(&dir, "other.txt", "");

        let out = glob_blocking(&dir, "*.rs", 200).unwrap();
        assert_eq!(out, "a/b/c/target.rs");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn star_in_a_path_pattern_does_not_cross_folders() {
        let dir = temp_dir("literal");
        write(&dir, "src/a.rs", "");
        write(&dir, "src/inner/b.rs", "");

        let out = glob_blocking(&dir, "src/*.rs", 200).unwrap();
        assert_eq!(out, "src/a.rs");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gitignored_files_are_left_out_even_without_a_repository() {
        let dir = temp_dir("gitignore");
        write(&dir, ".gitignore", "ignored.rs\nbuild/\n");
        write(&dir, "kept.rs", "");
        write(&dir, "ignored.rs", "");
        write(&dir, "build/out.rs", "");

        let out = glob_blocking(&dir, "**/*.rs", 200).unwrap();
        assert_eq!(out, "kept.rs");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hidden_files_and_the_git_folder_are_not_listed() {
        let dir = temp_dir("hidden");
        write(&dir, ".git/config.rs", "");
        write(&dir, ".secret/x.rs", "");
        write(&dir, "visible.rs", "");

        let out = glob_blocking(&dir, "**/*.rs", 200).unwrap();
        assert_eq!(out, "visible.rs");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn newest_files_come_first() {
        let dir = temp_dir("mtime");
        let old = write(&dir, "old.rs", "");
        let mid = write(&dir, "sub/mid.rs", "");
        let new = write(&dir, "new.rs", "");
        set_age(&old, 3000);
        set_age(&mid, 2000);
        set_age(&new, 1000);

        let out = glob_blocking(&dir, "**/*.rs", 200).unwrap();
        assert_eq!(out, "new.rs\nsub/mid.rs\nold.rs");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extra_files_are_counted_in_the_tail_line() {
        let dir = temp_dir("limit");
        for i in 0..5 {
            write(&dir, &format!("f{i}.rs"), "");
        }

        let out = glob_blocking(&dir, "*.rs", 2).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 3, "{out}");
        assert!(lines[2].starts_with("... 3 more"), "{out}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_match_is_a_successful_empty_answer() {
        let dir = temp_dir("nomatch");
        write(&dir, "a.txt", "");

        let out = glob_blocking(&dir, "**/*.rs", 200).unwrap();
        assert_eq!(out, "No files matched.");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_broken_pattern_is_an_error_not_a_panic() {
        let dir = temp_dir("badpattern");

        let error = glob_blocking(&dir, "src/[abc", 200).unwrap_err();
        assert!(error.contains("Invalid glob pattern"), "{error}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn limit_argument_is_clamped_to_the_ceiling_and_defaults_when_absent() {
        let args = serde_json::json!({"a": 99999, "b": 3.0, "c": -4});
        assert_eq!(limit_arg(&args, "a", 200, 2000), 2000);
        assert_eq!(limit_arg(&args, "b", 200, 2000), 3);
        assert_eq!(limit_arg(&args, "c", 200, 2000), 200);
        assert_eq!(limit_arg(&args, "missing", 200, 2000), 200);
    }
}
