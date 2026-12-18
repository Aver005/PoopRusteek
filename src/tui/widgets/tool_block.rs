//! Блок результата инструмента в переписке: статус по настоящему итогу и хвост вывода.
//! Успех команды определяет код выхода, а не то, что инструмент «отработал».

use crate::provider::ChatMessage;
use crate::tui::theme::Theme;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

/// Потолок строк результата, адресованного человеку (план `todo`).
const WHOLE_MAX_LINES: usize = 40;

/// Слева от строки тела: `   │ `.
const BODY_GUTTER: usize = 5;

thread_local! {
    /// `[ui] tool_output_lines` текущего кадра; выставляет `draw_frame`, как и набор знаков.
    static PREVIEW_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(4) };
}

pub(crate) fn set_preview_rows(rows: u16) {
    PREVIEW_ROWS.with(|cell| cell.set(usize::from(rows)));
}

pub(crate) fn preview_rows() -> usize {
    PREVIEW_ROWS.with(std::cell::Cell::get)
}

/// «1 earlier line», «3 earlier lines».
fn count_lines(count: usize, what: &str) -> String {
    let noun = if count == 1 { "line" } else { "lines" };
    format!("   \u{2026} {count} {what} {noun}")
}

/// Чем кончилась команда, если вывод это сообщает.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Exit {
    Code(i32),
    Signal,
}

/// Итог блока: упал ли он на самом деле и что показать.
#[derive(Debug, PartialEq)]
pub(super) struct Shape<'a> {
    pub failed: bool,
    pub exit: Option<Exit>,
    pub body: Vec<&'a str>,
}

fn is_shell(name: &str) -> bool {
    crate::agent::is_shell_tool(name)
}

/// Отделяет подпись `[exit code N]` от вывода, которую ставит оболочка.
fn split_exit(body: &str) -> (Vec<&str>, Option<Exit>) {
    let mut lines: Vec<&str> = body.lines().collect();
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    let exit = lines.last().and_then(|last| {
        let last = last.trim();
        if last == "[terminated by a signal]" {
            return Some(Exit::Signal);
        }
        last.strip_prefix("[exit code ")
            .and_then(|rest| rest.strip_suffix(']'))
            .and_then(|code| code.parse().ok())
            .map(Exit::Code)
    });
    if exit.is_some() {
        lines.pop();
    }
    (lines, exit)
}

pub(super) fn shape(msg: &ChatMessage) -> Shape<'_> {
    let name = msg.name.as_deref().unwrap_or("");
    let (body, exit) = if is_shell(name) {
        split_exit(msg.visible_content())
    } else {
        (msg.visible_content().lines().collect(), None)
    };
    Shape {
        failed: msg.tool_error || exit.is_some(),
        exit,
        body,
    }
}

fn exit_label(exit: Option<Exit>) -> Option<String> {
    match exit? {
        Exit::Code(code) => Some(format!("exit {code}")),
        Exit::Signal => Some("killed".to_string()),
    }
}

/// Имя инструмента для человека: `mcp__playwright__browser_click` → `playwright · browser click`.
/// Подпись суб-агента (`агент › имя`) сохраняется.
pub(crate) fn tool_title(name: &str) -> String {
    use crate::agent::sub_agent::LABEL_SEPARATOR;
    if let Some((label, inner)) = name.rsplit_once(LABEL_SEPARATOR) {
        return format!("{label}{LABEL_SEPARATOR}{}", tool_title(inner));
    }
    let Some(rest) = name.strip_prefix(crate::mcp::MCP_TOOL_PREFIX) else {
        return name.to_string();
    };
    match rest.split_once("__") {
        Some((server, tool)) => format!("{server} \u{00B7} {}", tool.replace('_', " ")),
        None => rest.replace('_', " "),
    }
}

/// Сколько строк в выводе — для свёрнутого блока.
fn lines_label(count: usize) -> String {
    match count {
        0 => "no output".to_string(),
        1 => "1 line".to_string(),
        n => format!("{n} lines"),
    }
}

/// `time` — подпись времени, когда лента решила её показать. Каждая строка тела —
/// один ряд шириной `width`: минифицированный JS иначе разворачивался в десятки рядов.
pub(super) fn tool_lines(
    msg: &ChatMessage,
    theme: &Theme,
    time: Option<&str>,
    width: u16,
) -> Vec<Line<'static>> {
    let glyph = crate::tui::glyphs::get();
    let name = msg.name.as_deref().unwrap_or("unknown");
    let view = shape(msg);
    let status_color = if view.failed {
        theme.error
    } else {
        theme.success
    };
    let bg = theme.bg;
    let shell = is_shell(name);
    let summary = msg.call_summary.as_deref().unwrap_or("");
    let body = &view.body;
    let empty = body.iter().all(|l| l.trim().is_empty());
    let preview = preview_rows();
    // Удачный вызов не оболочки сворачивается в строку: его вывод читает модель, а не человек.
    let folded = !msg.whole_result && ((!view.failed && !shell) || preview == 0);

    let title = if shell && !summary.is_empty() {
        "$".to_string()
    } else {
        tool_title(name)
    };
    let mut head = vec![
        Span::styled(
            format!(" {} ", glyph.outcome(view.failed)),
            Style::default()
                .fg(status_color)
                .bg(bg)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            title,
            Style::default()
                .fg(theme.accent)
                .bg(bg)
                .add_modifier(Modifier::BOLD),
        ),
    ];
    if !summary.is_empty() {
        head.push(Span::styled(
            format!(" {summary}"),
            Style::default().fg(theme.fg).bg(bg),
        ));
    }
    if let Some(label) = exit_label(view.exit) {
        head.push(Span::styled(
            format!("  {label}"),
            Style::default().fg(theme.error).bg(bg),
        ));
    } else if msg.tool_error {
        head.push(Span::styled(
            " failed",
            Style::default().fg(theme.error).bg(bg),
        ));
    }
    let mut info = Vec::new();
    if folded {
        let count = msg.content.lines().filter(|l| !l.trim().is_empty()).count();
        info.push(lines_label(count));
    } else if empty {
        info.push(lines_label(0));
    }
    info.extend(time.map(str::to_string));
    if !info.is_empty() {
        head.push(Span::styled(
            format!("  {}", info.join("  ")),
            Style::default().fg(theme.text_dim).bg(bg),
        ));
    }
    let mut lines = vec![Line::from(head)];
    if folded || empty {
        return lines;
    }

    let total = body.len();
    let shown = if msg.whole_result {
        total.min(WHOLE_MAX_LINES)
    } else {
        total.min(preview)
    };
    let room = usize::from(width).saturating_sub(BODY_GUTTER).max(1);
    let text_color = if view.failed {
        theme.error
    } else {
        theme.text_soft
    };
    // Команды показывают конец вывода, остальные инструменты — начало.
    let (skipped_before, window) = if shell {
        (total - shown, &body[total - shown..])
    } else {
        (0, &body[..shown])
    };
    if skipped_before > 0 {
        lines.push(dim_line(count_lines(skipped_before, "earlier"), theme));
    }
    for text in window {
        let clipped = crate::tui::render::util::truncate(&text.replace('\t', "    "), room);
        lines.push(Line::from(vec![
            Span::styled("   \u{2502} ", Style::default().fg(theme.text_dim).bg(bg)),
            Span::styled(clipped, Style::default().fg(text_color).bg(bg)),
        ]));
    }
    if !shell && total > shown {
        lines.push(dim_line(count_lines(total - shown, "more"), theme));
    }
    lines
}

fn dim_line(text: String, theme: &Theme) -> Line<'static> {
    Line::from(Span::styled(
        text,
        Style::default().fg(theme.text_dim).bg(theme.bg),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str, content: &str, error: bool) -> ChatMessage {
        ChatMessage::tool_with_display("id", name, content, content, error)
    }

    fn text(lines: &[Line<'_>]) -> String {
        lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Сообщение так, как его собирает рабочий код: `is_error` и лента из `result_display`.
    fn real(name: &str, content: &str, error: bool) -> ChatMessage {
        let display = crate::agent::result_display(name, content, false);
        ChatMessage::tool_with_display("id", name, content, &display, error)
    }

    /// Длинный вывод упавшего теста: итог и код выхода стоят далеко за первыми 200 байтами.
    fn failing_cargo_output() -> String {
        let mut out = String::from("running 40 tests\n");
        for n in 0..40 {
            out.push_str(&format!("test module::case_{n} ... ok\n"));
        }
        out.push_str("test module::broken ... FAILED\n");
        out.push_str("test result: FAILED. 40 passed; 1 failed\n[exit code 101]");
        out
    }

    #[test]
    fn a_real_failing_command_shows_its_tail_and_exit_code() {
        let output = failing_cargo_output();
        assert!(output.len() > 1_000, "the marker is far beyond 200 bytes");
        let msg = real("bash", &output, true);
        let view = shape(&msg);
        assert_eq!(view.exit, Some(Exit::Code(101)));
        assert!(view.failed);
        let rendered = text(&tool_lines(&msg, &Theme::default(), None, 120));
        assert!(rendered.contains("exit 101"), "{rendered}");
        assert!(rendered.contains("40 passed; 1 failed"), "{rendered}");
        assert!(rendered.contains("earlier lines"), "{rendered}");
        assert!(
            !rendered.contains("case_0 "),
            "the head is not shown: {rendered}"
        );
    }

    #[test]
    fn a_successful_long_command_counts_lines_of_the_command() {
        let output = (0..50)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let msg = real("bash", &output, false);
        let rendered = text(&tool_lines(&msg, &Theme::default(), None, 120));
        assert!(rendered.contains("line 49"), "{rendered}");
        assert!(
            rendered.contains("46 earlier lines"),
            "whole output counted: {rendered}"
        );
    }

    #[test]
    fn a_failed_non_shell_tool_still_shows_the_head() {
        let output = (0..60)
            .map(|n| format!("problem {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let msg = ChatMessage::tool_with_display("id", "edit", &output, &output, true);
        let rendered = text(&tool_lines(&msg, &Theme::default(), None, 120));
        assert!(rendered.contains("problem 0"), "{rendered}");
        assert!(!rendered.contains("problem 59"), "{rendered}");
    }

    #[test]
    fn a_command_with_a_non_zero_exit_is_not_green() {
        let msg = tool(
            "bash",
            "running 3 tests\ntest a ... ok\ntest b ... FAILED\ntest result: FAILED. 2 passed; 1 failed\n[exit code 101]",
            false,
        );
        let view = shape(&msg);
        assert!(view.failed);
        assert_eq!(view.exit, Some(Exit::Code(101)));
        let theme = Theme::default();
        let lines = tool_lines(&msg, &theme, None, 120);
        let head = &lines[0];
        assert_eq!(head.spans[0].style.fg, Some(theme.error), "the mark is red");
        let rendered = text(&lines);
        assert!(rendered.contains("exit 101"), "{rendered}");
        assert!(
            rendered.contains("2 passed; 1 failed"),
            "the summary is visible: {rendered}"
        );
    }

    #[test]
    fn a_clean_exit_stays_green_and_shows_the_tail() {
        let msg = tool("bash", "one\ntwo\nthree\nfour\nfive", false);
        let view = shape(&msg);
        assert!(!view.failed);
        let theme = Theme::default();
        let lines = tool_lines(&msg, &theme, None, 120);
        assert_eq!(lines[0].spans[0].style.fg, Some(theme.success));
        let rendered = text(&lines);
        assert!(
            rendered.contains("five") && rendered.contains("three"),
            "{rendered}"
        );
        assert!(!rendered.contains("one"), "the head is cut: {rendered}");
        assert!(rendered.contains("1 earlier line"), "{rendered}");
    }

    #[test]
    fn a_successful_non_shell_tool_folds_to_a_line_count() {
        let mut msg = tool("read_file", "a\nb\nc\nd\ne", false);
        msg.call_summary = Some("src/main.rs".to_string());
        let lines = tool_lines(&msg, &Theme::default(), Some("13:05:12"), 120);
        assert_eq!(lines.len(), 1, "only the header");
        let rendered = text(&lines);
        assert!(rendered.contains("read_file src/main.rs"), "{rendered}");
        assert!(rendered.contains("5 lines  13:05:12"), "{rendered}");
    }

    /// Результат, адресованный человеку (план), показывается и после успеха.
    #[test]
    fn a_whole_result_keeps_its_body() {
        let mut msg = tool("todo", "1. read\n2. edit\n3. test\n4. ship", false);
        msg.whole_result = true;
        let rendered = text(&tool_lines(&msg, &Theme::default(), None, 120));
        assert!(rendered.contains("4. ship"), "{rendered}");
    }

    #[test]
    fn a_shell_header_shows_the_command() {
        let mut msg = tool("bash", "ok", false);
        msg.call_summary = Some("cargo test".to_string());
        let rendered = text(&tool_lines(&msg, &Theme::default(), None, 120));
        assert!(rendered.starts_with(" \u{2713} $ cargo test"), "{rendered}");
    }

    /// Строка минифицированного JS — один ряд с многоточием, а не десятки рядов переноса.
    #[test]
    fn a_long_line_is_clipped_to_one_row_and_the_body_to_the_setting() {
        let minified = "x".repeat(3_000);
        let output =
            format!("{minified}\n{minified}\n{minified}\n{minified}\n{minified}\n[exit code 1]");
        let msg = tool("bash", &output, true);
        let lines = tool_lines(&msg, &Theme::default(), None, 80);
        let body: Vec<String> = lines[1..]
            .iter()
            .map(|l| text(std::slice::from_ref(l)))
            .collect();
        assert_eq!(
            body.len(),
            1 + preview_rows(),
            "one 'earlier' line and the preview: {body:?}"
        );
        assert!(
            body.iter()
                .all(|row| unicode_width::UnicodeWidthStr::width(row.as_str()) <= 80)
        );
        assert!(body[1].ends_with('\u{2026}'));

        set_preview_rows(0);
        let folded = tool_lines(&msg, &Theme::default(), None, 80);
        set_preview_rows(4);
        assert_eq!(folded.len(), 1, "0 shows only the header");
    }

    #[test]
    fn mcp_names_read_as_server_and_action() {
        assert_eq!(
            tool_title("mcp__playwright__browser_network_request"),
            "playwright \u{00B7} browser network request"
        );
        let sep = crate::agent::sub_agent::LABEL_SEPARATOR;
        assert_eq!(
            tool_title(&format!("explorer{sep}mcp__gh__get_issue")),
            format!("explorer{sep}gh \u{00B7} get issue")
        );
        assert_eq!(tool_title("read_file"), "read_file");
    }

    #[test]
    fn a_signal_is_a_failure_too() {
        let msg = tool("bash", "partial\n[terminated by a signal]", false);
        assert_eq!(shape(&msg).exit, Some(Exit::Signal));
        assert!(shape(&msg).failed);
    }

    #[test]
    fn a_footer_inside_the_output_is_not_mistaken_for_an_exit() {
        let msg = tool("bash", "[exit code 7]\nand then it went on fine", false);
        let view = shape(&msg);
        assert!(!view.failed, "only the last line counts");
    }
}
