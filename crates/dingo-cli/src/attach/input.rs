//! Editable text field with a grapheme-aware cursor, shared by the chat, subagent and
//! Sessions search inputs.
//!
//! The cursor is a byte offset that always sits on a grapheme boundary, so multi-byte
//! UTF-8 (Turkish combining marks, emoji) never gets sliced in half. Wrapped screen
//! positions come from a port of ratatui's `WordWrapper`, which keeps the terminal cursor
//! aligned with what `Paragraph` renders in the message box.

use std::collections::VecDeque;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct TextInput {
    text: String,
    /// Byte offset into `text`, always on a grapheme boundary.
    cursor: usize,
}

impl TextInput {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Replaces the contents and parks the cursor at the end.
    pub(crate) fn set_text(&mut self, text: impl Into<String>) {
        self.text = text.into();
        self.cursor = self.text.len();
    }

    /// Takes the contents out (for sending) and resets the field.
    pub(crate) fn take(&mut self) -> String {
        self.cursor = 0;
        std::mem::take(&mut self.text)
    }

    pub(crate) fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.text
    }

    /// Byte offset of the cursor; use [`Self::cursor_line_col`] for screen coordinates.
    pub(crate) fn cursor(&self) -> usize {
        self.cursor
    }

    pub(crate) fn insert_char(&mut self, ch: char) {
        let mut buf = [0u8; 4];
        self.insert_str(ch.encode_utf8(&mut buf));
    }

    /// Inserts `s` at the cursor. Line breaks stay; a tab becomes spaces, which a terminal can
    /// place.
    pub(crate) fn insert_str(&mut self, s: &str) {
        let cleaned = s
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .replace('\t', "    ");
        self.text.insert_str(self.cursor, &cleaned);
        self.cursor += cleaned.len();
    }

    /// Deletes the grapheme before the cursor. Returns whether anything changed.
    pub(crate) fn backspace(&mut self) -> bool {
        let start = prev_boundary(&self.text, self.cursor);
        if start == self.cursor {
            return false;
        }
        self.text.replace_range(start..self.cursor, "");
        self.cursor = start;
        true
    }

    /// Deletes the grapheme after the cursor (`Delete`). Returns whether anything changed.
    pub(crate) fn delete(&mut self) -> bool {
        let end = next_boundary(&self.text, self.cursor);
        if end == self.cursor {
            return false;
        }
        self.text.replace_range(self.cursor..end, "");
        true
    }

    pub(crate) fn move_left(&mut self) {
        self.cursor = prev_boundary(&self.text, self.cursor);
    }

    pub(crate) fn move_right(&mut self) {
        self.cursor = next_boundary(&self.text, self.cursor);
    }

    pub(crate) fn move_home(&mut self) {
        self.cursor = 0;
    }

    pub(crate) fn move_end(&mut self) {
        self.cursor = self.text.len();
    }

    /// `Alt+←`: jumps to the start of the previous word (skipping trailing spaces).
    pub(crate) fn move_word_left(&mut self) {
        let mut idx = self.cursor;
        while idx > 0 {
            let (start, ch) = prev_char(&self.text, idx);
            if is_word_char(ch) {
                break;
            }
            idx = start;
        }
        while idx > 0 {
            let (start, ch) = prev_char(&self.text, idx);
            if !is_word_char(ch) {
                break;
            }
            idx = start;
        }
        self.cursor = idx;
    }

    /// `Alt+→`: jumps past the end of the next word.
    pub(crate) fn move_word_right(&mut self) {
        let mut idx = self.cursor;
        while idx < self.text.len() {
            let (next, ch) = next_char(&self.text, idx);
            if is_word_char(ch) {
                break;
            }
            idx = next;
        }
        while idx < self.text.len() {
            let (next, ch) = next_char(&self.text, idx);
            if !is_word_char(ch) {
                break;
            }
            idx = next;
        }
        self.cursor = idx;
    }

    /// `Ctrl+W`: deletes the whitespace and word before the cursor.
    pub(crate) fn delete_word_before(&mut self) -> bool {
        let end = self.cursor;
        self.move_word_left();
        let start = self.cursor;
        if start == end {
            return false;
        }
        self.text.replace_range(start..end, "");
        true
    }

    /// `Ctrl+U`: deletes everything before the cursor.
    pub(crate) fn delete_to_start(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        self.text.replace_range(..self.cursor, "");
        self.cursor = 0;
        true
    }

    /// Whether the text wraps onto more than one visual line at `width` columns.
    ///
    /// Callers rely on [`Self::move_line_up`]/[`Self::move_line_down`] returning `false` at the
    /// edges instead, so this helper is only used by tests today.
    #[cfg(test)]
    pub(crate) fn is_multiline(&self, width: usize) -> bool {
        wrapped_line_count(&self.text, width) > 1
    }

    /// Wrapped `(row, column)` of the cursor; both zero-based inside the text area.
    ///
    /// View code renders the cursor through [`wrapped_cursor_position`] directly, so this
    /// helper only exists for tests today.
    #[cfg(test)]
    pub(crate) fn cursor_line_col(&self, width: usize) -> (usize, usize) {
        wrapped_cursor_position(&self.text, self.cursor, width)
    }

    /// Moves the cursor one visual line up, keeping the column when possible.
    /// Returns `false` when already on the first line (so callers can fall back to history).
    pub(crate) fn move_line_up(&mut self, width: usize) -> bool {
        let lines = wrap_lines(&self.text, width);
        let (row, col) = cursor_line_col_in(&lines, self.cursor);
        if row == 0 {
            return false;
        }
        self.cursor = byte_at_column(&lines[row - 1], col);
        true
    }

    /// Moves the cursor one visual line down. Returns `false` on the last line.
    pub(crate) fn move_line_down(&mut self, width: usize) -> bool {
        let lines = wrap_lines(&self.text, width);
        let (row, col) = cursor_line_col_in(&lines, self.cursor);
        if row + 1 >= lines.len() {
            return false;
        }
        self.cursor = byte_at_column(&lines[row + 1], col);
        true
    }
}

impl std::fmt::Display for TextInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl std::ops::Deref for TextInput {
    type Target = str;

    fn deref(&self) -> &str {
        &self.text
    }
}

impl AsRef<str> for TextInput {
    fn as_ref(&self) -> &str {
        &self.text
    }
}

impl PartialEq<str> for TextInput {
    fn eq(&self, other: &str) -> bool {
        self.text == other
    }
}

impl PartialEq<&str> for TextInput {
    fn eq(&self, other: &&str) -> bool {
        self.text == *other
    }
}

impl PartialEq<String> for TextInput {
    fn eq(&self, other: &String) -> bool {
        self.text == *other
    }
}

/// One grapheme as it is placed on screen: byte range in the source text plus its width.
#[derive(Debug, Clone, Copy)]
struct WrappedGrapheme {
    start: usize,
    end: usize,
    width: usize,
}

/// One visual line produced by word wrapping.
#[derive(Debug, Clone)]
struct VisualLine {
    graphemes: Vec<WrappedGrapheme>,
    /// Byte anchor for a line with no graphemes (start of its source line).
    anchor: usize,
}

impl VisualLine {
    fn start(&self) -> usize {
        self.graphemes.first().map_or(self.anchor, |g| g.start)
    }

    fn end(&self) -> usize {
        self.graphemes.last().map_or(self.anchor, |g| g.end)
    }

    fn width(&self) -> usize {
        self.graphemes.iter().map(|g| g.width).sum()
    }
}

#[cfg(test)]
/// Number of visual lines `text` occupies when wrapped to `width` columns.
pub(crate) fn wrapped_line_count(text: &str, width: usize) -> usize {
    wrap_lines(text, width).len()
}

/// `text` cut into the rows it takes when wrapped to `width` columns.
pub(crate) fn visual_lines(text: &str, width: usize) -> Vec<String> {
    wrap_lines(text, width)
        .iter()
        .map(|line| text[line.start()..line.end()].to_owned())
        .collect()
}

/// Wrapped `(row, column)` for a byte `cursor` inside `text`.
///
/// Rows and columns come from the same word-wrapping port that mirrors `Paragraph`, so the
/// terminal cursor lands on the glyph the box is about to draw.
pub(crate) fn wrapped_cursor_position(text: &str, cursor: usize, width: usize) -> (usize, usize) {
    let lines = wrap_lines(text, width);
    cursor_line_col_in(&lines, floor_grapheme_boundary(text, cursor))
}

/// Scroll offset that keeps `row` visible inside a `visible`-line window.
pub(crate) fn scroll_for_cursor(row: usize, visible: usize, total: usize) -> usize {
    let visible = visible.max(1);
    let max_scroll = total.saturating_sub(visible);
    row.saturating_add(1)
        .saturating_sub(visible)
        .min(max_scroll)
}

/// Word-wraps `text` exactly like `ratatui`'s `WordWrapper` with `trim: false`.
///
/// `Paragraph` does not expose the wrapped ranges, only their count, so the state machine is
/// ported here to recover where each grapheme lands. Keep it in sync with ratatui 0.29.
fn wrap_lines(text: &str, width: usize) -> Vec<VisualLine> {
    let max = width.max(1);
    let mut out = Vec::new();
    let mut base = 0usize;
    for segment in text.split('\n') {
        process_segment(segment, base, max, &mut out);
        base += segment.len() + 1;
    }
    if out.is_empty() {
        out.push(VisualLine {
            graphemes: Vec::new(),
            anchor: 0,
        });
    }
    out
}

fn process_segment(segment: &str, base: usize, max: usize, out: &mut Vec<VisualLine>) {
    let mut pending_line: Vec<WrappedGrapheme> = Vec::new();
    let mut line_width = 0usize;
    let mut word_width = 0usize;
    let mut whitespace_width = 0usize;
    let mut non_whitespace_previous = false;
    let mut pending_word: Vec<WrappedGrapheme> = Vec::new();
    let mut pending_whitespace: VecDeque<WrappedGrapheme> = VecDeque::new();
    let mut segment_lines: Vec<VisualLine> = Vec::new();
    let anchor = base;

    let push_line =
        |lines: &mut Vec<VisualLine>, graphemes: Vec<WrappedGrapheme>, anchor: usize| {
            lines.push(VisualLine { graphemes, anchor });
        };

    for (offset, grapheme) in segment.grapheme_indices(true) {
        let symbol_width = UnicodeWidthStr::width(grapheme);
        // Ignore symbols wider than the line limit, as `Paragraph` does.
        if symbol_width > max {
            continue;
        }
        let is_whitespace = grapheme.chars().all(char::is_whitespace);
        let word_found = non_whitespace_previous && is_whitespace;
        // With `trim: false`, only the untrimmed overflow rule applies.
        let untrimmed_overflow =
            pending_line.is_empty() && word_width + whitespace_width + symbol_width > max;

        if word_found || untrimmed_overflow {
            pending_line.extend(pending_whitespace.drain(..));
            line_width += whitespace_width;
            pending_line.append(&mut pending_word);
            line_width += word_width;
            pending_whitespace.clear();
            whitespace_width = 0;
            word_width = 0;
        }

        let line_full = line_width >= max;
        let pending_word_overflow =
            symbol_width > 0 && line_width + whitespace_width + word_width >= max;

        if line_full || pending_word_overflow {
            let mut remaining_width = max.saturating_sub(line_width);
            push_line(
                &mut segment_lines,
                std::mem::take(&mut pending_line),
                anchor,
            );
            line_width = 0;
            // Trailing whitespace that no longer fits is dropped, not rendered.
            while let Some(front) = pending_whitespace.front().copied() {
                if front.width > remaining_width {
                    break;
                }
                whitespace_width -= front.width;
                remaining_width -= front.width;
                pending_whitespace.pop_front();
            }
            // The whitespace that caused the wrap does not start the next line.
            if is_whitespace && pending_whitespace.is_empty() {
                continue;
            }
        }

        let range = WrappedGrapheme {
            start: base + offset,
            end: base + offset + grapheme.len(),
            width: symbol_width,
        };
        if is_whitespace {
            whitespace_width += symbol_width;
            pending_whitespace.push_back(range);
        } else {
            word_width += symbol_width;
            pending_word.push(range);
        }
        non_whitespace_previous = !is_whitespace;
    }

    // Trailing parts of the source line.
    if pending_line.is_empty() && pending_word.is_empty() && !pending_whitespace.is_empty() {
        push_line(&mut segment_lines, Vec::new(), anchor);
    }
    pending_line.extend(pending_whitespace.drain(..));
    pending_line.append(&mut pending_word);
    if !pending_line.is_empty() {
        push_line(&mut segment_lines, pending_line, anchor);
    }
    if segment_lines.is_empty() {
        push_line(&mut segment_lines, Vec::new(), anchor);
    }
    out.extend(segment_lines);
}

/// Maps a byte cursor to the visual `(row, column)` it sits on.
fn cursor_line_col_in(lines: &[VisualLine], cursor: usize) -> (usize, usize) {
    // Prefer the line that renders the grapheme starting at the cursor.
    for (row, line) in lines.iter().enumerate() {
        let mut col = 0usize;
        for grapheme in &line.graphemes {
            if grapheme.start == cursor {
                return (row, col);
            }
            col += grapheme.width;
        }
    }
    // Cursor at the end of the text, or before whitespace dropped at a wrap boundary.
    for (row, line) in lines.iter().enumerate() {
        if cursor >= line.end() {
            let next_start = lines.get(row + 1).map(VisualLine::start);
            if next_start.map_or(true, |start| start > cursor) {
                return (row, line.width());
            }
        }
    }
    (lines.len().saturating_sub(1), 0)
}

/// Byte offset closest to `col` display columns on `line`.
fn byte_at_column(line: &VisualLine, col: usize) -> usize {
    let mut width = 0usize;
    for grapheme in &line.graphemes {
        if width + grapheme.width > col {
            return grapheme.start;
        }
        width += grapheme.width;
    }
    line.end()
}

fn floor_grapheme_boundary(text: &str, pos: usize) -> usize {
    let pos = pos.min(text.len());
    let mut boundary = 0usize;
    for (idx, grapheme) in text.grapheme_indices(true) {
        if idx + grapheme.len() > pos {
            break;
        }
        boundary = idx + grapheme.len();
    }
    boundary
}

fn prev_boundary(text: &str, pos: usize) -> usize {
    let pos = floor_grapheme_boundary(text, pos);
    if pos == 0 {
        return 0;
    }
    text[..pos]
        .grapheme_indices(true)
        .next_back()
        .map_or(0, |(idx, _)| idx)
}

fn next_boundary(text: &str, pos: usize) -> usize {
    let pos = floor_grapheme_boundary(text, pos);
    text[pos..]
        .graphemes(true)
        .next()
        .map_or(pos, |grapheme| pos + grapheme.len())
}

fn prev_char(text: &str, idx: usize) -> (usize, char) {
    let ch = text[..idx].chars().next_back().unwrap_or(' ');
    (idx - ch.len_utf8(), ch)
}

fn next_char(text: &str, idx: usize) -> (usize, char) {
    let ch = text[idx..].chars().next().unwrap_or(' ');
    (idx + ch.len_utf8(), ch)
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(text: &str) -> TextInput {
        let mut input = TextInput::new();
        input.set_text(text);
        input
    }

    #[test]
    fn typing_inserts_at_the_cursor() {
        let mut field = input("helo");
        field.move_left();
        field.insert_char('l');
        assert_eq!(field.as_str(), "hello");
        assert_eq!(field.cursor(), 4);
        field.move_home();
        field.insert_str("> ");
        assert_eq!(field.as_str(), "> hello");
        assert_eq!(field.cursor(), 2);
    }

    #[test]
    fn set_text_and_take_park_the_cursor_at_the_end() {
        let mut field = input("old");
        field.move_home();
        field.set_text("brand new");
        assert_eq!(field.cursor(), "brand new".len());
        let taken = field.take();
        assert_eq!(taken, "brand new");
        assert!(field.is_empty());
        assert_eq!(field.cursor(), 0);
    }

    #[test]
    fn grapheme_boundaries_are_never_split() {
        // "e" + combining acute is one grapheme but two chars (5 bytes total).
        let mut field = input("ae\u{301}b");
        assert_eq!(field.cursor(), 5);
        field.move_left();
        assert_eq!(field.cursor(), 4, "cursor before 'b'");
        field.move_left();
        assert_eq!(field.cursor(), 1, "one grapheme left of the accent");
        field.move_right();
        assert_eq!(field.cursor(), 4, "one grapheme right, past the accent");
        assert!(field.backspace());
        assert_eq!(field.as_str(), "ab");
        field.move_home();
        assert!(field.delete());
        assert_eq!(field.as_str(), "b");
    }

    #[test]
    fn word_movement_skips_spaces_and_words() {
        let mut field = input("hello world  foo");
        field.move_word_left();
        assert_eq!(field.cursor(), 13);
        field.move_word_left();
        assert_eq!(field.cursor(), 6);
        field.move_word_left();
        assert_eq!(field.cursor(), 0);
        field.move_word_right();
        assert_eq!(field.cursor(), 5);
        field.move_word_right();
        assert_eq!(field.cursor(), 11);
        field.move_word_right();
        assert_eq!(field.cursor(), 16);
    }

    #[test]
    fn ctrl_w_and_ctrl_u_delete_whole_chunks() {
        let mut field = input("hello world ");
        assert!(field.delete_word_before());
        assert_eq!(field.as_str(), "hello ");
        assert_eq!(field.cursor(), 6);
        assert!(field.delete_to_start());
        assert_eq!(field.as_str(), "");
        assert_eq!(field.cursor(), 0);
        assert!(!field.delete_word_before());
        assert!(!field.delete_to_start());
    }

    #[test]
    fn home_end_and_delete_respect_the_cursor() {
        let mut field = input("abc");
        field.move_home();
        assert!(field.delete());
        assert_eq!(field.as_str(), "bc");
        field.move_end();
        field.insert_char('!');
        assert_eq!(field.as_str(), "bc!");
        assert!(!field.delete(), "nothing after the cursor");
    }

    #[test]
    fn wrapped_cursor_matches_paragraph_wrapping() {
        let text = "hello world foo";
        // Paragraph wraps "hello world" (11 > 10) at the space.
        assert_eq!(wrapped_line_count(text, 10), 2);
        assert_eq!(wrapped_cursor_position(text, 0, 10), (0, 0));
        assert_eq!(wrapped_cursor_position(text, 5, 10), (0, 5));
        assert_eq!(wrapped_cursor_position(text, text.len(), 10), (1, 9));
        // Wide characters count two columns.
        let wide = "日本語";
        assert_eq!(wrapped_cursor_position(wide, wide.len(), 4), (1, 2));
    }

    #[test]
    fn line_movement_keeps_the_column_and_stops_at_the_edges() {
        let mut field = input("hello world foo");
        field.move_end();
        assert!(field.move_line_up(10));
        assert_eq!(field.cursor(), 5, "clamped to the short first line");
        assert!(!field.move_line_up(10), "already on the first line");
        assert!(field.move_line_down(10));
        assert_eq!(field.cursor(), 11, "same column on the second line");
        assert!(!field.move_line_down(10), "last line");
    }

    #[test]
    fn wrapped_line_count_matches_paragraph() {
        use ratatui::widgets::{Paragraph, Wrap};
        let long = "word ".repeat(40);
        let samples: [&str; 7] = [
            "",
            "a",
            "hello world foo",
            &long,
            "日本語 テスト",
            "a\nb",
            "trailing  ",
        ];
        for text in samples {
            for width in [1usize, 2, 5, 10, 20, 80] {
                let expected = Paragraph::new(text)
                    .wrap(Wrap { trim: false })
                    .line_count(width as u16)
                    .max(1);
                assert_eq!(
                    wrapped_line_count(text, width),
                    expected,
                    "text={text:?} width={width}"
                );
            }
        }
    }

    #[test]
    fn multiline_detection_and_scroll_keep_the_cursor_visible() {
        let field = input(&"word ".repeat(40));
        assert!(field.is_multiline(20));
        let (row, _) = field.cursor_line_col(20);
        let total = wrapped_line_count(field.as_str(), 20);
        assert_eq!(scroll_for_cursor(row, 3, total), total - 3);
        assert_eq!(scroll_for_cursor(0, 3, total), 0);
    }
}
