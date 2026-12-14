use super::glob::{Mask, limit_arg, rel_slash, resolve_root, walker};
use super::*;
use regex::{Regex, RegexBuilder};
use std::path::PathBuf;

/// Поиск по содержимому файлов: регулярное выражение, `.gitignore`, режимы вывода.
pub struct GrepTool;

const DEFAULT_MAX_RESULTS: usize = 100;
const MAX_RESULTS_CEILING: usize = 1000;
const MAX_CONTEXT: usize = 5;
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
const BINARY_PROBE_BYTES: usize = 8 * 1024;
const MAX_LINE_BYTES: usize = 300;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Files,
    Content,
    Count,
}

struct Options {
    regex: Regex,
    mask: Option<Mask>,
    mode: Mode,
    context: usize,
    max: usize,
}

impl Options {
    fn from_args(args: &Value) -> Result<Self, String> {
        let Some(pattern) = args["pattern"].as_str().filter(|p| !p.is_empty()) else {
            return Err("Missing 'pattern' argument".to_string());
        };
        let regex = RegexBuilder::new(pattern)
            .case_insensitive(args["ignore_case"].as_bool().unwrap_or(false))
            .build()
            .map_err(|e| format!("Invalid regex: {e}"))?;
        let mask = match args["glob"].as_str().filter(|g| !g.trim().is_empty()) {
            Some(glob) => Some(Mask::new(glob)?),
            None => None,
        };
        let mode = match args["output_mode"].as_str() {
            None | Some("files") => Mode::Files,
            Some("content") => Mode::Content,
            Some("count") => Mode::Count,
            Some(other) => {
                return Err(format!(
                    "Invalid output_mode '{other}' (use files, content or count)"
                ));
            }
        };
        Ok(Self {
            regex,
            mask,
            mode,
            context: limit_arg(args, "context", 0, MAX_CONTEXT),
            max: limit_arg(
                args,
                "max_results",
                DEFAULT_MAX_RESULTS,
                MAX_RESULTS_CEILING,
            ),
        })
    }
}

#[async_trait]
impl Tool for GrepTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "grep".to_string(),
            description: "Search file contents with a regular expression (Rust regex syntax). Faster and more reliable than running grep, rg or Select-String through the shell; respects .gitignore, skips hidden, binary and large files."
                .to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "pattern": {
                        "type": "string",
                        "description": "Regular expression to search for"
                    },
                    "path": {
                        "type": "string",
                        "description": "Directory or file to search (default: current directory)"
                    },
                    "glob": {
                        "type": "string",
                        "description": "Only search files whose path matches, e.g. \"*.rs\" or \"src/**/*.ts\""
                    },
                    "ignore_case": {
                        "type": "boolean",
                        "description": "Case-insensitive match (default false)"
                    },
                    "output_mode": {
                        "type": "string",
                        "enum": ["files", "content", "count"],
                        "description": "files: paths with matches (default); content: matching lines as path:line: text; count: matches per file"
                    },
                    "context": {
                        "type": "number",
                        "description": "Lines of context around each match, 0-5 (content mode only)"
                    },
                    "max_results": {
                        "type": "number",
                        "description": "Max files (or matching lines in content mode) to return (default 100, at most 1000)"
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
        let options = match Options::from_args(&args) {
            Ok(options) => options,
            Err(msg) => return ToolResult::error(&msg),
        };
        let root = match resolve_root(&args) {
            Ok(root) => root,
            Err(msg) => return ToolResult::error(&msg),
        };

        // Обход диска блокирующий: не держим им асинхронный поток (инвариант 9).
        match tokio::task::spawn_blocking(move || grep_blocking(&root, &options)).await {
            Ok(body) => ToolResult::success(&body),
            Err(e) => ToolResult::error(&format!("Internal error searching files: {e}")),
        }
    }
}

/// Накопитель вывода: показывает до `max` единиц, остальные только считает.
struct Report {
    lines: Vec<String>,
    shown: usize,
    more: usize,
    max: usize,
}

impl Report {
    fn new(max: usize) -> Self {
        Self {
            lines: Vec::new(),
            shown: 0,
            more: 0,
            max,
        }
    }

    /// Единица вывода — одна строка: файл или пара «файл: число».
    fn unit(&mut self, line: String) {
        if self.shown < self.max {
            self.shown += 1;
            self.lines.push(line);
        } else {
            self.more += 1;
        }
    }

    /// Единица — совпавшая строка; вокруг неё `context` строк, группы делит `--`.
    fn content(&mut self, rel: &str, lines: &[&str], hits: &[usize], context: usize) {
        let mut last: Option<usize> = None;
        for (n, &hit) in hits.iter().enumerate() {
            if self.shown >= self.max {
                self.more += hits.len() - n;
                return;
            }
            self.shown += 1;
            let wanted = hit.saturating_sub(context);
            let start = wanted.max(last.map_or(0, |l| l + 1));
            let end = (hit + context).min(lines.len() - 1);
            let detached = last.map_or(!self.lines.is_empty(), |l| wanted > l + 1);
            if context > 0 && detached {
                self.lines.push("--".to_string());
            }
            for (index, line) in lines.iter().enumerate().take(end + 1).skip(start) {
                let sep = if hits.binary_search(&index).is_ok() {
                    ':'
                } else {
                    '-'
                };
                self.lines
                    .push(format!("{rel}{sep}{}{sep} {}", index + 1, clip_line(line)));
            }
            last = Some(end.max(last.unwrap_or(0)));
        }
    }

    fn finish(mut self) -> String {
        if self.lines.is_empty() {
            return "No matches.".to_string();
        }
        if self.more > 0 {
            self.lines.push(format!(
                "... {} more (narrow the pattern or raise max_results)",
                self.more
            ));
        }
        self.lines.join("\n")
    }
}

fn clip_line(line: &str) -> String {
    let cut = crate::util::truncate_at_char_boundary(line, MAX_LINE_BYTES);
    if cut.len() < line.len() {
        format!("{cut}…")
    } else {
        cut.to_string()
    }
}

/// Текст файла для поиска или `None`: двоичный, крупный, закрытый или нечитаемый.
fn read_searchable(path: &Path) -> Option<String> {
    if std::fs::metadata(path).ok()?.len() > MAX_FILE_BYTES {
        return None;
    }
    if crate::config::protect::read_refusal(path).is_some() {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    if bytes[..bytes.len().min(BINARY_PROBE_BYTES)].contains(&0) {
        return None;
    }
    Some(crate::util::decode_process_output(&bytes).into_owned())
}

fn collect_files(root: &Path, mask: Option<&Mask>) -> Vec<(String, PathBuf)> {
    let mut files = Vec::new();
    if root.is_file() {
        let name = root
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        if mask.is_none_or(|m| m.matches(&name)) {
            files.push((name, root.to_path_buf()));
        }
        return files;
    }
    for entry in walker(root).build().flatten() {
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let rel = rel_slash(root, entry.path());
        if mask.is_none_or(|m| m.matches(&rel)) {
            files.push((rel, entry.into_path()));
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    files
}

fn grep_blocking(root: &Path, options: &Options) -> String {
    let mut report = Report::new(options.max);
    for (rel, path) in collect_files(root, options.mask.as_ref()) {
        let Some(text) = read_searchable(&path) else {
            continue;
        };
        let lines: Vec<&str> = text.lines().collect();
        let is_hit = |line: &&str| options.regex.is_match(line);
        match options.mode {
            Mode::Files => {
                if lines.iter().any(is_hit) {
                    report.unit(rel);
                }
            }
            Mode::Count | Mode::Content => {
                let hits: Vec<usize> = lines
                    .iter()
                    .enumerate()
                    .filter(|(_, line)| is_hit(line))
                    .map(|(index, _)| index)
                    .collect();
                if hits.is_empty() {
                    continue;
                }
                if options.mode == Mode::Count {
                    report.unit(format!("{rel}: {}", hits.len()));
                } else {
                    report.content(&rel, &lines, &hits, options.context);
                }
            }
        }
    }
    report.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pooprusteek_grep_test_{tag}_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(dir: &Path, rel: &str, content: &[u8]) {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn run(dir: &Path, args: Value) -> String {
        grep_blocking(dir, &Options::from_args(&args).unwrap())
    }

    #[test]
    fn files_mode_lists_only_files_that_match_sorted_by_path() {
        let dir = temp_dir("files");
        write(&dir, "b.txt", b"needle\n");
        write(&dir, "a/x.txt", b"a needle here\n");
        write(&dir, "c.txt", b"nothing\n");

        let out = run(&dir, json!({"pattern": "needle"}));
        assert_eq!(out, "a/x.txt\nb.txt");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_match_is_a_successful_answer() {
        let dir = temp_dir("nomatch");
        write(&dir, "a.txt", b"hello\n");

        assert_eq!(run(&dir, json!({"pattern": "absent"})), "No matches.");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_broken_regex_reports_the_regex_error() {
        let error = Options::from_args(&json!({"pattern": "(unclosed"}))
            .err()
            .unwrap();
        assert!(error.starts_with("Invalid regex"), "{error}");
        assert!(error.contains("unclosed"), "{error}");
    }

    #[test]
    fn an_unknown_output_mode_is_refused() {
        let error = Options::from_args(&json!({"pattern": "x", "output_mode": "lines"}))
            .err()
            .unwrap();
        assert!(error.contains("Invalid output_mode"), "{error}");
    }

    #[test]
    fn gitignored_files_are_not_searched_even_without_a_repository() {
        let dir = temp_dir("gitignore");
        write(&dir, ".gitignore", b"ignored.txt\n");
        write(&dir, "ignored.txt", b"needle\n");
        write(&dir, "kept.txt", b"needle\n");

        assert_eq!(run(&dir, json!({"pattern": "needle"})), "kept.txt");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hidden_files_and_the_git_folder_are_not_searched() {
        let dir = temp_dir("hidden");
        write(&dir, ".git/config", b"needle\n");
        write(&dir, ".hidden.txt", b"needle\n");
        write(&dir, "shown.txt", b"needle\n");

        assert_eq!(run(&dir, json!({"pattern": "needle"})), "shown.txt");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn glob_filter_limits_the_files_searched() {
        let dir = temp_dir("globfilter");
        write(&dir, "src/a.rs", b"needle\n");
        write(&dir, "src/b.ts", b"needle\n");
        write(&dir, "lib/c.rs", b"needle\n");

        let by_name = run(&dir, json!({"pattern": "needle", "glob": "*.rs"}));
        assert_eq!(by_name, "lib/c.rs\nsrc/a.rs");

        let by_path = run(&dir, json!({"pattern": "needle", "glob": "src/**/*.ts"}));
        assert_eq!(by_path, "src/b.ts");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn content_mode_prints_path_line_number_and_text() {
        let dir = temp_dir("content");
        write(&dir, "a.txt", b"one\ntwo needle\nthree\nfour needle\n");

        let out = run(&dir, json!({"pattern": "needle", "output_mode": "content"}));
        assert_eq!(out, "a.txt:2: two needle\na.txt:4: four needle");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn content_mode_context_wraps_matches_and_separates_distant_groups() {
        let dir = temp_dir("context");
        write(&dir, "a.txt", b"1\n2\nneedle\n4\n5\n6\n7\nneedle\n9\n");

        let out = run(
            &dir,
            json!({"pattern": "needle", "output_mode": "content", "context": 1}),
        );
        let expected =
            "a.txt-2- 2\na.txt:3: needle\na.txt-4- 4\n--\na.txt-7- 7\na.txt:8: needle\na.txt-9- 9";
        assert_eq!(out, expected);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn count_mode_reports_matching_lines_per_file() {
        let dir = temp_dir("count");
        write(&dir, "a.txt", b"needle\nneedle\nother\n");
        write(&dir, "b.txt", b"needle\n");

        let out = run(&dir, json!({"pattern": "needle", "output_mode": "count"}));
        assert_eq!(out, "a.txt: 2\nb.txt: 1");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extra_results_are_counted_in_the_tail_line() {
        let dir = temp_dir("limit");
        for i in 0..5 {
            write(&dir, &format!("f{i}.txt"), b"needle\n");
        }

        let out = run(&dir, json!({"pattern": "needle", "max_results": 2}));
        assert_eq!(
            out,
            "f0.txt\nf1.txt\n... 3 more (narrow the pattern or raise max_results)"
        );

        write(&dir, "many.txt", "needle\n".repeat(10).as_bytes());
        let content = run(
            &dir,
            json!({"pattern": "needle", "glob": "many.txt", "output_mode": "content", "max_results": 4}),
        );
        assert_eq!(content.lines().count(), 5, "{content}");
        assert!(content.ends_with("... 6 more (narrow the pattern or raise max_results)"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn binary_files_are_skipped() {
        let dir = temp_dir("binary");
        write(&dir, "blob.bin", b"needle\0\x01\x02 more needle");
        write(&dir, "text.txt", b"needle\n");

        assert_eq!(run(&dir, json!({"pattern": "needle"})), "text.txt");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn files_over_the_size_limit_are_skipped() {
        let dir = temp_dir("big");
        let mut big = b"needle\n".to_vec();
        big.resize(MAX_FILE_BYTES as usize + 1, b'x');
        write(&dir, "big.txt", &big);
        write(&dir, "small.txt", b"needle\n");

        assert_eq!(run(&dir, json!({"pattern": "needle"})), "small.txt");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cyrillic_lines_match_and_survive_clipping() {
        let dir = temp_dir("cyrillic");
        let long = format!("привет мир {}", "ж".repeat(400));
        write(&dir, "ru.txt", format!("первая\n{long}\n").as_bytes());

        let out = run(
            &dir,
            json!({"pattern": "ПРИВЕТ", "ignore_case": true, "output_mode": "content"}),
        );
        assert!(out.starts_with("ru.txt:2: привет мир "), "{out}");
        assert!(out.ends_with('…'), "{out}");
        assert!(out.len() < 400, "строка не обрезана: {}", out.len());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ignore_case_is_off_by_default() {
        let dir = temp_dir("case");
        write(&dir, "a.txt", b"Needle\n");

        assert_eq!(run(&dir, json!({"pattern": "needle"})), "No matches.");
        assert_eq!(
            run(&dir, json!({"pattern": "needle", "ignore_case": true})),
            "a.txt"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_single_file_path_is_searched_directly() {
        let dir = temp_dir("single");
        write(&dir, "a.txt", b"needle\n");
        write(&dir, "b.txt", b"needle\n");

        let out = grep_blocking(
            &dir.join("a.txt"),
            &Options::from_args(&json!({"pattern": "needle", "output_mode": "content"})).unwrap(),
        );
        assert_eq!(out, "a.txt:1: needle");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
