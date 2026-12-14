//! Text-input editing state and operations.
//!
//! The prompt line's editable buffer, cursor, selection, and recall history
//! were previously six loose fields on the `AppState` god-object, with the
//! editing operations inlined into the 630-line key handler. Both now live
//! here: [`InputState`] owns the data, and its methods own the editing logic —
//! insert, delete, cursor movement, selection, and history recall — so the
//! bug-prone parts (byte/char offset juggling, word boundaries, selection
//! deletion) are testable in isolation.

use crate::util::char_to_byte_pos;

/// A multi-line paste collapsed to a compact placeholder chip in the buffer.
/// The chip keeps the prompt readable; the real text is restored by
/// [`InputState::expanded`] at submit time.
#[derive(Debug, Clone)]
pub struct PasteChunk {
    /// The exact token shown in the buffer, e.g. `[Pasted #1, 42 lines]`.
    pub placeholder: String,
    /// The real pasted text this chip stands in for.
    pub content: String,
}

/// Файлы, брошенные в поле ввода: в тексте — чип с именем, полные пути — здесь.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct FileChip {
    /// Чип в буфере: `[📎 report.pdf]` или `[📎 7 files]`.
    pub placeholder: String,
    pub files: Vec<crate::provider::AttachedFile>,
}

/// Editable state of the prompt input line.
#[derive(Debug, Default, Clone)]
pub struct InputState {
    /// Current text in the prompt.
    pub buffer: String,
    /// Cursor position as a character index into `buffer`.
    pub cursor: usize,
    /// Anchor of an active selection, if any (character index into `buffer`).
    pub selection_anchor: Option<usize>,
    /// Previously submitted inputs, for up/down recall.
    pub history: Vec<String>,
    /// Position within `history` while recalling; `None` when editing fresh.
    pub history_index: Option<usize>,
    /// Buffer stashed when the user starts browsing history, restored on exit.
    pub unsent: String,
    /// Multi-line pastes collapsed to chips in `buffer`, restored on submit.
    pub pastes: Vec<PasteChunk>,
    /// Monotonic id for the next paste chip (never reused within a draft).
    pub next_paste_id: usize,
    /// Файловые чипы черновика; в счёт идут только те, что ещё есть в тексте.
    pub file_chips: Vec<FileChip>,
    /// Чипы черновика, отложенные вместе с `unsent` на время листания истории.
    unsent_chips: Box<(Vec<PasteChunk>, Vec<FileChip>)>,
}

impl InputState {
    fn char_count(&self) -> usize {
        self.buffer.chars().count()
    }

    /// On a cursor move: extend the selection (shift held) or collapse it.
    fn anchor_for_move(&mut self, extend: bool) {
        if !extend {
            self.selection_anchor = None;
        } else if self.selection_anchor.is_none() {
            self.selection_anchor = Some(self.cursor);
        }
    }

    /// Delete the active selection, if any. Returns whether anything was removed.
    /// Задетый выделением чип уходит целиком: огрызок не был бы ни текстом, ни файлом.
    pub fn delete_selection(&mut self) -> bool {
        let Some(anchor) = self.selection_anchor.take() else {
            return false;
        };
        let (mut start, mut end) = if anchor <= self.cursor {
            (anchor, self.cursor)
        } else {
            (self.cursor, anchor)
        };
        for (chip_start, chip_end) in self.chip_spans() {
            if chip_start < end && chip_end > start {
                start = start.min(chip_start);
                end = end.max(chip_end);
            }
        }
        self.cursor = end;
        self.remove_chars(start, end);
        true
    }

    /// Ctrl+T: перевести набранное не в той раскладке (ghbdtn ↔ привет). Только
    /// выделение, если оно есть, иначе всё поле; чипы не трогаются. `false` — нечего.
    pub fn switch_layout(&mut self) -> bool {
        let chars: Vec<char> = self.buffer.chars().collect();
        let (start, end) = match self.selection_anchor {
            Some(anchor) if anchor != self.cursor => {
                (anchor.min(self.cursor), anchor.max(self.cursor))
            }
            _ => (0, chars.len()),
        };
        let chips = self.chip_spans();
        let in_scope =
            |i: usize| i >= start && i < end && !chips.iter().any(|&(s, e)| i >= s && i < e);
        let source: String = (0..chars.len())
            .filter(|&i| in_scope(i))
            .map(|i| chars[i])
            .collect();
        let Some(shift) = crate::keyboard::LayoutShift::for_text(&source) else {
            return false;
        };
        // Знак переводится в знак: длина та же, курсор и выделение остаются на месте.
        self.buffer = chars
            .iter()
            .enumerate()
            .map(|(i, &c)| if in_scope(i) { shift.convert(c) } else { c })
            .collect();
        true
    }

    /// Места чипов в буфере — индексы знаков, конец не включён.
    fn chip_spans(&self) -> Vec<(usize, usize)> {
        let mut spans = Vec::new();
        for placeholder in self.chip_placeholders() {
            for (byte, _) in self.buffer.match_indices(placeholder) {
                let start = self.buffer[..byte].chars().count();
                spans.push((start, start + placeholder.chars().count()));
            }
        }
        spans
    }

    /// Чип, внутри которого (не на краю) стоит `pos`.
    fn chip_around(&self, pos: usize) -> Option<(usize, usize)> {
        self.chip_spans()
            .into_iter()
            .find(|&(start, end)| start < pos && pos < end)
    }

    /// Убрать знаки `start..end`, сдвинув курсор так, будто их не было.
    fn remove_chars(&mut self, start: usize, end: usize) {
        let bs = char_to_byte_pos(&self.buffer, start);
        let be = char_to_byte_pos(&self.buffer, end);
        self.buffer.drain(bs..be);
        if self.cursor >= end {
            self.cursor -= end - start;
        } else if self.cursor > start {
            self.cursor = start;
        }
    }

    /// Курсор внутри чипа — на его конец: ввод внутрь чипа сломал бы его.
    fn leave_chip(&mut self) {
        if let Some((_, end)) = self.chip_around(self.cursor) {
            self.cursor = end;
        }
    }

    /// Insert a character at the cursor, replacing any selection first.
    pub fn insert_char(&mut self, c: char) {
        self.delete_selection();
        self.leave_chip();
        let byte_pos = char_to_byte_pos(&self.buffer, self.cursor);
        self.buffer.insert(byte_pos, c);
        self.cursor += 1;
        self.selection_anchor = None;
    }

    /// Insert a whole string at the cursor, replacing any selection first.
    /// Used for bracketed paste: the entire clipboard lands as one edit
    /// instead of a stream of key events, so embedded newlines never fire an
    /// early submit. Callers sanitize (strip `\r`, drop `\n` for single-line
    /// fields) before calling.
    pub fn insert_str(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        self.delete_selection();
        self.leave_chip();
        let byte_pos = char_to_byte_pos(&self.buffer, self.cursor);
        self.buffer.insert_str(byte_pos, s);
        self.cursor += s.chars().count();
        self.selection_anchor = None;
    }

    /// Collapse a multi-line paste to a compact placeholder chip at the cursor
    /// and remember the real content for expansion at submit time. Keeps the
    /// prompt readable and — since the newlines live in the stored content, not
    /// the buffer — stops a pasted block from firing an early submit.
    pub fn insert_paste(&mut self, content: String) {
        self.next_paste_id += 1;
        let id = self.next_paste_id;
        let lines = content.lines().count().max(1);
        let placeholder = format!("[Pasted #{id}, {lines} lines]");
        self.insert_str(&placeholder);
        self.pastes.push(PasteChunk {
            placeholder,
            content,
        });
    }

    /// The buffer with every still-present paste chip expanded back to its real
    /// content. Used at submit time. A chip the user edited away no longer
    /// matches and is left as-is; unreferenced chunks are simply ignored.
    pub fn expanded(&self) -> String {
        let mut out = self.buffer.clone();
        for chunk in &self.pastes {
            if out.contains(&chunk.placeholder) {
                out = out.replace(&chunk.placeholder, &chunk.content);
            }
        }
        out
    }

    /// Вставить файлы чипами: до пяти на сообщение — по чипу на файл, больше —
    /// один чип-счётчик, в который сливаются и уже стоящие чипы.
    pub fn insert_files(&mut self, mut files: Vec<crate::provider::AttachedFile>) {
        let present = self.chip_files();
        if present.len() + files.len() > crate::app::attachments::MAX_LISTED_NAMES
            && !present.is_empty()
        {
            for (start, end) in self.file_chip_spans().into_iter().rev() {
                let with_space = self.buffer.chars().nth(end) == Some(' ');
                self.remove_chars(start, end + usize::from(with_space));
            }
            self.file_chips.clear();
            files.splice(0..0, present);
        }
        let groups = if files.len() > crate::app::attachments::MAX_LISTED_NAMES {
            vec![files]
        } else {
            files.into_iter().map(|file| vec![file]).collect()
        };
        for files in groups {
            let label = match files.as_slice() {
                [one] => one.display_name.clone(),
                many => format!("{} files", many.len()),
            };
            let placeholder = self.unique_placeholder(&label);
            self.insert_str(&format!("{placeholder} "));
            self.file_chips.push(FileChip { placeholder, files });
        }
    }

    /// `[📎 a.pdf]`, а при совпадении — `[📎 a.pdf #2]`: иначе стёртый чип
    /// одного файла тянул бы за собой одноимённый другой.
    fn unique_placeholder(&self, label: &str) -> String {
        // Занята и та метка, что уже стоит в тексте (например, из истории).
        let taken = |candidate: &str| {
            self.buffer.contains(candidate)
                || self.file_chips.iter().any(|c| c.placeholder == candidate)
        };
        let base = format!("[📎 {label}]");
        if !taken(&base) {
            return base;
        }
        (2..)
            .map(|n| format!("[📎 {label} #{n}]"))
            .find(|candidate| !taken(candidate))
            .unwrap_or(base)
    }

    /// Места файловых чипов по порядку в тексте.
    fn file_chip_spans(&self) -> Vec<(usize, usize)> {
        let mut spans: Vec<(usize, usize)> = self
            .file_chips
            .iter()
            .flat_map(|chip| {
                self.buffer
                    .match_indices(chip.placeholder.as_str())
                    .map(|(byte, _)| {
                        let start = self.buffer[..byte].chars().count();
                        (start, start + chip.placeholder.chars().count())
                    })
            })
            .collect();
        spans.sort_unstable();
        spans
    }

    /// `text` с файловыми чипами, заменёнными полными путями в кавычках: для
    /// команды (`/attach x [📎 a.pdf]`) и цели чип — это путь.
    pub fn with_chip_paths(&self, text: &str) -> String {
        let mut out = text.to_string();
        for chip in &self.file_chips {
            let paths: Vec<String> = chip
                .files
                .iter()
                .map(|f| format!("\"{}\"", f.path))
                .collect();
            out = out.replace(&chip.placeholder, &paths.join(" "));
        }
        out
    }

    /// Файлы чипов, которые ещё стоят в тексте.
    pub fn chip_files(&self) -> Vec<crate::provider::AttachedFile> {
        self.file_chips
            .iter()
            .filter(|chip| self.buffer.contains(&chip.placeholder))
            .flat_map(|chip| chip.files.iter().cloned())
            .collect()
    }

    /// Все чипы черновика — вставки и файлы; Backspace и Delete стирают их целиком.
    fn chip_placeholders(&self) -> impl Iterator<Item = &str> {
        self.pastes
            .iter()
            .map(|p| p.placeholder.as_str())
            .chain(self.file_chips.iter().map(|c| c.placeholder.as_str()))
    }

    /// Reset the editable buffer (text, cursor, selection, paste chips) without
    /// touching recall history. Called after a submit and on history recall,
    /// where a fresh buffer replaces the draft.
    pub fn clear_buffer(&mut self) {
        self.buffer.clear();
        self.cursor = 0;
        self.selection_anchor = None;
        self.pastes.clear();
        self.file_chips.clear();
    }

    /// Файловые чипы, которые ещё стоят в тексте: с ними сообщение уходит в очередь.
    pub fn present_chips(&self) -> Vec<FileChip> {
        self.file_chips
            .iter()
            .filter(|chip| self.buffer.contains(&chip.placeholder))
            .cloned()
            .collect()
    }

    /// Вернуть в поле текст, который из него уже ушёл (очередь отменённого
    /// хода): ниже того, что человек успел набрать, курсор в конце. Чипы
    /// встают настоящими вложениями; одноимённый чип, что уже есть в поле,
    /// переименовывается, чтобы два файла не слились в один.
    pub fn append_restored(&mut self, text: &str, chips: Vec<FileChip>) {
        let mut text = text.to_string();
        let mut kept = Vec::new();
        for mut chip in chips {
            if !text.contains(&chip.placeholder) {
                continue;
            }
            if self.placeholder_taken(&chip.placeholder) {
                let inner = chip
                    .placeholder
                    .trim_start_matches("[📎 ")
                    .trim_end_matches(']')
                    .to_string();
                let renamed = (2..)
                    .map(|n| format!("[📎 {inner} #{n}]"))
                    .find(|candidate| {
                        !self.placeholder_taken(candidate) && !text.contains(candidate)
                    })
                    .unwrap_or_else(|| chip.placeholder.clone());
                text = text.replace(&chip.placeholder, &renamed);
                chip.placeholder = renamed;
            }
            kept.push(chip);
        }
        if text.is_empty() {
            return;
        }
        if !self.buffer.is_empty() {
            self.buffer.push('\n');
        }
        self.buffer.push_str(&text);
        self.file_chips.extend(kept);
        self.cursor = self.buffer.chars().count();
        self.selection_anchor = None;
    }

    /// Занят ли такой чип: он уже стоит в тексте или записан в черновике.
    fn placeholder_taken(&self, candidate: &str) -> bool {
        self.buffer.contains(candidate)
            || self.file_chips.iter().any(|c| c.placeholder == candidate)
    }

    /// Insert a newline at the cursor, replacing any selection first.
    pub fn insert_newline(&mut self) {
        self.delete_selection();
        self.leave_chip();
        let byte_pos = char_to_byte_pos(&self.buffer, self.cursor);
        self.buffer.insert(byte_pos, '\n');
        self.cursor += 1;
        self.selection_anchor = None;
    }

    /// Delete the character before the cursor, or the selection if there is one.
    /// Чип стирается целиком: огрызок `[📎 repo` был бы и не текстом, и не файлом.
    pub fn backspace(&mut self) {
        if self.selection_anchor.is_some() {
            self.delete_selection();
            return;
        }
        if let Some((start, end)) = self.chip_around(self.cursor) {
            self.remove_chars(start, end);
            return;
        }
        let at = char_to_byte_pos(&self.buffer, self.cursor);
        let chip = self
            .chip_placeholders()
            .find(|p| self.buffer[..at].ends_with(p))
            .map(str::len);
        if let Some(len) = chip {
            let removed = self.buffer[at - len..at].chars().count();
            self.buffer.replace_range(at - len..at, "");
            self.cursor -= removed;
            return;
        }
        let char_count = self.char_count();
        if self.cursor > 0 && self.cursor <= char_count {
            self.cursor -= 1;
            let byte_pos = char_to_byte_pos(&self.buffer, self.cursor);
            if byte_pos < self.buffer.len() {
                self.buffer.remove(byte_pos);
            }
        }
    }

    /// Delete the character at the cursor, or the selection if there is one.
    pub fn delete_forward(&mut self) {
        if self.selection_anchor.is_some() {
            self.delete_selection();
            return;
        }
        if let Some((start, end)) = self.chip_around(self.cursor) {
            self.remove_chars(start, end);
            return;
        }
        let at = char_to_byte_pos(&self.buffer, self.cursor);
        let chip = self
            .chip_placeholders()
            .find(|p| self.buffer[at..].starts_with(p))
            .map(str::len);
        if let Some(len) = chip {
            self.buffer.replace_range(at..at + len, "");
            return;
        }
        if self.cursor < self.char_count() {
            let byte_pos = char_to_byte_pos(&self.buffer, self.cursor);
            if byte_pos < self.buffer.len() {
                self.buffer.remove(byte_pos);
            }
        }
    }

    /// Move the cursor left by one character, or one word when `word` is set.
    pub fn move_left(&mut self, extend: bool, word: bool) {
        self.anchor_for_move(extend);
        let clamped = self.cursor.min(self.char_count());
        self.cursor = if word {
            prev_word_start(&self.buffer, clamped)
        } else {
            clamped.saturating_sub(1)
        };
        // Чип проходится одним шагом: встать внутрь него нельзя.
        if let Some((start, _)) = self.chip_around(self.cursor) {
            self.cursor = start;
        }
    }

    /// Move the cursor right by one character, or one word when `word` is set.
    pub fn move_right(&mut self, extend: bool, word: bool) {
        self.anchor_for_move(extend);
        let char_count = self.char_count();
        self.cursor = if word {
            next_word_end(&self.buffer, self.cursor)
        } else if self.cursor < char_count {
            self.cursor + 1
        } else {
            self.cursor
        };
        if let Some((_, end)) = self.chip_around(self.cursor) {
            self.cursor = end;
        }
    }

    /// Move the cursor to the start of the buffer.
    pub fn move_home(&mut self, extend: bool) {
        self.anchor_for_move(extend);
        self.cursor = 0;
    }

    /// Move the cursor to the end of the buffer.
    pub fn move_end(&mut self, extend: bool) {
        self.anchor_for_move(extend);
        self.cursor = self.char_count();
    }

    /// Select the entire buffer.
    pub fn select_all(&mut self) {
        self.selection_anchor = Some(0);
        self.cursor = self.char_count();
    }

    /// Выйти из листания истории после отправки: отложенный черновик устарел,
    /// и Ctrl+↓ не должен вернуть его вместе со старыми файлами.
    pub fn end_recall(&mut self) {
        self.history_index = None;
        self.unsent.clear();
        *self.unsent_chips = Default::default();
    }

    /// Recall the previous (older) history entry. On first recall the current
    /// buffer is stashed in `unsent`.
    pub fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let idx = match self.history_index {
            None => {
                self.unsent = self.buffer.clone();
                // Чипы черновика ждут возврата: текст из истории с таким же
                // `[📎 a.pdf]` не должен подхватить чужой файл.
                *self.unsent_chips = (
                    std::mem::take(&mut self.pastes),
                    std::mem::take(&mut self.file_chips),
                );
                Some(self.history.len() - 1)
            }
            Some(i) if i > 0 => Some(i - 1),
            _ => None,
        };
        if let Some(i) = idx {
            self.buffer = self.history[i].clone();
            self.cursor = self.char_count();
            self.selection_anchor = None;
            self.pastes.clear();
            // Брошенное поверх записи из истории к соседней записи не переезжает.
            self.file_chips.clear();
            self.history_index = Some(i);
        }
    }

    /// Recall the next (newer) history entry, restoring the stashed `unsent`
    /// buffer once past the most recent entry.
    pub fn history_next(&mut self) {
        let next = self.history_index.map(|i| i + 1);
        match next {
            Some(i) if i < self.history.len() => {
                self.buffer = self.history[i].clone();
                self.cursor = self.char_count();
                self.history_index = Some(i);
            }
            _ => {
                self.buffer = std::mem::take(&mut self.unsent);
                self.cursor = self.char_count();
                self.history_index = None;
                (self.pastes, self.file_chips) = *std::mem::take(&mut self.unsent_chips);
                self.selection_anchor = None;
                return;
            }
        }
        self.selection_anchor = None;
        self.pastes.clear();
    }
}

fn char_is_word(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn prev_word_start(s: &str, cursor: usize) -> usize {
    if cursor == 0 {
        return 0;
    }
    let chars: Vec<char> = s.chars().collect();
    let mut i = cursor;
    while i > 0 && chars[i - 1].is_whitespace() {
        i -= 1;
    }
    if i == 0 {
        return 0;
    }
    let word = char_is_word(chars[i - 1]);
    while i > 0 && char_is_word(chars[i - 1]) == word && !chars[i - 1].is_whitespace() {
        i -= 1;
    }
    i
}

fn next_word_end(s: &str, cursor: usize) -> usize {
    let total = s.chars().count();
    if cursor >= total {
        return total;
    }
    let chars: Vec<char> = s.chars().collect();
    let mut i = cursor;
    while i < total && chars[i].is_whitespace() {
        i += 1;
    }
    if i >= total {
        return total;
    }
    let word = char_is_word(chars[i]);
    while i < total && !chars[i].is_whitespace() && char_is_word(chars[i]) == word {
        i += 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(buffer: &str, cursor: usize) -> InputState {
        InputState {
            buffer: buffer.to_string(),
            cursor,
            ..Default::default()
        }
    }

    #[test]
    fn insert_char_mid_buffer() {
        let mut s = at("ac", 1);
        s.insert_char('b');
        assert_eq!(s.buffer, "abc");
        assert_eq!(s.cursor, 2);
    }

    #[test]
    fn insert_char_replaces_selection() {
        let mut s = at("hello", 5);
        s.selection_anchor = Some(0);
        s.insert_char('X');
        assert_eq!(s.buffer, "X");
        assert_eq!(s.cursor, 1);
        assert_eq!(s.selection_anchor, None);
    }

    #[test]
    fn insert_char_multibyte() {
        // Cursor is a char index; inserting after a 4-byte emoji must not panic.
        let mut s = at("😀b", 1);
        s.insert_char('a');
        assert_eq!(s.buffer, "😀ab");
        assert_eq!(s.cursor, 2);
    }

    #[test]
    fn insert_str_mid_buffer_advances_by_char_count() {
        let mut s = at("ac", 1);
        s.insert_str("XYZ");
        assert_eq!(s.buffer, "aXYZc");
        assert_eq!(s.cursor, 4);
    }

    #[test]
    fn insert_str_replaces_selection() {
        let mut s = at("hello", 5);
        s.selection_anchor = Some(0);
        s.insert_str("hi");
        assert_eq!(s.buffer, "hi");
        assert_eq!(s.cursor, 2);
        assert_eq!(s.selection_anchor, None);
    }

    #[test]
    fn insert_str_multibyte_and_newlines() {
        // Cursor is a char index; a paste with emoji + newline must count chars,
        // not bytes, and keep the newline in the buffer.
        let mut s = at("😀b", 1);
        s.insert_str("a\nx");
        assert_eq!(s.buffer, "😀a\nxb");
        assert_eq!(s.cursor, 4); // 'a', '\n', 'x' are 3 chars past the emoji
    }

    #[test]
    fn insert_str_empty_is_noop() {
        let mut s = at("ab", 1);
        s.insert_str("");
        assert_eq!(s.buffer, "ab");
        assert_eq!(s.cursor, 1);
    }

    #[test]
    fn insert_paste_collapses_to_chip_and_expands() {
        let mut s = at("hi ", 3);
        s.insert_paste("line one\nline two\nline three".to_string());
        assert_eq!(s.buffer, "hi [Pasted #1, 3 lines]");
        // Cursor sits after the chip; the newlines never entered the buffer.
        assert!(!s.buffer.contains('\n'));
        assert_eq!(s.expanded(), "hi line one\nline two\nline three");
    }

    /// Ctrl+T переводит всё поле или только выделение и не ломает чипы.
    #[test]
    fn switching_the_layout_keeps_chips_and_respects_the_selection() {
        let mut s = at("ghbdtn ", 7);
        s.insert_paste("a\nb".to_string());
        assert!(s.switch_layout());
        assert_eq!(s.buffer, "привет [Pasted #1, 2 lines]");
        assert_eq!(s.expanded(), "привет a\nb");

        let mut s = at("hello ghbdtn", 12);
        s.selection_anchor = Some(6);
        assert!(s.switch_layout());
        assert_eq!(s.buffer, "hello привет");
        assert_eq!((s.selection_anchor, s.cursor), (Some(6), 12));

        assert!(!at("123", 3).switch_layout());
    }

    #[test]
    fn insert_paste_ids_increment_and_both_expand() {
        let mut s = at("", 0);
        s.insert_paste("a\nb".to_string());
        s.insert_str(" and ");
        s.insert_paste("c\nd".to_string());
        assert_eq!(s.buffer, "[Pasted #1, 2 lines] and [Pasted #2, 2 lines]");
        assert_eq!(s.expanded(), "a\nb and c\nd");
    }

    #[test]
    fn expanded_leaves_edited_away_chip_literal() {
        let mut s = at("", 0);
        s.insert_paste("x\ny".to_string());
        // User deletes the chip entirely; expansion has nothing to substitute.
        s.clear_buffer();
        s.insert_str("plain text");
        assert_eq!(s.expanded(), "plain text");
        assert!(s.pastes.is_empty());
    }

    #[test]
    fn history_recall_drops_paste_chips() {
        let mut s = at("draft ", 6);
        s.history = vec!["old".to_string()];
        s.insert_paste("a\nb".to_string());
        assert!(!s.pastes.is_empty());
        s.history_prev();
        assert_eq!(s.buffer, "old");
        assert!(s.pastes.is_empty());
    }

    #[test]
    fn backspace_at_start_is_noop() {
        let mut s = at("hi", 0);
        s.backspace();
        assert_eq!(s.buffer, "hi");
        assert_eq!(s.cursor, 0);
    }

    #[test]
    fn backspace_removes_previous_char() {
        let mut s = at("abc", 2);
        s.backspace();
        assert_eq!(s.buffer, "ac");
        assert_eq!(s.cursor, 1);
    }

    #[test]
    fn backspace_deletes_selection() {
        let mut s = at("abcd", 3);
        s.selection_anchor = Some(1);
        s.backspace();
        assert_eq!(s.buffer, "ad");
        assert_eq!(s.cursor, 1);
        assert_eq!(s.selection_anchor, None);
    }

    #[test]
    fn delete_forward_at_end_is_noop() {
        let mut s = at("hi", 2);
        s.delete_forward();
        assert_eq!(s.buffer, "hi");
    }

    #[test]
    fn delete_forward_removes_char_at_cursor() {
        let mut s = at("abc", 1);
        s.delete_forward();
        assert_eq!(s.buffer, "ac");
        assert_eq!(s.cursor, 1);
    }

    #[test]
    fn move_left_clamps_and_clears_selection() {
        let mut s = at("ab", 0);
        s.selection_anchor = Some(2);
        s.move_left(false, false);
        assert_eq!(s.cursor, 0); // saturating
        assert_eq!(s.selection_anchor, None);
    }

    #[test]
    fn move_right_word_jumps_to_word_end() {
        let mut s = at("foo bar", 0);
        s.move_right(false, true);
        assert_eq!(s.cursor, 3); // end of "foo"
    }

    #[test]
    fn move_left_word_jumps_to_word_start() {
        let mut s = at("foo bar", 7);
        s.move_left(false, true);
        assert_eq!(s.cursor, 4); // start of "bar"
    }

    #[test]
    fn shift_move_sets_then_keeps_anchor() {
        let mut s = at("hello", 5);
        s.move_left(true, false);
        assert_eq!(s.selection_anchor, Some(5)); // anchored at original cursor
        assert_eq!(s.cursor, 4);
        s.move_left(true, false);
        assert_eq!(s.selection_anchor, Some(5)); // anchor preserved
        assert_eq!(s.cursor, 3);
    }

    #[test]
    fn select_all_and_home_end() {
        let mut s = at("hello", 2);
        s.select_all();
        assert_eq!(s.selection_anchor, Some(0));
        assert_eq!(s.cursor, 5);
        s.move_home(false);
        assert_eq!(s.cursor, 0);
        assert_eq!(s.selection_anchor, None);
        s.move_end(false);
        assert_eq!(s.cursor, 5);
    }

    #[test]
    fn history_recall_cycles_and_restores_unsent() {
        let mut s = at("draft", 5);
        s.history = vec!["first".to_string(), "second".to_string()];

        s.history_prev(); // stash "draft", recall newest "second"
        assert_eq!(s.buffer, "second");
        assert_eq!(s.history_index, Some(1));
        assert_eq!(s.unsent, "draft");

        s.history_prev(); // older
        assert_eq!(s.buffer, "first");
        assert_eq!(s.history_index, Some(0));

        s.history_next(); // back to "second"
        assert_eq!(s.buffer, "second");
        assert_eq!(s.history_index, Some(1));

        s.history_next(); // past newest → restore the stashed draft
        assert_eq!(s.buffer, "draft");
        assert_eq!(s.history_index, None);
    }

    #[test]
    fn history_prev_on_empty_is_noop() {
        let mut s = at("x", 1);
        s.history_prev();
        assert_eq!(s.buffer, "x");
        assert_eq!(s.history_index, None);
    }

    fn attached(name: &str) -> crate::provider::AttachedFile {
        crate::provider::AttachedFile {
            display_name: name.to_string(),
            path: format!("/docs/{name}"),
            size: 1,
            is_image: false,
        }
    }

    /// До пяти файлов — по чипу с именем; в тексте только имена, пути — в чипах.
    #[test]
    fn dropped_files_become_one_chip_each() {
        let mut s = InputState::default();
        s.insert_str("see ");
        s.insert_files(vec![attached("a.pdf"), attached("b.png")]);
        assert_eq!(s.buffer, "see [📎 a.pdf] [📎 b.png] ");
        let paths: Vec<String> = s.chip_files().into_iter().map(|f| f.path).collect();
        assert_eq!(paths, vec!["/docs/a.pdf", "/docs/b.png"]);
    }

    #[test]
    fn more_than_five_dropped_files_become_one_counter_chip() {
        let mut s = InputState::default();
        s.insert_files((0..7).map(|i| attached(&format!("{i}.png"))).collect());
        assert_eq!(s.buffer, "[📎 7 files] ");
        assert_eq!(s.chip_files().len(), 7);
    }

    /// Backspace после чипа и Delete перед ним стирают его целиком, и файл
    /// больше не уходит; обычный текст стирается по знаку, как раньше.
    #[test]
    fn a_chip_is_deleted_whole_and_its_files_drop_out() {
        let mut s = InputState::default();
        s.insert_files(vec![attached("a.pdf")]);
        s.backspace(); // пробел после чипа
        s.backspace(); // сам чип
        assert_eq!(s.buffer, "");
        assert!(s.chip_files().is_empty());

        let mut s = InputState::default();
        s.insert_files(vec![attached("a.pdf")]);
        s.insert_str("tail");
        s.move_home(false);
        s.delete_forward();
        assert_eq!(s.buffer, " tail");
        s.move_end(false);
        s.backspace();
        assert_eq!(s.buffer, " tai", "plain text still goes one char at a time");
    }

    /// Одноимённые файлы из разных папок получают разные чипы: стёртый
    /// один не тянет за собой другой.
    #[test]
    fn same_named_files_get_distinct_chips() {
        let mut s = InputState::default();
        let mut other = attached("a.pdf");
        other.path = "/other/a.pdf".to_string();
        s.insert_files(vec![attached("a.pdf"), other]);
        assert_eq!(s.buffer, "[📎 a.pdf] [📎 a.pdf #2] ");
        s.backspace();
        s.backspace();
        let paths: Vec<String> = s.chip_files().into_iter().map(|f| f.path).collect();
        assert_eq!(paths, vec!["/docs/a.pdf"]);
    }

    #[test]
    fn a_paste_chip_is_also_deleted_whole() {
        let mut s = InputState::default();
        s.insert_paste(
            "one
two"
            .to_string(),
        );
        s.backspace();
        assert_eq!(s.buffer, "");
    }

    /// Стрелка проходит чип одним шагом, а ввод никогда не попадает внутрь.
    #[test]
    fn the_cursor_never_stops_inside_a_chip() {
        let mut s = InputState::default();
        s.insert_str("я ");
        s.insert_files(vec![attached("a.pdf")]);
        s.move_left(false, false); // с конца: пробел
        s.move_left(false, false); // через весь чип
        assert_eq!(s.cursor, 2);
        s.move_right(false, false);
        assert_eq!(s.cursor, 2 + "[📎 a.pdf]".chars().count());
        s.cursor = 4; // как если бы курсор поставили внутрь
        s.insert_char('x');
        assert!(s.buffer.contains("[📎 a.pdf]x"), "{}", s.buffer);
        assert_eq!(s.chip_files().len(), 1);
    }

    /// Выделение, задевшее край чипа, стирает его целиком; Backspace внутри —
    /// тоже целиком, после многобайтового текста курсор не съезжает.
    #[test]
    fn a_partial_selection_or_backspace_inside_removes_the_whole_chip() {
        let mut s = InputState::default();
        s.insert_str("привет ");
        s.insert_files(vec![attached("a.pdf")]);
        s.insert_str("пока");
        s.selection_anchor = Some(9); // внутри чипа
        s.cursor = s.buffer.chars().count() - 2;
        s.delete_selection();
        assert_eq!(s.buffer, "привет ка");
        assert!(s.chip_files().is_empty());

        let mut s = InputState::default();
        s.insert_str("привет ");
        s.insert_files(vec![attached("a.pdf")]);
        s.cursor = 10;
        s.backspace();
        assert_eq!(s.buffer, "привет  ");
        assert_eq!(s.cursor, 7);
    }

    /// Листание истории не теряет чипы черновика и не приписывает их файл
    /// тексту из истории с таким же `[📎 a.pdf]`.
    #[test]
    fn history_recall_keeps_draft_chips_aside() {
        let mut s = InputState {
            history: vec!["old [📎 a.pdf]".to_string()],
            ..InputState::default()
        };
        s.insert_files(vec![attached("a.pdf")]);
        s.history_prev();
        assert_eq!(s.buffer, "old [📎 a.pdf]");
        assert!(s.chip_files().is_empty(), "recalled text owns no file");
        s.history_next();
        assert_eq!(s.chip_files().len(), 1, "the draft chip is back");
    }

    /// Счётчик — на сообщение: вторая порция, перевалившая за пять, сливается
    /// с уже стоящими чипами в один.
    #[test]
    fn a_second_drop_past_five_merges_into_one_counter() {
        let mut s = InputState::default();
        s.insert_str("see ");
        s.insert_files((0..3).map(|i| attached(&format!("{i}.png"))).collect());
        s.insert_files((3..6).map(|i| attached(&format!("{i}.png"))).collect());
        assert_eq!(s.buffer, "see [📎 6 files] ");
        assert_eq!(s.chip_files().len(), 6);
    }

    /// Команде чип отдаётся путём в кавычках: `/attach x [📎 a.pdf]` работает.
    #[test]
    fn a_command_sees_chips_as_quoted_paths() {
        let mut s = InputState::default();
        s.insert_str("/attach ");
        s.insert_files(vec![attached("a.pdf")]);
        assert_eq!(
            s.with_chip_paths(s.buffer.trim()),
            "/attach \"/docs/a.pdf\""
        );
    }

    /// Файл, брошенный поверх записи из истории, к соседней записи не переезжает,
    /// а после отправки Ctrl+Down не возвращает старый черновик.
    #[test]
    fn history_does_not_leak_chips_between_entries_or_after_submit() {
        let mut s = InputState {
            history: vec!["one [📎 a.pdf]".to_string(), "two [📎 a.pdf]".to_string()],
            ..InputState::default()
        };
        s.history_prev();
        s.insert_files(vec![attached("a.pdf")]);
        s.history_prev();
        assert_eq!(s.buffer, "one [📎 a.pdf]");
        assert!(s.chip_files().is_empty());

        let mut s = InputState::default();
        s.history.push("old".to_string());
        s.insert_files(vec![attached("draft.pdf")]);
        s.history_prev();
        s.clear_buffer();
        s.end_recall();
        s.history_next();
        assert_eq!(s.buffer, "");
        assert!(
            s.chip_files().is_empty(),
            "the stale draft chip must not return"
        );
    }

    #[test]
    fn a_newline_never_splits_a_chip() {
        let mut s = InputState::default();
        s.insert_files(vec![attached("a.pdf")]);
        s.cursor = 3;
        s.insert_newline();
        assert!(s.buffer.starts_with("[📎 a.pdf]\n"), "{:?}", s.buffer);
        assert_eq!(s.chip_files().len(), 1);
    }

    #[test]
    fn restored_text_goes_below_what_was_typed_and_moves_the_cursor_to_the_end() {
        let mut input = InputState::default();
        input.buffer = "typed".to_string();
        input.cursor = 5;
        input.append_restored("first\nsecond", Vec::new());
        assert_eq!(input.buffer, "typed\nfirst\nsecond");
        assert_eq!(input.cursor, input.buffer.chars().count());
    }

    #[test]
    fn restoring_into_an_empty_input_adds_no_leading_newline() {
        let mut input = InputState::default();
        input.append_restored("only", Vec::new());
        assert_eq!(input.buffer, "only");
        input.append_restored("", Vec::new());
        assert_eq!(input.buffer, "only");
    }
}
