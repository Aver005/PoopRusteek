//! Правая панель чата: всегда одной ширины ([`SIDEBAR_WIDTH`]), на всю высоту
//! между шапкой и подвалом. Секции: «Now» (работа, постоянной высоты), «Context»
//! (окно, GOAL, ошибки), «Accounts» (кто отвечает, лимиты, модели), «Tools» (MCP,
//! скиллы), «Turn» (шаги и правленые файлы хода, внизу: растёт, ничего не сдвигая).

use super::accounts::{gauge_bar, gauge_cells, mark_glyph, tone_color};
use super::dock::{self, DockModel};
use super::footer::goal_label;
use super::util::{provider_label, split_line, truncate};
use crate::app::AppState;
use crate::config::Config;
use crate::tui::glyphs;
use crate::tui::theme::Theme;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};

/// Отступ содержимого от разделителя и от правого края окна.
const PAD: u16 = 1;
/// Клеток в шкале лимита аккаунта.
const LIMIT_CELLS: usize = 8;
/// Строк под заголовком «Now» — всегда столько, есть работа или нет.
const NOW_ROWS: usize = 5;
/// Из них — под суб-агентов, очередь и фон.
const EXTRA_ROWS: usize = 2;
/// Файлов хода, перечисленных поимённо.
const SHOWN_FILES: usize = 6;
/// Сколько MCP-серверов перечисляем поимённо.
const SHOWN_SERVERS: usize = 6;
/// Место под « 100%» справа от шкалы контекста.
const PERCENT_COLS: usize = 5;
/// Сколько символов текста ошибки берём до урезания по клеткам.
const ERROR_PREVIEW_CHARS: usize = 200;

/// Строки панели для ширины `width` (без отступа).
pub(super) fn panel_lines(
    state: &AppState,
    config: &Config,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let sections = [
        now_section(state, width, theme),
        context_section(state, config, width, theme),
        accounts_section(state, config, width, theme),
        tools_section(state, config, width, theme),
        turn_section(state, width, theme),
    ];
    let mut lines = Vec::new();
    for (title, body) in sections.into_iter().flatten() {
        if !lines.is_empty() {
            lines.push(Line::default());
        }
        lines.push(Line::from(Span::styled(
            title,
            Style::default()
                .fg(theme.text_soft)
                .add_modifier(Modifier::BOLD),
        )));
        lines.extend(body);
    }
    lines
}

pub(super) fn render_panel(
    frame: &mut Frame,
    area: Rect,
    state: &AppState,
    config: &Config,
    theme: &Theme,
) {
    if area.width <= 2 * PAD || area.height == 0 {
        return;
    }
    // Фон темы, а не `Clear`: тот красит клетки цветом терминала, и панель чернела.
    frame.render_widget(Block::default().style(Style::default().bg(theme.bg)), area);
    // Разделитель — в колонке слева от панели: раскладка оставляет её пустой.
    if let Some(sep_x) = area.x.checked_sub(1) {
        let sep = Style::default().fg(theme.border).bg(theme.bg);
        let column: Vec<Line> = (0..area.height)
            .map(|_| Line::from(Span::styled("\u{2502}", sep)))
            .collect();
        frame.render_widget(
            Paragraph::new(column),
            Rect::new(sep_x, area.y, 1, area.height),
        );
    }
    let inner = Rect::new(area.x + PAD, area.y, area.width - 2 * PAD, area.height);
    let lines = panel_lines(state, config, usize::from(inner.width), theme);
    frame.render_widget(
        Paragraph::new(lines).style(Style::default().bg(theme.bg)),
        inner,
    );
}

type Section = Option<(&'static str, Vec<Line<'static>>)>;

fn dim(theme: &Theme) -> Style {
    Style::default().fg(theme.text_dim)
}

/// Что делается сейчас. Высота постоянная ([`NOW_ROWS`]): строки появляются и
/// пропадают каждый шаг, и без этого всё ниже прыгало.
fn now_section(state: &AppState, width: usize, theme: &Theme) -> Section {
    let model: DockModel = dock::model(state);
    let generation = &state.focused().generation;
    let blank = || Line::default();
    let mut rows: Vec<Line<'static>> = Vec::with_capacity(NOW_ROWS);

    // 1–2: действие и часы, под ним суть вызова.
    match &model.main {
        Some(main) => {
            let (name, summary) = dock::tool_text(&main.tool);
            rows.push(split_line(
                vec![
                    Span::styled(
                        format!("{} ", glyphs::get().spin(main.tick)),
                        Style::default().fg(theme.warning),
                    ),
                    Span::styled(name, Style::default().fg(theme.fg)),
                ],
                vec![Span::styled(dock::clock(main.elapsed_secs), dim(theme))],
                width,
            ));
            rows.push(if summary.is_empty() {
                blank()
            } else {
                Line::from(Span::styled(
                    format!("  {}", truncate(&summary, width.saturating_sub(2))),
                    Style::default().fg(theme.text_soft),
                ))
            });
        }
        None => {
            rows.push(Line::from(Span::styled("idle", dim(theme))));
            rows.push(blank());
        }
    }

    // 3–4: суб-агенты, ждущие сообщения, фон — сколько влезет в две строки.
    let mut extra = extra_rows(state, &model, width, theme);
    if extra.len() > EXTRA_ROWS {
        let hidden = extra.len() - (EXTRA_ROWS - 1);
        extra.truncate(EXTRA_ROWS - 1);
        extra.push(Line::from(Span::styled(
            format!("  +{hidden} more"),
            dim(theme),
        )));
    }
    extra.resize_with(EXTRA_ROWS, blank);
    rows.extend(extra);

    // 5: скорость — всегда в последней строке; без хода — итог прошлого.
    rows.push(match &model.main {
        Some(main) if main.tokens > 0 => {
            let mut speed = format!("  {} tok", dock::compact_count(main.tokens));
            if main.tokens_per_sec > 0 {
                speed.push_str(&format!(" \u{00B7} {} t/s", main.tokens_per_sec));
            }
            Line::from(Span::styled(speed, dim(theme)))
        }
        None if generation.last_tokens > 0 => Line::from(Span::styled(
            format!(
                "  last {} tok \u{00B7} {:.1}s",
                dock::compact_count(generation.last_tokens),
                generation.last_duration_secs
            ),
            dim(theme),
        )),
        _ => blank(),
    });
    Some(("Now", rows))
}

/// Всё, что идёт рядом с ходом: вклинившиеся сообщения, очередь, суб-агенты, фон.
fn extra_rows(
    state: &AppState,
    model: &DockModel,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let mut rows = Vec::new();
    if let Some((count, next)) = &model.steer {
        rows.push(split_line(
            vec![
                Span::styled(
                    format!("next step {count} \u{00B7} "),
                    Style::default().fg(theme.accent),
                ),
                Span::styled(next.clone(), dim(theme)),
            ],
            Vec::new(),
            width,
        ));
    }
    if let Some((count, next, paused)) = &model.queue {
        let lead = if *paused {
            format!("queue {count} paused \u{00B7} ")
        } else {
            format!("queue {count} \u{00B7} ")
        };
        rows.push(split_line(
            vec![
                Span::styled(lead, Style::default().fg(theme.accent)),
                Span::styled(next.clone(), dim(theme)),
            ],
            Vec::new(),
            width,
        ));
    }
    for child in &model.children {
        rows.push(split_line(
            vec![
                Span::styled("\u{251C} ", Style::default().fg(theme.border)),
                Span::styled(child.label.clone(), Style::default().fg(theme.text_soft)),
            ],
            vec![Span::styled(
                dock::clock(child.tool_secs.unwrap_or(child.elapsed_secs)),
                dim(theme),
            )],
            width,
        ));
    }
    if model.hidden_agents > 0 {
        rows.push(Line::from(Span::styled(
            format!("\u{2514} +{} more agents", model.hidden_agents),
            dim(theme),
        )));
    }
    let mut background = Vec::new();
    if state.background.total > 0 {
        background.push(format!("bg {}", state.background.total));
    }
    if state.timers_pending > 0 {
        background.push(format!("timers {}", state.timers_pending));
    }
    if !background.is_empty() {
        rows.push(Line::from(Span::styled(
            background.join(" \u{00B7} "),
            dim(theme),
        )));
    }
    rows
}

/// Окно контекста, GOAL и ошибки. Шкала — до правого края, процент — в постоянных
/// четырёх знаках: при 1% и 100% шкала одной длины.
fn context_section(state: &AppState, config: &Config, width: usize, theme: &Theme) -> Section {
    let mut body = Vec::new();
    let budget = crate::context::spec::budget_from_config(config, state.provider_context_window);
    match budget.snapshot(state.focused().context_used) {
        Some(snapshot) => {
            let pct = f32::from(snapshot.percent_used());
            let cells = width.saturating_sub(PERCENT_COLS).max(1);
            let mut spans = gauge_bar(pct, cells, glyphs::get().gauge_full, theme.accent, theme);
            spans.push(Span::styled(
                format!(" {:>3}%", snapshot.percent_used()),
                dim(theme),
            ));
            body.push(Line::from(spans));
            body.push(Line::from(Span::styled(
                format!(
                    "{}k / {}k tok",
                    snapshot.used.div_ceil(1_000),
                    snapshot.usable.div_ceil(1_000)
                ),
                dim(theme),
            )));
        }
        None => body.push(Line::from(Span::styled("window size unknown", dim(theme)))),
    }
    if let Some(goal) = goal_label(state) {
        body.push(Line::from(Span::styled(
            goal,
            Style::default().fg(theme.accent),
        )));
    }
    if state.error_count > 0 {
        let noun = if state.error_count == 1 {
            "error"
        } else {
            "errors"
        };
        body.push(Line::from(Span::styled(
            format!("{} {} {noun}", glyphs::get().warn, state.error_count),
            Style::default()
                .fg(theme.error)
                .add_modifier(Modifier::BOLD),
        )));
        if let Some(message) = &state.last_error {
            body.push(Line::from(Span::styled(
                truncate(
                    &crate::util::one_line_label(message, ERROR_PREVIEW_CHARS),
                    width,
                ),
                Style::default().fg(theme.error),
            )));
        }
    }
    Some(("Context", body))
}

/// Кто может отвечать и сколько у него осталось. Без шлюза — один провайдер.
fn accounts_section(state: &AppState, config: &Config, width: usize, theme: &Theme) -> Section {
    let rows = state.gateway_view.account_rows();
    if !state.gateway_view.enabled || rows.is_empty() {
        let line = split_line(
            vec![Span::styled(
                provider_label(config),
                Style::default().fg(theme.fg),
            )],
            vec![Span::styled(config.active_model().to_string(), dim(theme))],
            width,
        );
        let mut body = vec![line];
        body.extend(models_line(state, width, theme));
        return Some(("Accounts", body));
    }
    let body = rows
        .iter()
        .map(|row| {
            let lead = vec![
                Span::styled(
                    format!("{} ", mark_glyph(row.status.mark)),
                    Style::default().fg(tone_color(row.status.tone, theme)),
                ),
                Span::styled(row.label.clone(), Style::default().fg(theme.fg)),
            ];
            // Самое занятое окно лимита: именно оно кончится первым.
            let busiest = row
                .limits
                .iter()
                .filter(|limit| limit.pct.is_some())
                .max_by(|a, b| {
                    a.pct
                        .partial_cmp(&b.pct)
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
            match busiest {
                Some(limit) => split_line(lead, gauge_cells(limit, LIMIT_CELLS, theme), width),
                None => split_line(
                    lead,
                    vec![Span::styled(row.status.text.clone(), dim(theme))],
                    width,
                ),
            }
        })
        .collect::<Vec<_>>();
    let mut body = body;
    body.extend(models_line(state, width, theme));
    Some(("Accounts", body))
}

/// Сколько моделей знает каждый провайдер — сводка последней дозагрузки.
fn models_line(state: &AppState, width: usize, theme: &Theme) -> Option<Line<'static>> {
    let models = state.provider_models.as_deref()?;
    Some(Line::from(Span::styled(
        truncate(&format!("models: {models}"), width),
        dim(theme),
    )))
}

/// Ход с последнего сообщения человека: шаги, вызовы, провалы и файлы,
/// изменённые `write`/`edit`. Правку через оболочку отсюда не видно.
fn turn_section(state: &AppState, width: usize, theme: &Theme) -> Section {
    use crate::provider::Role;
    let messages = &state.focused().messages;
    let start = messages
        .iter()
        .rposition(|m| m.role == Role::User && !m.ui_only)?;
    let turn = &messages[start + 1..];
    let steps = turn.iter().filter(|m| m.role == Role::Assistant).count();
    let tools: Vec<_> = turn.iter().filter(|m| m.role == Role::Tool).collect();
    let failed = tools.iter().filter(|m| m.tool_error).count();
    let mut files: Vec<&str> = Vec::new();
    for message in &tools {
        let writes = matches!(message.name.as_deref(), Some("write" | "edit"));
        if writes
            && !message.tool_error
            && let Some(path) = message.call_summary.as_deref()
            && !files.contains(&path)
        {
            files.push(path);
        }
    }
    let mut body = vec![split_line(
        vec![Span::styled(
            format!(
                "{} \u{00B7} {}",
                plural(steps, "step"),
                plural(tools.len(), "tool")
            ),
            Style::default().fg(theme.text_soft),
        )],
        if failed > 0 {
            vec![Span::styled(
                format!("{} {failed}", glyphs::get().cross),
                Style::default().fg(theme.error),
            )]
        } else {
            Vec::new()
        },
        width,
    )];
    if !files.is_empty() {
        body.push(Line::from(Span::styled(
            format!("edited {}", files.len()),
            dim(theme),
        )));
        // Свежие правки — сверху; у длинного пути видно его конец, то есть имя файла.
        for path in files.iter().rev().take(SHOWN_FILES) {
            body.push(Line::from(Span::styled(
                format!("  {}", tail_fit(path, width.saturating_sub(2))),
                Style::default().fg(theme.text_soft),
            )));
        }
        if files.len() > SHOWN_FILES {
            body.push(Line::from(Span::styled(
                format!("  +{} more", files.len() - SHOWN_FILES),
                dim(theme),
            )));
        }
    }
    Some(("Turn", body))
}

/// «1 step», «3 steps».
fn plural(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("1 {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

/// Конец строки в `max` клеток с многоточием спереди: у пути важно имя файла.
fn tail_fit(text: &str, max: usize) -> String {
    use unicode_width::UnicodeWidthStr;
    if text.width() <= max {
        return text.to_string();
    }
    let mut kept: Vec<char> = Vec::new();
    let mut used = 1;
    for ch in text.chars().rev() {
        let cw = UnicodeWidthStr::width(ch.to_string().as_str()).max(1);
        if used + cw > max {
            break;
        }
        kept.push(ch);
        used += cw;
    }
    kept.reverse();
    format!("\u{2026}{}", kept.into_iter().collect::<String>())
}

/// MCP-серверы и включённые скиллы.
fn tools_section(state: &AppState, config: &Config, width: usize, theme: &Theme) -> Section {
    let servers: Vec<_> = state
        .mcp_status
        .view
        .servers
        .iter()
        .filter(|server| server.enabled)
        .collect();
    let skills = config.skills.enabled.len();
    if servers.is_empty() && skills == 0 {
        return None;
    }
    let g = glyphs::get();
    let mut body = Vec::new();
    if !servers.is_empty() {
        body.push(split_line(
            vec![Span::styled("MCP", Style::default().fg(theme.fg))],
            vec![Span::styled(
                format!(
                    "{}/{}",
                    state.mcp_status.connected_count, state.mcp_status.server_count
                ),
                dim(theme),
            )],
            width,
        ));
        for server in servers.iter().take(SHOWN_SERVERS) {
            let ok = server.status == "connected";
            let (glyph, color) = if ok {
                (g.check, theme.success)
            } else {
                (g.warn, theme.warning)
            };
            body.push(split_line(
                vec![
                    Span::styled(format!("  {glyph} "), Style::default().fg(color)),
                    Span::styled(server.name.clone(), Style::default().fg(theme.text_soft)),
                ],
                vec![Span::styled(server.tool_count.to_string(), dim(theme))],
                width,
            ));
        }
        if servers.len() > SHOWN_SERVERS {
            body.push(Line::from(Span::styled(
                format!("  +{} more", servers.len() - SHOWN_SERVERS),
                dim(theme),
            )));
        }
    }
    if skills > 0 {
        body.push(split_line(
            vec![Span::styled("skills", Style::default().fg(theme.fg))],
            vec![Span::styled(skills.to_string(), dim(theme))],
            width,
        ));
    }
    Some(("Tools", body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::conversation::Conversation;
    use crate::provider::ChatMessage;

    fn widths(lines: &[Line]) -> Vec<usize> {
        lines.iter().map(Line::width).collect()
    }

    #[test]
    fn no_line_is_wider_than_the_panel() {
        let theme = Theme::default_dark();
        let config = Config::default();
        let mut state = AppState::new(Conversation::fresh_main(None));
        state.focused_mut().messages.push(ChatMessage::user("hi"));
        state.focused_mut().generation.active = true;
        state.error_count = 2;
        state.last_error = Some("a very long error message that never fits the side panel".into());
        let width = usize::from(super::super::layout::SIDEBAR_WIDTH - 2 * PAD);
        for w in widths(&panel_lines(&state, &config, width, &theme)) {
            assert!(w <= width, "{w} > {width}");
        }
    }

    fn texts(state: &AppState, config: &Config) -> Vec<String> {
        panel_lines(state, config, 29, &Theme::default_dark())
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    /// Строк «Now» — всегда столько же: ход, инструмент с сутью, очередь, простой.
    #[test]
    fn the_now_block_keeps_its_height_whatever_happens() {
        let config = Config::default();
        let height = |state: &AppState| {
            let text = texts(state, &config);
            let now = text.iter().position(|l| l == "Now").expect("Now");
            let context = text.iter().position(|l| l == "Context").expect("Context");
            context - now
        };
        let mut state = AppState::new(Conversation::fresh_main(None));
        let idle = height(&state);
        assert!(texts(&state, &config).iter().any(|l| l == "idle"));
        state.focused_mut().generation.active = true;
        assert_eq!(height(&state), idle, "thinking");
        state.focused_mut().current_tool = Some(crate::app::conversation::ToolRun {
            name: "bash".to_string(),
            summary: "cargo test".to_string(),
            started: std::time::Instant::now(),
        });
        state
            .focused_mut()
            .generation
            .record_speed(1800, 20.0, false);
        for n in 0..4 {
            state
                .focused_mut()
                .queued
                .push_back(crate::app::conversation::QueuedMessage {
                    text: format!("queued {n}"),
                    chips: Vec::new(),
                    named: Vec::new(),
                });
        }
        state.background.total = 2;
        assert_eq!(height(&state), idle, "a tool, a queue and background jobs");
        assert_eq!(idle, NOW_ROWS + 2, "title, the rows and a blank line");
    }

    /// Шкала одной длины при 1% и 100%, под ней — числа окна.
    #[test]
    fn the_context_bar_does_not_change_length_with_the_percent() {
        let config = Config::default();
        let mut state = AppState::new(Conversation::fresh_main(None));
        state.provider_context_window = crate::provider::ContextWindow::probed(100_000);
        let bar = |state: &AppState| {
            let text = texts(state, &config);
            let at = text.iter().position(|l| l == "Context").expect("Context");
            (text[at + 1].clone(), text[at + 2].clone())
        };
        state.focused_mut().context_used = 500;
        let (low, numbers) = bar(&state);
        state.focused_mut().context_used = 10_000_000;
        let (high, _) = bar(&state);
        let width = |s: &str| unicode_width::UnicodeWidthStr::width(s);
        assert_eq!(width(&low), width(&high), "{low:?} vs {high:?}");
        assert_eq!(width(&low), 29, "to the right edge");
        assert!(
            numbers.ends_with("k tok") && numbers.contains(" / "),
            "{numbers}"
        );
    }

    /// Ход: шаги, вызовы, провалы и правленые файлы — свежие сверху, без повторов.
    #[test]
    fn the_turn_section_counts_steps_and_edited_files() {
        let config = Config::default();
        let mut state = AppState::new(Conversation::fresh_main(None));
        let tool = |name: &str, path: &str, error: bool| {
            let mut message = ChatMessage::tool_with_display("id", name, "ok", "ok", error);
            message.call_summary = Some(path.to_string());
            message
        };
        let messages = &mut state.focused_mut().messages;
        messages.push(ChatMessage::user("fix it"));
        for (name, path, error) in [
            ("read_file", "src/a.rs", false),
            ("edit", "src/a.rs", false),
            ("write", "src/b.rs", false),
            ("edit", "src/a.rs", false),
            ("edit", "src/c.rs", true),
        ] {
            messages.push(ChatMessage::assistant(""));
            messages.push(tool(name, path, error));
        }
        let text = texts(&state, &config);
        let at = text.iter().position(|l| l == "Turn").expect("Turn");
        assert!(
            text[at + 1].starts_with("5 steps \u{00B7} 5 tools"),
            "{text:?}"
        );
        assert!(text[at + 1].ends_with(&format!("{} 1", glyphs::get().cross)));
        assert_eq!(text[at + 2], "edited 2");
        assert_eq!(text[at + 3], "  src/b.rs");
        assert_eq!(text[at + 4], "  src/a.rs");
    }

    #[test]
    fn a_running_turn_shows_up_under_now() {
        let theme = Theme::default_dark();
        let config = Config::default();
        let mut state = AppState::new(Conversation::fresh_main(None));
        state.focused_mut().generation.active = true;
        let text: Vec<String> = panel_lines(&state, &config, 29, &theme)
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert_eq!(text.first().map(String::as_str), Some("Now"));
        assert!(text[1].contains("thinking"), "{text:?}");
    }
}
