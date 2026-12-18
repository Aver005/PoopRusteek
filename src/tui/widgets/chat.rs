//! Chat transcript rendering.
//!
//! `render_chat` is called every frame, so the expensive parts — markdown
//! parsing plus syntect highlighting for assistant messages, and the
//! word-wrap row count used for scroll math — are cached per message rather
//! than recomputed on every redraw. See [`MSG_CACHE`] for the cache design.

use crate::app::AppState;
use crate::provider::{ChatMessage, Role, estimate_tokens};
use crate::tui::render::dock;
use crate::tui::theme::Theme;
use ratatui::{
    Frame,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Wrap},
};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;

/// Above this many entries the per-message cache is dropped wholesale
/// instead of tracking per-entry LRU — simple, and cheap enough since a
/// clear just means the next frame repopulates from (mostly) cache-warm
/// content again.
const MAX_CACHE_ENTRIES: usize = 4096;

/// Identifies one message's rendered content for caching purposes.
///
/// `content_len` (byte length of `visible_content()`) is monotonically
/// increasing while a message streams, so the cache key changes every time
/// new tokens arrive — the streaming tail always misses — but a finished
/// message's key is stable forever, so it hits on every subsequent frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct CacheKey {
    conversation_id: u64,
    message_index: usize,
    content_len: usize,
    wrap_width: u16,
    /// [`Decor::flags`]: время и черта дня меняют число строк.
    flags: u8,
}

/// Cached render output for one assistant message at one wrap width.
///
/// Token counts are *not* stored here — they don't depend on `wrap_width`,
/// so they live in the separate [`TOKEN_CACHE`] shared with the stats panel.
struct CachedMsg {
    /// Rendered markdown, owned so the cache can outlive the frame that
    /// produced it (spans hold `String`s, not borrows into `msg.content`).
    lines: Vec<Line<'static>>,
    /// Word-wrapped row count of `lines` at the key's `wrap_width`, computed
    /// once via `Paragraph::line_count` instead of re-wrapping every frame.
    wrapped_rows: usize,
    /// Word-wrapped row count of the message's meta line at the same width —
    /// needed for scroll math even when the message is culled off-screen.
    meta_rows: usize,
    /// Cheap fingerprint of the content this entry was built from. Messages
    /// can be popped (e.g. an empty assistant reply discarded mid-stream),
    /// which can shift a later message into an earlier one's `(index, len)`
    /// slot; comparing the fingerprint on hit catches that collision instead
    /// of serving stale spans for different content.
    fingerprint: u64,
}

/// `(conversation_id, message_index, content_len)` — like [`CacheKey`] but
/// without `wrap_width`, since a token count doesn't depend on the viewport.
type TokenCacheKey = (u64, usize, usize);
/// `(tokens, fingerprint)` — the fingerprint guards against a `TokenCacheKey`
/// collision serving a stale count for different content, same as
/// [`CachedMsg::fingerprint`].
type TokenCacheValue = (u32, u64);

thread_local! {
    static MSG_CACHE: RefCell<HashMap<CacheKey, CachedMsg>> = RefCell::new(HashMap::new());
    /// Token estimates keyed without `wrap_width` (unlike [`MSG_CACHE`]),
    /// since a token count doesn't depend on the viewport.
    static TOKEN_CACHE: RefCell<HashMap<TokenCacheKey, TokenCacheValue>> = RefCell::new(HashMap::new());
    /// Wrapped row counts (value: `(fingerprint, rows)`) for non-assistant
    /// bubbles — user/system/tool messages and the empty-assistant
    /// "Thinking..." placeholder. Row counts don't depend on the theme
    /// (styles never change wrapping), so entries survive theme switches.
    /// Lets `render_chat`'s counting pass skip re-word-wrapping every
    /// bubble on every frame, which together with viewport culling is what
    /// keeps typing latency flat on long transcripts.
    static ROWS_CACHE: RefCell<HashMap<CacheKey, (u64, usize)>> = RefCell::new(HashMap::new());
}

thread_local! {
    /// Отпечаток темы, под которую собран `MSG_CACHE`.
    static CACHE_THEME: Cell<u64> = const { Cell::new(0) };
}

/// Сбросить кэш готовых строк, если тема сменилась: в строках вшиты цвета
/// палитры, и без этого ответы ассистента остались бы в старых цветах.
/// Числа строк от темы не зависят и сохраняются.
fn sync_cache_theme(theme: &Theme) {
    // Набор знаков тоже вшит в готовые строки (чекбоксы, полосы цитат).
    let id = theme
        .cache_id()
        .wrapping_add(u64::from(crate::tui::glyphs::get().ascii));
    if CACHE_THEME.replace(id) != id {
        MSG_CACHE.with(|cache| cache.borrow_mut().clear());
    }
}

/// Resolved token count for message `index` in conversation `conversation_id`,
/// cached across frames and shared between the chat transcript and the stats
/// panel. Falls back to computing directly (and populating the cache) on a
/// miss, so callers don't need `msg` to have already gone through
/// [`render_assistant_cached`].
pub(crate) fn cached_token_estimate(
    conversation_id: u64,
    message_index: usize,
    msg: &ChatMessage,
) -> u32 {
    let content = msg.visible_content();
    let key = (conversation_id, message_index, content.len());
    let fp = fingerprint(content);

    TOKEN_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some((tokens, cached_fp)) = cache.get(&key)
            && *cached_fp == fp
        {
            return *tokens;
        }
        if cache.len() > MAX_CACHE_ENTRIES {
            cache.clear();
        }
        let tokens = msg
            .total_tokens
            .unwrap_or_else(|| estimate_tokens(&msg.content));
        cache.insert(key, (tokens, fp));
        tokens
    })
}

/// Fold the first and last 8 bytes of `content` into a `u64`. Not
/// cryptographic — just cheap insurance against an `(index, len, width)` key
/// collision after messages are popped from the transcript (see
/// [`CachedMsg::fingerprint`]).
fn fingerprint(content: &str) -> u64 {
    let bytes = content.as_bytes();
    let mut buf = [0u8; 16];
    let head_len = bytes.len().min(8);
    buf[..head_len].copy_from_slice(&bytes[..head_len]);
    if bytes.len() > 8 {
        let tail_len = bytes.len().min(16) - 8;
        buf[8..8 + tail_len].copy_from_slice(&bytes[bytes.len() - tail_len..]);
    }
    let (head, tail) = buf.split_at(8);
    let head = u64::from_le_bytes(head.try_into().unwrap());
    let tail = u64::from_le_bytes(tail.try_into().unwrap());
    head.rotate_left(1) ^ tail.wrapping_mul(0x9E3779B97F4A7C15) ^ (bytes.len() as u64)
}

/// Word-wrapped row count for `lines` at `width`, using ratatui's real
/// `WordWrapper` (via `Paragraph::line_count`) rather than an approximation
/// — this is what `Paragraph::wrap(Wrap { trim: false })` will actually
/// produce, including greedy fill by display width, breaking at whitespace,
/// force-breaking overlong words, and `trim: false`'s preserved indentation.
///
/// Takes ownership of `lines` (`Paragraph`/`Text` own their line buffer);
/// generic over the borrow lifetime so callers with borrowed spans (e.g. a
/// `Role::System` line built straight from `msg.visible_content()`) don't
/// need to eagerly copy into `'static` strings just to count rows.
fn wrapped_row_count(lines: Vec<Line<'_>>, width: usize) -> usize {
    if width == 0 {
        return lines.len().max(1);
    }
    let count = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .line_count(width as u16);
    count.max(1)
}

/// Время хранится в UTC, показывается в поясе машины.
fn format_time(rfc3339: &str) -> String {
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(rfc3339) {
        dt.with_timezone(&chrono::Local)
            .format("%H:%M:%S")
            .to_string()
    } else {
        rfc3339.chars().take(8).collect()
    }
}

/// Разрыв в секундах, после которого у сообщения появляется время.
const TIME_GAP_SECS: i64 = 30;

/// Что лента добавляет сообщению по соседству: время и черту нового дня.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Decor {
    time: bool,
    new_day: bool,
}

impl Decor {
    fn flags(self) -> u8 {
        u8::from(self.time) | (u8::from(self.new_day) << 1)
    }

    /// Подпись времени, если она положена.
    fn time_label(self, msg: &ChatMessage) -> Option<String> {
        self.time.then(|| format_time(&msg.created_at))
    }
}

/// Время у сообщения — после разрыва больше [`TIME_GAP_SECS`] (у человека всегда),
/// черта — когда между соседями сменились сутки.
fn decorations(messages: &[ChatMessage]) -> Vec<Decor> {
    // Пояс берётся раз на кадр: перевод каждой метки через `Local` дорог на Windows.
    let offset = *chrono::Local::now().offset();
    let mut previous: Option<chrono::DateTime<chrono::FixedOffset>> = None;
    messages
        .iter()
        .map(|msg| {
            let Ok(at) = chrono::DateTime::parse_from_rfc3339(&msg.created_at) else {
                return Decor::default();
            };
            let decor = match previous {
                None => Decor {
                    time: true,
                    new_day: false,
                },
                Some(before) => Decor {
                    time: msg.role == Role::User || (at - before).num_seconds() > TIME_GAP_SECS,
                    new_day: before.with_timezone(&offset).date_naive()
                        != at.with_timezone(&offset).date_naive(),
                },
            };
            previous = Some(at);
            decor
        })
        .collect()
}

/// Черта нового дня перед сообщением.
fn day_divider(msg: &ChatMessage, theme: &Theme) -> Line<'static> {
    let date = chrono::DateTime::parse_from_rfc3339(&msg.created_at)
        .map(|dt| {
            dt.with_timezone(&chrono::Local)
                .format("%a, %d %b %Y")
                .to_string()
        })
        .unwrap_or_default();
    let rule = crate::tui::glyphs::get().heavy_rule.repeat(2);
    Line::from(vec![
        Span::styled(
            format!(" {rule} "),
            Style::default().fg(theme.border).bg(theme.bg),
        ),
        Span::styled(date, Style::default().fg(theme.text_dim).bg(theme.bg)),
        Span::styled(
            format!(" {rule}"),
            Style::default().fg(theme.border).bg(theme.bg),
        ),
    ])
}

/// Строк под черту дня вместе с пустой строкой после неё.
fn divider_rows(msg: &ChatMessage, decor: Decor, wrap_width: u16, theme: &Theme) -> usize {
    if !decor.new_day {
        return 0;
    }
    wrapped_row_count(vec![day_divider(msg, theme)], wrap_width as usize) + 1
}

/// `lead` выравнивает подпись по тексту: у пользователя текст с полем в пробел, у ответа без.
fn meta_line(
    msg: &ChatMessage,
    tokens: u32,
    theme: &Theme,
    lead: &str,
    time: bool,
) -> Line<'static> {
    let mut parts = Vec::new();
    if time {
        parts.push(format_time(&msg.created_at));
    }
    parts.push(format!("{tokens} tok"));
    if msg.think_elapsed_secs > 0.0 {
        parts.push(format!("think {:.1}s", msg.think_elapsed_secs));
    }
    if msg.references_count > 0 {
        parts.push(format!(
            "{}{}",
            crate::tui::glyphs::get().clip,
            msg.references_count
        ));
    }
    let meta = format!("{lead}{}", parts.join("  "));
    Line::from(vec![Span::styled(
        meta,
        Style::default().fg(theme.text_dim).bg(theme.bg),
    )])
}

/// Run `f` against the cached render of one assistant message (markdown
/// lines + row counts), populating the cache on a miss. The closure shape
/// lets the counting pass read row counts without deep-cloning the cached
/// lines — only messages that actually reach the screen pay the clone.
fn with_assistant_cached<R>(
    conversation_id: u64,
    message_index: usize,
    msg: &ChatMessage,
    wrap_width: u16,
    theme: &Theme,
    decor: Decor,
    f: impl FnOnce(&CachedMsg, u32) -> R,
) -> R {
    let content = msg.visible_content();
    let key = CacheKey {
        conversation_id,
        message_index,
        content_len: content.len(),
        wrap_width,
        flags: decor.flags(),
    };
    let fp = fingerprint(content);

    let token_estimate = cached_token_estimate(conversation_id, message_index, msg);

    MSG_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();

        if let Some(cached) = cache.get(&key)
            && cached.fingerprint == fp
        {
            return f(cached, token_estimate);
        }

        if cache.len() > MAX_CACHE_ENTRIES {
            cache.clear();
        }

        let rendered_lines = {
            let mut md_lines = crate::tui::markdown::render_markdown(content, theme);
            compact_lines(&mut md_lines);
            md_lines
        };
        let wrapped_rows = wrapped_row_count(rendered_lines.clone(), wrap_width as usize);
        let meta_rows = wrapped_row_count(
            vec![meta_line(msg, token_estimate, theme, "", decor.time)],
            wrap_width as usize,
        );

        // Plain `insert`, not `entry().or_insert()` — a fingerprint
        // mismatch above means the existing entry is stale for this slot
        // and must be replaced, not kept.
        cache.insert(
            key,
            CachedMsg {
                lines: rendered_lines,
                wrapped_rows,
                meta_rows,
                fingerprint: fp,
            },
        );
        let entry = cache.get(&key).expect("entry inserted just above");
        f(entry, token_estimate)
    })
}

/// A role discriminant folded into [`ROWS_CACHE`] fingerprints so a popped
/// slot refilled by a different-role message with coincidentally identical
/// content can't serve a stale row count.
fn role_tag(msg: &ChatMessage) -> u64 {
    match msg.role {
        Role::User => 1,
        Role::Assistant => 2,
        Role::System => 3,
        Role::Tool => 4,
    }
}

/// Build the display lines for a non-assistant bubble (user/system/tool)
/// or a closed step without text (its folded thought, or nothing) — everything
/// except the cached-markdown assistant path and the live step. Pure line
/// construction; the caller appends the shared trailing blank line.
fn build_segment_lines(
    conversation_id: u64,
    index: usize,
    msg: &ChatMessage,
    theme: &Theme,
    decor: Decor,
    width: u16,
) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = Vec::new();
    match msg.role {
        Role::User => {
            for line_text in msg.visible_content().lines() {
                lines.push(Line::from(vec![Span::styled(
                    format!(" {} ", line_text),
                    Style::default().fg(theme.fg).bg(theme.user_bg),
                )]));
            }
            let tokens = cached_token_estimate(conversation_id, index, msg);
            lines.push(meta_line(msg, tokens, theme, " ", true));
        }
        Role::Assistant => {
            // Закрытый шаг без текста: его рассуждение одной строкой, или ничего.
            if let Some(thought) = msg.thought.as_deref() {
                let mut line = thought_line(thought, theme);
                if let Some(time) = decor.time_label(msg) {
                    line.spans.push(Span::styled(
                        format!("  {time}"),
                        Style::default().fg(theme.text_dim).bg(theme.bg),
                    ));
                }
                lines.push(line);
            }
        }
        Role::System if msg.status.as_deref() == Some(crate::app::gateway_view::SEAM_STATUS) => {
            // Шов: тонкая строка о смене аккаунта, чтобы человек видел, кто отвечал.
            lines.push(Line::from(vec![
                Span::styled(
                    " \u{2500}\u{2500} ",
                    Style::default().fg(theme.border).bg(theme.bg),
                ),
                Span::styled(
                    msg.visible_content().to_string(),
                    Style::default().fg(theme.text_soft).bg(theme.bg),
                ),
            ]));
        }
        Role::System => {
            let body = crate::tui::glyphs::console_text(msg.visible_content());
            let body_lines: Vec<&str> = body.lines().collect();
            // A `Span`'s text is one terminal row — embedded `\n`s inside
            // it don't create new rows, they just get glued onto the same
            // line. Split on lines like `Role::Tool`/`Role::User` do, so
            // multi-line system messages (e.g. `/rate`'s current-settings
            // + usage) actually render as separate lines.
            if body_lines.is_empty() {
                lines.push(Line::from(vec![Span::styled(
                    format!(" {} ", crate::tui::glyphs::get().info),
                    Style::default().fg(theme.warning).bg(theme.bg),
                )]));
            } else {
                for (i, line_text) in body_lines.iter().enumerate() {
                    let prefix = if i == 0 {
                        format!(" {} ", crate::tui::glyphs::get().info)
                    } else {
                        "   ".to_string()
                    };
                    lines.push(Line::from(vec![
                        Span::styled(prefix, Style::default().fg(theme.warning).bg(theme.bg)),
                        Span::styled(
                            (*line_text).to_string(),
                            Style::default().fg(theme.text_dim).bg(theme.bg),
                        ),
                    ]));
                }
            }
        }
        Role::Tool => lines.extend(super::tool_block::tool_lines(
            msg,
            theme,
            decor.time_label(msg).as_deref(),
            width,
        )),
    }
    lines
}

/// Рассуждение шага: тусклая полоса и текст курсивом.
fn thought_line(text: &str, theme: &Theme) -> Line<'static> {
    Line::from(vec![
        Span::styled(
            format!(" {} ", crate::tui::glyphs::get().thought),
            Style::default().fg(theme.border).bg(theme.bg),
        ),
        Span::styled(
            text.to_string(),
            Style::default()
                .fg(theme.text_dim)
                .bg(theme.bg)
                .add_modifier(Modifier::ITALIC),
        ),
    ])
}

/// Живой шаг без текста: хвост рассуждения или «Thinking…», счётчики хода справа.
fn live_lines(
    msg: &ChatMessage,
    state: &AppState,
    width: u16,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let generation = &state.focused().generation;
    let spin = crate::tui::glyphs::get().spin(generation.animation_tick);
    let elapsed = generation
        .start_time
        .map_or(0, |start| start.elapsed().as_secs());
    let mut counters = dock::clock(elapsed);
    let tokens = generation.streamed_tokens();
    if tokens > 0 {
        counters = format!("{} tok \u{00B7} {counters}", dock::compact_count(tokens));
    }
    let tail = msg
        .thought
        .as_deref()
        .and_then(|text| text.lines().rev().map(str::trim).find(|l| !l.is_empty()));
    let Some(tail) = tail else {
        return vec![Line::from(vec![
            Span::styled(
                format!(" {spin} "),
                Style::default().fg(theme.accent).bg(theme.bg),
            ),
            Span::styled(
                "Thinking\u{2026}",
                Style::default().fg(theme.text_dim).bg(theme.bg),
            ),
            Span::styled(
                format!("  {counters}"),
                Style::default().fg(theme.text_dim).bg(theme.bg),
            ),
        ])];
    };
    // Одна строка: виден конец мысли, начало уходит за многоточие.
    let room = usize::from(width)
        .saturating_sub(counters.chars().count() + 6)
        .max(10);
    let count = tail.chars().count();
    let shown = if count > room {
        let skip = count - room + 1;
        format!("\u{2026}{}", tail.chars().skip(skip).collect::<String>())
    } else {
        tail.to_string()
    };
    let mut line = thought_line(&crate::util::one_line_label(&shown, room), theme);
    line.spans[0] = Span::styled(
        format!(" {spin} "),
        Style::default().fg(theme.accent).bg(theme.bg),
    );
    line.spans.push(Span::styled(
        format!("  {counters}"),
        Style::default().fg(theme.text_dim).bg(theme.bg),
    ));
    vec![line]
}

/// Заголовок ответа ассистента: тонкая полоса цвета состояния и имя модели.
/// Возвращает несколько кусков одной строки.
fn assistant_header(msg: &ChatMessage, theme: &Theme) -> Vec<Span<'static>> {
    let bar_color = match msg.status.as_deref() {
        Some("ABORTED") => theme.error,
        Some("WIP") => theme.warning,
        _ => theme.success,
    };
    let model_tag = if !msg.model.is_empty() {
        format!(" \u{00B7} {}", msg.model)
    } else {
        String::new()
    };
    vec![
        Span::styled(
            format!(" {} ", crate::tui::glyphs::get().bar),
            Style::default().fg(bar_color).bg(theme.bg),
        ),
        Span::styled(
            format!("pooprusteek{model_tag}"),
            Style::default()
                .fg(theme.text_dim)
                .bg(theme.bg)
                .add_modifier(Modifier::BOLD),
        ),
    ]
}

/// Whether `msg` renders through the cached-markdown assistant path (true)
/// or as a plain segment bubble (false). One predicate so the counting and
/// materializing passes can never disagree on a message's shape.
fn is_markdown_assistant(msg: &ChatMessage) -> bool {
    msg.role == Role::Assistant && !msg.content.is_empty()
}

/// Total wrapped rows one message occupies in the transcript, including its
/// trailing blank separator line and the day divider before it. Row counts
/// are cached; the row math is identical to what the materializing pass
/// produces (assistant header counted as one row, exactly as before).
fn message_rows(
    conversation_id: u64,
    index: usize,
    msg: &ChatMessage,
    wrap_width: u16,
    theme: &Theme,
    decor: Decor,
) -> usize {
    let divider = divider_rows(msg, decor, wrap_width, theme);
    if is_markdown_assistant(msg) {
        return divider
            + with_assistant_cached(
                conversation_id,
                index,
                msg,
                wrap_width,
                theme,
                decor,
                |cached, _| 1 + cached.wrapped_rows + cached.meta_rows + 1,
            );
    }

    let content = msg.visible_content();
    let key = CacheKey {
        conversation_id,
        message_index: index,
        content_len: content.len(),
        wrap_width,
        flags: decor.flags(),
    };
    // Свёрнутое рассуждение меняется вместе с сообщением: оно тоже в отпечатке.
    let thought = msg.thought.as_deref().unwrap_or("");
    // Блок инструмента зависит и от `[ui] tool_output_lines`.
    let preview = super::tool_block::preview_rows() as u64;
    let fp = fingerprint(content)
        ^ fingerprint(thought).rotate_left(7)
        ^ (role_tag(msg) << 60)
        ^ preview.rotate_left(40);

    divider
        + ROWS_CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            if let Some((cached_fp, rows)) = cache.get(&key)
                && *cached_fp == fp
            {
                return *rows;
            }
            if cache.len() > MAX_CACHE_ENTRIES {
                cache.clear();
            }
            let segment =
                build_segment_lines(conversation_id, index, msg, theme, decor, wrap_width);
            // Шаг без текста и без рассуждения в ленте не занимает места.
            let rows = if segment.is_empty() {
                0
            } else {
                wrapped_row_count(segment, wrap_width as usize) + 1
            };
            cache.insert(key, (fp, rows));
            rows
        })
}

/// Живой шаг: последнее сообщение, пустой ответ, и ход идёт. Его строки
/// меняются каждый кадр, поэтому в кэш не попадают.
fn is_live_step(state: &AppState, index: usize, msg: &ChatMessage) -> bool {
    let conversation = state.focused();
    msg.role == Role::Assistant
        && msg.content.is_empty()
        && conversation.generation.active
        && index + 1 == conversation.messages.len()
}

pub fn render_chat(frame: &mut Frame, area: Rect, state: &AppState, theme: &Theme) {
    sync_cache_theme(theme);
    let conversation_id = state.conversations.focused_id().0;
    let wrap_width = area.width;
    let messages = &state.focused().messages;
    let decor = decorations(messages);

    // Counting pass: cached wrapped row counts only — no line building, no
    // cloning — so scroll math stays exact while off-screen messages cost
    // one HashMap lookup each.
    let mut row_starts = Vec::with_capacity(messages.len());
    let mut rows_per_msg = Vec::with_capacity(messages.len());
    let mut total_rows = 0usize;
    for (index, msg) in messages.iter().enumerate() {
        let rows = if is_live_step(state, index, msg) {
            divider_rows(msg, decor[index], wrap_width, theme)
                + wrapped_row_count(
                    live_lines(msg, state, wrap_width, theme),
                    wrap_width as usize,
                )
                + 1
        } else {
            message_rows(conversation_id, index, msg, wrap_width, theme, decor[index])
        };
        row_starts.push(total_rows);
        rows_per_msg.push(rows);
        total_rows += rows;
    }

    let visible_height = area.height as usize;
    let max_scroll = total_rows.saturating_sub(visible_height);
    let scroll_from_bottom = (state.scroll_offset as usize).min(max_scroll);
    let top_row = max_scroll.saturating_sub(scroll_from_bottom);
    let bottom_row = top_row + visible_height;

    // Materializing pass: build lines only for messages intersecting the
    // viewport; the paragraph scrolls by the offset into the first visible
    // message instead of into the whole transcript. (Also keeps the scroll
    // argument within u16 even for transcripts longer than 65k rows.)
    let mut lines: Vec<Line> = Vec::new();
    let mut local_offset = 0usize;
    let mut found_first_visible = false;
    for (index, msg) in messages.iter().enumerate() {
        let start = row_starts[index];
        if start >= bottom_row {
            break;
        }
        if start + rows_per_msg[index] <= top_row {
            continue;
        }
        if !found_first_visible {
            found_first_visible = true;
            local_offset = top_row - start;
        }
        let decor = decor[index];
        if decor.new_day {
            lines.push(day_divider(msg, theme));
            lines.push(Line::from(""));
        }

        if is_markdown_assistant(msg) {
            let (md_lines, tokens) = with_assistant_cached(
                conversation_id,
                index,
                msg,
                wrap_width,
                theme,
                decor,
                |cached, tokens| (cached.lines.clone(), tokens),
            );
            lines.push(Line::from(assistant_header(msg, theme)));
            let mut md_lines = md_lines;
            let writing = index + 1 == messages.len() && state.focused().generation.active;
            if writing
                && state.focused().generation.animation_tick.is_multiple_of(2)
                && let Some(last) = md_lines.last_mut()
                && last.width() < usize::from(wrap_width)
            {
                // Курсор «пишу» в конце текста; в строку без запаса не ставится, чтобы не сдвинуть счёт рядов.
                last.spans.push(Span::styled(
                    crate::tui::glyphs::get().caret,
                    Style::default().fg(theme.accent),
                ));
            }
            lines.extend(md_lines);
            lines.push(meta_line(msg, tokens, theme, "", decor.time));
        } else {
            let segment = if is_live_step(state, index, msg) {
                live_lines(msg, state, wrap_width, theme)
            } else {
                build_segment_lines(conversation_id, index, msg, theme, decor, wrap_width)
            };
            if segment.is_empty() {
                continue;
            }
            lines.extend(segment);
        }
        lines.push(Line::from(""));
    }

    let paragraph = Paragraph::new(lines)
        .style(Style::default().bg(theme.bg))
        .wrap(Wrap { trim: false })
        // Выше 65 535 строк одного сообщения смещение упирается в потолок, а не оборачивается.
        .scroll((u16::try_from(local_offset).unwrap_or(u16::MAX), 0));
    frame.render_widget(paragraph, area);
}

fn is_blank(line: &Line) -> bool {
    line.spans.iter().all(|s| s.content.trim().is_empty())
}

fn compact_lines(lines: &mut Vec<Line<'static>>) {
    // Remove leading blank lines
    while lines.first().is_some_and(|l| is_blank(l)) {
        lines.remove(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_differs_for_different_content() {
        assert_ne!(fingerprint("hello world"), fingerprint("hello there"));
    }

    #[test]
    fn fingerprint_stable_for_same_content() {
        let a = fingerprint("the quick brown fox jumps over the lazy dog");
        let b = fingerprint("the quick brown fox jumps over the lazy dog");
        assert_eq!(a, b);
    }

    #[test]
    fn fingerprint_handles_short_content() {
        // Content shorter than 8 or 16 bytes must not panic (head/tail overlap).
        let _ = fingerprint("");
        let _ = fingerprint("a");
        let _ = fingerprint("1234567");
        let _ = fingerprint("12345678");
        let _ = fingerprint("123456789");
    }

    #[test]
    fn fingerprint_sensitive_to_length_with_same_head_tail() {
        // Same first/last 8 bytes, different length in between — length term
        // in the fold should still distinguish them in the common case.
        let a = fingerprint("AAAAAAAA_paddingA_BBBBBBBB");
        let b = fingerprint("AAAAAAAA_BBBBBBBB");
        assert_ne!(a, b);
    }

    #[test]
    fn wrapped_row_count_plain_ascii_exact_fit() {
        let lines = vec![Line::from("aaaaaaaaaa")]; // exactly 10 chars
        assert_eq!(wrapped_row_count(lines, 10), 1);
    }

    #[test]
    fn wrapped_row_count_long_word_force_breaks() {
        // A single word longer than the width must still produce >1 row.
        let lines = vec![Line::from("supercalifragilisticexpialidocious")];
        let rows = wrapped_row_count(lines, 10);
        assert!(
            rows > 1,
            "expected long word to force-break, got {rows} rows"
        );
    }

    #[test]
    fn wrapped_row_count_cjk_double_width() {
        // 10 CJK characters at 2 cells each = 20 display cells; at width 10
        // that's 2 rows, not 5 (a char-count estimator would say ~10/10=1).
        let lines = vec![Line::from("你好世界你好世界你好")];
        let rows = wrapped_row_count(lines, 10);
        assert_eq!(rows, 2);
    }

    #[test]
    fn wrapped_row_count_width_10_three_words_three_rows() {
        // "aaaaaa bbbbbb cccccc" at width 10: greedy word-wrap puts one word
        // per row since no two words fit together in 10 cells.
        let lines = vec![Line::from("aaaaaa bbbbbb cccccc")];
        assert_eq!(wrapped_row_count(lines, 10), 3);
    }

    #[test]
    fn wrapped_row_count_zero_width_falls_back_to_line_count() {
        let lines = vec![Line::from("a"), Line::from("b")];
        assert_eq!(wrapped_row_count(lines, 0), 2);
    }

    #[test]
    fn cached_token_estimate_uses_total_tokens_when_present() {
        let mut msg = ChatMessage::assistant("hello world");
        msg.total_tokens = Some(42);
        assert_eq!(cached_token_estimate(999_001, 0, &msg), 42);
    }

    #[test]
    fn cached_token_estimate_falls_back_to_estimate_when_absent() {
        let msg = ChatMessage::user("hello world");
        assert_eq!(
            cached_token_estimate(999_002, 0, &msg),
            estimate_tokens(&msg.content)
        );
    }

    /// Manual perf probe: `cargo test --release --bin pooprusteek
    /// render_chat_perf_probe -- --ignored --nocapture`. Renders a fat
    /// transcript frame-by-frame the way fast typing does (one full render
    /// per keystroke) and prints the per-frame cost.
    #[test]
    #[ignore = "manual perf probe, prints timings"]
    fn render_chat_perf_probe() {
        use ratatui::{Terminal, backend::TestBackend};

        let theme = Theme::default_dark();
        let mut state = AppState {
            terminal_rows: 40,
            ..AppState::new(crate::app::conversation::Conversation::fresh_main(None))
        };

        for i in 0..100 {
            state
                .focused_mut()
                .messages
                .push(ChatMessage::user(&format!(
                    "question number {i}: how do I make this considerably faster please?"
                )));
            state.focused_mut().messages.push(ChatMessage::assistant(&format!(
                "Answer {i} with some prose that wraps.\n\n```rust\nfn main() {{\n    println!(\"case {i}\");\n}}\n```\n\nAnd a closing paragraph with **bold** and `inline code` to exercise markdown."
            )));
            state
                .focused_mut()
                .messages
                .push(ChatMessage::system(&format!(
                    "system note {i}\nsecond line of the note"
                )));
        }

        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        // Warm the caches (first frame pays markdown+syntect for visible).
        terminal
            .draw(|f| render_chat(f, f.area(), &state, &theme))
            .unwrap();

        let frames = 200u32;
        let start = std::time::Instant::now();
        for _ in 0..frames {
            terminal
                .draw(|f| render_chat(f, f.area(), &state, &theme))
                .unwrap();
        }
        let elapsed = start.elapsed();
        eprintln!(
            "render_chat_perf_probe: {} messages, {:?} total for {frames} frames = {:?}/frame",
            state.focused().messages.len(),
            elapsed,
            elapsed / frames
        );
    }

    #[test]
    fn message_rows_user_counts_content_meta_and_blank() {
        let theme = Theme::default_dark();
        let msg = ChatMessage::user("one\ntwo");
        // 2 content lines + meta line + trailing blank separator.
        assert_eq!(
            message_rows(777_001, 0, &msg, 80, &theme, Decor::default()),
            4
        );
    }

    #[test]
    fn message_rows_assistant_counts_header_body_meta_and_blank() {
        let theme = Theme::default_dark();
        let msg = ChatMessage::assistant("hello");
        // header + 1 markdown line + meta line + trailing blank.
        assert_eq!(
            message_rows(777_002, 0, &msg, 80, &theme, Decor::default()),
            4
        );
    }

    #[test]
    fn a_closed_step_without_text_takes_no_rows_unless_it_has_a_thought() {
        let theme = Theme::default_dark();
        let mut msg = ChatMessage::assistant("");
        assert_eq!(
            message_rows(777_003, 0, &msg, 80, &theme, Decor::default()),
            0
        );
        msg.thought = Some("Let me check the client.".to_string());
        // строка рассуждения + пустая строка после неё.
        assert_eq!(
            message_rows(777_005, 0, &msg, 80, &theme, Decor::default()),
            2
        );
    }

    fn at(role: Role, rfc3339: &str) -> ChatMessage {
        let mut msg = ChatMessage::new(role, "x");
        msg.created_at = rfc3339.to_string();
        msg
    }

    #[test]
    fn time_shows_after_a_gap_and_always_for_the_person() {
        let messages = [
            at(Role::User, "2026-12-18T10:00:00+00:00"),
            at(Role::Assistant, "2026-12-18T10:00:10+00:00"),
            at(Role::Tool, "2026-12-18T10:00:41+00:00"),
            at(Role::Tool, "2026-12-18T10:00:50+00:00"),
            at(Role::User, "2026-12-18T10:00:55+00:00"),
        ];
        let times: Vec<bool> = decorations(&messages).iter().map(|d| d.time).collect();
        assert_eq!(times, [true, false, true, false, true]);
    }

    #[test]
    fn a_new_day_puts_a_divider_before_the_message() {
        let messages = [
            at(Role::User, "2026-12-17T10:00:00+00:00"),
            at(Role::User, "2026-12-19T10:00:00+00:00"),
        ];
        let decor = decorations(&messages);
        assert!(!decor[0].new_day, "no divider before the first message");
        assert!(decor[1].new_day);
        let theme = Theme::default_dark();
        let plain = message_rows(777_006, 1, &messages[1], 80, &theme, Decor::default());
        let with = message_rows(777_006, 1, &messages[1], 80, &theme, decor[1]);
        assert_eq!(with, plain + 2, "divider and a blank line");
    }

    #[test]
    fn message_rows_stable_across_calls() {
        let theme = Theme::default_dark();
        let msg = ChatMessage::user("cached row count probe");
        let first = message_rows(777_004, 0, &msg, 60, &theme, Decor::default());
        let second = message_rows(777_004, 0, &msg, 60, &theme, Decor::default());
        assert_eq!(first, second);
    }

    #[test]
    fn cached_token_estimate_reflects_updated_content_after_streaming() {
        // Same (conversation, index) but content grew — the cache key
        // includes content_len, so this must not return the stale value.
        let short = ChatMessage::assistant("short");
        let short_tokens = cached_token_estimate(999_003, 0, &short);

        let long = ChatMessage::assistant("a much, much longer streamed response body");
        let long_tokens = cached_token_estimate(999_003, 0, &long);

        assert_ne!(short_tokens, long_tokens);
        assert_eq!(long_tokens, estimate_tokens(&long.content));
    }

    /// Смена темы перекрашивает ответ ассистента, а не оставляет старые цвета.
    #[test]
    fn switching_the_theme_recolors_cached_assistant_messages() {
        use ratatui::{Terminal, backend::TestBackend};

        let mut state = AppState {
            terminal_rows: 10,
            ..AppState::new(crate::app::conversation::Conversation::fresh_main(None))
        };
        state
            .focused_mut()
            .messages
            .push(ChatMessage::assistant("plain answer text"));
        let dark = Theme::default_dark();
        let light = Theme::resolve(&crate::config::UiConfig {
            theme: "paper".to_string(),
            ..Default::default()
        });
        assert_ne!(dark.fg, light.fg);

        let mut terminal = Terminal::new(TestBackend::new(40, 10)).unwrap();
        let text_color = |terminal: &Terminal<TestBackend>| {
            let buffer = terminal.backend().buffer();
            (0..buffer.area.height)
                .flat_map(|y| (0..buffer.area.width).map(move |x| (x, y)))
                .find(|&(x, y)| {
                    buffer[(x, y)].symbol() == "p" && buffer[(x + 1, y)].symbol() == "l"
                })
                .map(|(x, y)| buffer[(x, y)].fg)
        };
        terminal
            .draw(|f| render_chat(f, f.area(), &state, &dark))
            .unwrap();
        assert_eq!(text_color(&terminal), Some(dark.fg));
        terminal
            .draw(|f| render_chat(f, f.area(), &state, &light))
            .unwrap();
        assert_eq!(text_color(&terminal), Some(light.fg));
    }

    /// Панель работы выросла на две строки: прокрученный вверх текст не прыгает.
    #[test]
    fn the_top_line_stays_put_when_the_transcript_gets_shorter() {
        use ratatui::{Terminal, backend::TestBackend};

        let mut state = AppState::new(crate::app::conversation::Conversation::fresh_main(None));
        for index in 0..40 {
            state
                .focused_mut()
                .messages
                .push(ChatMessage::user(&format!("message number {index}")));
        }
        let theme = Theme::default_dark();
        let first_row = |state: &AppState, height: u16| {
            let mut terminal = Terminal::new(TestBackend::new(60, height)).unwrap();
            terminal
                .draw(|f| render_chat(f, f.area(), state, &theme))
                .unwrap();
            let buffer = terminal.backend().buffer();
            (0..buffer.area.width)
                .map(|x| buffer[(x, 0)].symbol().to_string())
                .collect::<String>()
        };

        state.scroll_offset = 25;
        let before = first_row(&state, 20);
        state.scroll_offset = crate::tui::render::scroll_after_height_change(25, 20, 17);
        let after = first_row(&state, 17);
        assert_eq!(before.trim(), after.trim());
        assert!(before.contains("message number"), "{before}");
    }
}
