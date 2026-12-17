//! Окно подтверждения инструмента. Человек разрешает то, что видит, поэтому
//! аргументы переносятся по ширине и окно растёт под них, а не режет хвост.
//! Размеры считает [`viewport`]: его зовут и отрисовка, и клавиши прокрутки.

use super::popup::{center_popup, draw_popup, modal_block, separator_line};
use super::util::highlight_json;
use crate::app::view_state::Grant;
use crate::tui::theme::Theme;
use crate::tui::wrap::{wrap_spans, wrap_words};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

/// Самое широкое окно: дальше строки трудно читать.
const MAX_POPUP_W: u16 = 120;
/// Ширина, на которой считаем, пока терминал ещё не сообщил размер.
const FALLBACK_COLS: u16 = 80;
const FALLBACK_ROWS: u16 = 24;
/// Рамка (2) + строка инструмента + пустая + «Arguments» + два разделителя + клавиши.
const FIXED_ROWS: usize = 8;
/// Отступ с чертой слева от аргументов и запас справа.
const BODY_INSET: usize = 6;
const ARGS_GUTTER: &str = "  \u{2502} ";

/// Ширина «  1  ◉ » перед подписью варианта: продолжения переносятся под неё.
fn option_lead_width() -> usize {
    5 + unicode_width::UnicodeWidthStr::width(crate::tui::glyphs::get().radio_on) + 1
}

/// Что нужно знать о запросе, чтобы посчитать окно.
pub(crate) struct ApprovalShape<'a> {
    pub arguments: &'a str,
    pub tool_name: &'a str,
    pub has_origin: bool,
    pub scope: Option<&'a crate::whitelist::Scope>,
}

/// Размеры окна и окна прокрутки аргументов.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ApprovalViewport {
    pub popup_w: u16,
    pub popup_h: u16,
    pub body_w: usize,
    /// Сколько строк аргументов видно сразу.
    pub shown_rows: usize,
    /// Сколько строк у аргументов после переноса.
    pub total_rows: usize,
}

impl ApprovalViewport {
    /// Дальше этой строки прокручивать нечего.
    pub(crate) fn max_scroll(&self) -> usize {
        self.total_rows.saturating_sub(self.shown_rows)
    }
}

/// Строки подписей вариантов разрешения после переноса.
fn grant_rows(shape: &ApprovalShape<'_>, body_w: usize) -> Vec<String> {
    let mut rows = Vec::new();
    for option in Grant::all(shape.scope.is_some()) {
        let label = option.label(shape.tool_name, shape.scope);
        rows.extend(wrap_words(&label, option_text_width(body_w)));
    }
    rows
}

fn option_text_width(body_w: usize) -> usize {
    (body_w + BODY_INSET)
        .saturating_sub(option_lead_width() + 1)
        .max(8)
}

/// Аргументы, разбитые по ширине тела окна, с подсветкой.
fn wrapped_arguments(arguments: &str, body_w: usize, theme: &Theme) -> Vec<Line<'static>> {
    let mut rows = Vec::new();
    for line in highlight_json(arguments, theme) {
        let indent = line.spans.first().map_or(0, |span| {
            span.content.chars().take_while(|c| *c == ' ').count()
        });
        for row in wrap_spans(&line.spans, body_w, indent + 2) {
            rows.push(Line::from(row));
        }
    }
    if rows.is_empty() {
        rows.push(Line::from(Span::styled(
            "(no arguments)",
            Style::default().fg(theme.text_dim),
        )));
    }
    rows
}

/// Размеры окна для терминала `cols`×`rows`. Нулевой размер означает «ещё не знаем».
pub(crate) fn viewport(cols: u16, rows: u16, shape: &ApprovalShape<'_>) -> ApprovalViewport {
    let cols = if cols == 0 { FALLBACK_COLS } else { cols };
    let rows = if rows == 0 { FALLBACK_ROWS } else { rows };
    let popup_w = if cols <= 44 {
        cols
    } else {
        (cols - 4).min(MAX_POPUP_W)
    };
    let body_w = (popup_w as usize).saturating_sub(BODY_INSET + 2).max(8);
    let total_rows = wrapped_arguments(shape.arguments, body_w, &Theme::default_dark()).len();
    let chrome = FIXED_ROWS + usize::from(shape.has_origin) + grant_rows(shape, body_w).len();
    let max_popup_h = (rows as usize).saturating_sub(2).max(chrome + 2);
    let room = max_popup_h.saturating_sub(chrome);
    let shown_rows = if total_rows <= room {
        total_rows
    } else {
        // Одну строку отдаём под индикатор прокрутки.
        room.saturating_sub(1).max(1)
    };
    let indicator = usize::from(total_rows > shown_rows);
    ApprovalViewport {
        popup_w,
        popup_h: (chrome + shown_rows + indicator).min(max_popup_h) as u16,
        body_w,
        shown_rows,
        total_rows,
    }
}

/// Команды, после которых стоит остановиться и перечитать вызов.
const DANGER_COMMANDS: [&str; 14] = [
    "rm",
    "rmdir",
    "del",
    "erase",
    "rd",
    "remove-item",
    "mkfs",
    "dd",
    "sudo",
    "shutdown",
    "reboot",
    "format",
    "kill",
    "taskkill",
];
/// Флаги, которые делают вызов необратимым или грубым.
const DANGER_FLAGS: [&str; 8] = [
    "--force",
    "-force",
    "-rf",
    "-fr",
    "--hard",
    "--no-preserve-root",
    "-recurse",
    "--delete",
];

/// Слово из команды опасное: сама команда (без пути и знаков вокруг) или флаг.
fn is_danger_token(token: &str) -> bool {
    let word = token.trim_matches(|c: char| {
        c.is_whitespace() || matches!(c, ';' | '&' | '|' | '(' | ')' | '"' | '\'' | '`')
    });
    let name = word
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(word)
        .to_lowercase();
    let name = name.trim_end_matches(".exe");
    DANGER_COMMANDS.contains(&name) || DANGER_FLAGS.contains(&name)
}

/// Опасные слова вызова: команда или флаг, после которых стоит перечитать аргументы.
fn danger_words(arguments: &str) -> Vec<String> {
    let text = match serde_json::from_str::<serde_json::Value>(arguments) {
        Ok(value) if value.is_object() => crate::agent::tool_call_summary(&value),
        _ => arguments.to_string(),
    };
    let mut found: Vec<String> = Vec::new();
    for token in text.split_whitespace().filter(|t| is_danger_token(t)) {
        let word = token.trim_matches(|c: char| !c.is_alphanumeric() && c != '-');
        if !found.iter().any(|f| f == word) {
            found.push(word.to_string());
        }
    }
    found
}

/// Заголовок окна: вопрос, а не дубль аргументов; кто спрашивает — в теле.
fn title_line(tool_name: &str, popup_w: usize, theme: &Theme) -> Line<'static> {
    let warn = Style::default()
        .fg(theme.warning)
        .add_modifier(Modifier::BOLD);
    let head = format!(" {} Allow {tool_name}? ", crate::tui::glyphs::get().warn);
    let room = popup_w.saturating_sub(4).max(8);
    Line::from(Span::styled(super::util::truncate(&head, room), warn))
}

/// Состояние окна одним аргументом.
pub(super) struct ToolApprovalView<'a> {
    pub tool_name: &'a str,
    pub arguments: &'a str,
    pub origin: Option<&'a str>,
    pub scroll_offset: usize,
    pub grant: Grant,
    pub scope: Option<&'a crate::whitelist::Scope>,
}

pub(super) fn render_tool_approval(
    frame: &mut Frame,
    area: Rect,
    view: ToolApprovalView<'_>,
    theme: &Theme,
) {
    let ToolApprovalView {
        tool_name,
        arguments,
        origin,
        scroll_offset,
        grant,
        scope,
    } = view;
    let shape = ApprovalShape {
        arguments,
        tool_name,
        has_origin: origin.is_some(),
        scope,
    };
    let vp = viewport(area.width, area.height, &shape);
    let popup_area = center_popup(
        area,
        vp.popup_w.min(area.width),
        vp.popup_h.min(area.height),
    );
    let block = modal_block(
        title_line(tool_name, vp.popup_w as usize, theme),
        theme.warning,
        theme,
    );
    let inner = block.inner(popup_area);
    let inner_w = inner.width as usize;

    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(Line::from(vec![
        Span::styled(
            format!("  {} ", crate::tui::glyphs::get().tool),
            Style::default().fg(theme.warning),
        ),
        Span::styled("Tool:", Style::default().fg(theme.text_dim)),
        Span::styled(" ", Style::default().fg(theme.fg)),
        Span::styled(
            tool_name.to_string(),
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        ),
    ]));
    let danger = danger_words(arguments);
    if !danger.is_empty() {
        let tool_row = lines.last_mut().expect("the tool row was just pushed");
        tool_row.spans.push(Span::styled(
            format!(
                "   {} risky: {}",
                crate::tui::glyphs::get().warn,
                danger.join(" ")
            ),
            Style::default()
                .fg(theme.error)
                .add_modifier(Modifier::BOLD),
        ));
    }
    // Кто спрашивает — своей строкой, вне аргументов: подпись из текста модели
    // не должна рисовать в окне поддельные аргументы.
    if let Some(origin) = origin {
        lines.push(Line::from(vec![
            Span::styled("    From: ", Style::default().fg(theme.text_dim)),
            Span::styled(origin.to_string(), Style::default().fg(theme.warning)),
        ]));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "  Arguments:",
        Style::default().fg(theme.text_dim),
    )));

    let rows = wrapped_arguments(arguments, vp.body_w, theme);
    let start = scroll_offset.min(vp.max_scroll());
    let end = (start + vp.shown_rows).min(rows.len());
    for row in &rows[start..end] {
        let mut spans = vec![Span::styled(
            ARGS_GUTTER,
            Style::default().fg(theme.text_dim),
        )];
        spans.extend(row.spans.iter().cloned());
        lines.push(Line::from(spans));
    }
    if vp.total_rows > vp.shown_rows {
        let hidden = vp.total_rows - vp.shown_rows;
        lines.push(Line::from(Span::styled(
            format!(
                "  \u{2191}\u{2193} rows {}-{} of {} ({hidden} more)",
                start + 1,
                end,
                vp.total_rows
            ),
            Style::default().fg(theme.text_dim),
        )));
    }

    lines.push(separator_line(inner_w, theme));
    // Все варианты списком, а не только текущий: человек, видящий одну
    // строку «just this once», не знает, что там есть что-то ещё.
    let options = Grant::all(scope.is_some());
    for (number, option) in options.iter().enumerate() {
        lines.extend(option_lines(
            number + 1,
            *option,
            *option == grant,
            &option.label(tool_name, scope),
            inner_w,
            theme,
        ));
    }
    lines.push(separator_line(inner_w, theme));
    lines.push(key_hints(
        options.len(),
        vp.total_rows > vp.shown_rows,
        theme,
    ));

    draw_popup(frame, popup_area, inner, block, lines, theme);
}

/// Вариант разрешения: номер, радио, подпись; выбранный — строкой выделения во всю ширину.
fn option_lines(
    number: usize,
    option: Grant,
    current: bool,
    label: &str,
    inner_w: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let color = match (current, option) {
        (false, _) => theme.text_soft,
        (true, Grant::Tool) => theme.warning,
        (true, Grant::Bypass) => theme.error,
        (true, _) => theme.success,
    };
    let bg = if current {
        theme.selection
    } else {
        theme.panel
    };
    let text = Style::default().fg(color).bg(bg);
    let text = if current {
        text.add_modifier(Modifier::BOLD)
    } else {
        text
    };
    let glyphs = crate::tui::glyphs::get();
    let radio = if current {
        glyphs.radio_on
    } else {
        glyphs.radio_off
    };
    let lead_w = option_lead_width();
    let mut out = Vec::new();
    for (index, part) in wrap_words(label, option_text_width(inner_w.saturating_sub(BODY_INSET)))
        .into_iter()
        .enumerate()
    {
        let mut spans = if index == 0 {
            vec![
                Span::styled("  ", Style::default().bg(bg)),
                Span::styled(
                    number.to_string(),
                    Style::default()
                        .fg(if current {
                            theme.accent
                        } else {
                            theme.text_dim
                        })
                        .bg(bg)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!("  {radio} "), text),
            ]
        } else {
            vec![Span::styled(" ".repeat(lead_w), Style::default().bg(bg))]
        };
        let used = lead_w + unicode_width::UnicodeWidthStr::width(part.as_str());
        spans.push(Span::styled(part, text));
        spans.push(Span::styled(
            " ".repeat(inner_w.saturating_sub(used)),
            Style::default().bg(bg),
        ));
        out.push(Line::from(spans));
    }
    out
}

/// Подсказка клавиш: клавиша выделена, пояснение приглушено.
fn key_hints(options: usize, scrollable: bool, theme: &Theme) -> Line<'static> {
    let key = |text: String, color| {
        Span::styled(
            text,
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        )
    };
    let hint = |text: &'static str| Span::styled(text, Style::default().fg(theme.text_dim));
    let mut spans = vec![
        Span::raw("  "),
        key("Enter".into(), theme.success),
        hint(" allow   "),
        key("Esc".into(), theme.error),
        hint(" deny   "),
        key(format!("1-{options}"), theme.accent),
        hint("/"),
        key("Tab".into(), theme.accent),
        hint(" choose   "),
        key("B".into(), theme.error),
        hint(" bypass"),
    ];
    if scrollable {
        spans.push(hint("   "));
        spans.push(key("\u{2191}\u{2193}".into(), theme.accent_soft));
        spans.push(hint(" scroll"));
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_width::UnicodeWidthStr;

    fn shape(arguments: &str) -> ApprovalShape<'_> {
        ApprovalShape {
            arguments,
            tool_name: "bash",
            has_origin: false,
            scope: None,
        }
    }

    const LONG_COMMAND: &str = "command: cargo test --bin pooprusteek items::range -- --nocapture && git diff --stat && echo the-tail-must-be-visible";

    #[test]
    fn a_long_command_is_wrapped_not_cut() {
        let vp = viewport(80, 24, &shape(LONG_COMMAND));
        assert!(vp.total_rows > 1, "{vp:?}");
        let rows = wrapped_arguments(LONG_COMMAND, vp.body_w, &Theme::default_dark());
        let text: String = rows
            .iter()
            .flat_map(|row| row.spans.iter().map(|s| s.content.as_ref()))
            .collect();
        assert!(text.contains("the-tail-must-be-visible"), "{text}");
        for row in &rows {
            let width: usize = row
                .spans
                .iter()
                .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
                .sum();
            assert!(
                width <= vp.body_w,
                "row of {width} cells, body {}",
                vp.body_w
            );
        }
    }

    #[test]
    fn dangerous_words_are_recognised_without_false_alarms() {
        for token in [
            "rm",
            "-rf",
            "--force",
            "sudo",
            "/bin/rm",
            "Remove-Item",
            "rm;",
            "\"dd\"",
            "RM.EXE",
        ] {
            assert!(is_danger_token(token), "{token}");
        }
        for token in [
            "cargo", "test", "--bin", "form", "remote", "-f", "firm", "--forced",
        ] {
            assert!(!is_danger_token(token), "{token}");
        }
    }

    #[test]
    fn the_title_is_a_question_not_a_copy_of_the_arguments() {
        let theme = Theme::default_dark();
        let title = title_line("bash", 60, &theme);
        let text: String = title.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(text.contains("Allow bash?"), "{text}");
        assert!(!text.contains("Tool call"), "{text}");
    }

    #[test]
    fn a_narrow_window_never_cuts_the_question_in_half() {
        let theme = Theme::default_dark();
        let title = title_line("some_long_mcp_tool_name", 44, &theme);
        let text: String = title.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(UnicodeWidthStr::width(text.as_str()) <= 40, "{text}");
        assert!(text.contains('?'), "the question mark survives: {text}");
    }

    #[test]
    fn dangerous_words_are_named_once_and_secrets_are_not_echoed() {
        let arguments = "{\"command\": \"rm -rf node_modules && rm -rf dist --token s3cr3t\"}";
        let words = danger_words(arguments);
        assert_eq!(words, vec!["rm".to_string(), "-rf".to_string()]);
        assert!(danger_words("{\"command\": \"cargo test\"}").is_empty());
    }

    #[test]
    fn the_window_grows_to_fit_the_command_when_there_is_room() {
        let vp = viewport(120, 40, &shape(LONG_COMMAND));
        assert_eq!(vp.shown_rows, vp.total_rows);
        assert_eq!(vp.max_scroll(), 0);
    }

    #[test]
    fn the_window_fits_the_screen_and_scrolls_the_rest() {
        let huge = "command: ".to_string() + &"x".repeat(5_000);
        for (cols, rows) in [(60u16, 20u16), (80, 24), (120, 40)] {
            let vp = viewport(cols, rows, &shape(&huge));
            assert!(vp.popup_h <= rows, "{cols}x{rows}: {vp:?}");
            assert!(vp.popup_w <= cols, "{cols}x{rows}: {vp:?}");
            assert!(vp.max_scroll() > 0, "{cols}x{rows}: {vp:?}");
        }
    }

    #[test]
    fn unknown_terminal_size_falls_back_instead_of_collapsing() {
        let vp = viewport(0, 0, &shape(LONG_COMMAND));
        assert!(vp.popup_w >= 40 && vp.popup_h > 6, "{vp:?}");
    }
}
