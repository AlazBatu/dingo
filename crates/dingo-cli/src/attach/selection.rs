//! Selecting text with the mouse. Releasing the button copies it.
//!
//! The TUI takes the mouse for the wheel and for clicks, so the terminal cannot select by itself.
//! Doing it here also leaves out what is not part of the text: lanes, names and line numbers.

use super::*;
use unicode_width::UnicodeWidthChar;

/// The part of the window whose text can be selected, as the last frame drew it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct TextArea {
    pub(crate) top: u16,
    /// First row below the text.
    pub(crate) bottom: u16,
    /// Column where the text starts.
    pub(crate) left: u16,
    /// Row of the whole text that stands at `top`.
    pub(crate) first: usize,
}

/// A place in the whole text, so that a selection stays on its words while the text scrolls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Place {
    pub(crate) row: usize,
    pub(crate) column: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Selection {
    pub(crate) from: Place,
    pub(crate) to: Place,
    /// The button is still down.
    pub(crate) dragging: bool,
}

impl Selection {
    /// Start and end in reading order.
    fn ends(&self) -> (Place, Place) {
        (self.from.min(self.to), self.from.max(self.to))
    }

    /// Selected columns of `row`, both included.
    fn columns(&self, row: usize) -> Option<(u16, u16)> {
        let (start, end) = self.ends();
        (start.row..=end.row).contains(&row).then_some((
            if row == start.row { start.column } else { 0 },
            if row == end.row { end.column } else { u16::MAX },
        ))
    }
}

/// One row of the whole text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct TextRow {
    pub(crate) text: String,
    /// The row goes on where the one above was too long for the window.
    pub(crate) wrapped: bool,
}

/// The characters of `text` that touch the columns `from..=to`.
fn slice_columns(text: &str, from: u16, to: u16) -> String {
    let mut column = 0u16;
    text.chars()
        .filter(|&ch| {
            let start = column;
            column = column.saturating_add(UnicodeWidthChar::width(ch).unwrap_or(0) as u16);
            // A character without width belongs to the one before it.
            start <= to && column.max(start + 1) > from
        })
        .collect()
}

/// Joins the selected rows as they were written: a line the window wrapped is one line again.
fn selected_text(selection: &Selection, row_at: impl Fn(usize) -> Option<TextRow>) -> String {
    let (start, end) = selection.ends();
    let mut out = String::new();
    for row in start.row..=end.row {
        let (Some(line), Some((from, to))) = (row_at(row), selection.columns(row)) else {
            continue;
        };
        let part = slice_columns(&line.text, from, to);
        let part = part.trim_end();
        if row > start.row {
            if line.wrapped {
                let part = part.trim_start();
                if !part.is_empty() && !out.ends_with(' ') {
                    out.push(' ');
                }
                out.push_str(part);
                continue;
            }
            out.push('\n');
        }
        out.push_str(part);
    }
    out.trim_matches('\n').to_owned()
}

/// Columns of the word or path around `column`, both included. The mark that ends a sentence
/// is not part of it.
fn word_at(text: &str, column: u16) -> Option<(u16, u16)> {
    let mut at = 0u16;
    let cells: Vec<(char, u16, u16)> = text
        .chars()
        .map(|ch| {
            let start = at;
            at += UnicodeWidthChar::width(ch).unwrap_or(0) as u16;
            (ch, start, at.max(start + 1) - 1)
        })
        .collect();
    let splits = |ch: char| ch.is_whitespace() || "()[]{}<>\"'`,;│".contains(ch);
    cells.split(|(ch, ..)| splits(*ch)).find_map(|word| {
        let (first, last) = (word.first()?, word.last()?);
        if !(first.1..=last.2).contains(&column) {
            return None;
        }
        let end = word.iter().rposition(|(ch, ..)| !".:!?".contains(*ch));
        Some((first.1, end.map_or(last.2, |idx| word[idx].2)))
    })
}

impl AttachState {
    /// The place in the text under the pointer. Outside the text it is the nearest one.
    fn place_at(&self, column: u16, row: u16) -> Option<Place> {
        let area = self.text_area?;
        let last = area
            .bottom
            .checked_sub(1)
            .filter(|last| *last >= area.top)?;
        Some(Place {
            row: area.first + usize::from(row.clamp(area.top, last) - area.top),
            column: column.saturating_sub(area.left),
        })
    }

    /// Row `row` of the whole text on the open screen.
    fn text_row(&self, row: usize) -> Option<TextRow> {
        let area = self.text_area?;
        if self.screen == Screen::Chat {
            if let Some(cache) = self
                .render_cache
                .as_ref()
                .filter(|_| !self.new_session_draft)
            {
                if let Some(line) = cache.lines.get(row) {
                    let whole: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
                    return Some(TextRow {
                        text: slice_columns(&whole, area.left, u16::MAX),
                        wrapped: cache.wrapped.contains(&row),
                    });
                }
            }
        }
        if self.screen == Screen::Changes {
            let diff = self.diffs.get(&self.selected_run_id()?)?;
            let file = parse_diff(diff).into_iter().nth(self.change_file)?;
            return file.lines.into_iter().nth(row).map(|line| TextRow {
                text: line.text,
                wrapped: false,
            });
        }
        // Everything else is as long as the window.
        let y = usize::from(area.top) + row.checked_sub(area.first)?;
        let text = self.last_screen.get(y)?;
        Some(TextRow {
            text: slice_columns(text, area.left, u16::MAX),
            wrapped: false,
        })
    }

    /// The button went down. Returns whether that was the second click on the same place.
    pub(crate) fn press_text(&mut self, column: u16, row: u16) -> bool {
        const DOUBLE: Duration = Duration::from_millis(400);
        let double = self
            .last_press
            .is_some_and(|(at, place)| at.elapsed() < DOUBLE && place == (column, row));
        self.last_press = Some((Instant::now(), (column, row)));
        self.selection = None;
        let inside = self
            .text_area
            .is_some_and(|area| (area.top..area.bottom).contains(&row));
        let Some(place) = self.place_at(column, row).filter(|_| inside) else {
            return false;
        };
        let word = self
            .text_row(place.row)
            .filter(|_| double)
            .and_then(|line| word_at(&line.text, place.column));
        let (from, to) = word.unwrap_or((place.column, place.column));
        self.selection = Some(Selection {
            from: Place {
                column: from,
                ..place
            },
            to: Place {
                column: to,
                ..place
            },
            dragging: true,
        });
        word.is_some()
    }

    /// The pointer moved with the button down. At the edge the text scrolls along.
    pub(crate) fn drag_text(&mut self, column: u16, row: u16) {
        let Some(area) = self.text_area.filter(|_| self.selection.is_some()) else {
            return;
        };
        let step = if row < area.top {
            -1
        } else if row >= area.bottom {
            1
        } else {
            0
        };
        if step != 0 {
            match self.screen {
                Screen::Chat => self.scroll_chat_by(step),
                Screen::Changes => {
                    self.change_scroll = self.change_scroll.saturating_add_signed(step);
                }
                _ => {}
            }
        }
        let Some(place) = self.place_at(column, row) else {
            return;
        };
        if let Some(selection) = self.selection.as_mut().filter(|s| s.dragging) {
            selection.to = place;
        }
    }

    /// The button went up. Returns the selected text, or nothing after a plain click.
    pub(crate) fn release_text(&mut self) -> Option<String> {
        let selection = self.selection.as_mut()?;
        selection.dragging = false;
        let selection = *selection;
        if selection.from == selection.to {
            self.selection = None;
            return None;
        }
        let text = selected_text(&selection, |row| self.text_row(row));
        if text.trim().is_empty() {
            self.selection = None;
            return None;
        }
        Some(text)
    }

    /// Marks the selection in the finished frame, and keeps what the frame says.
    pub(crate) fn finish_frame(&mut self, buf: &mut ratatui::buffer::Buffer) {
        let area = buf.area;
        self.last_screen = (0..area.height)
            .map(|y| {
                let mut skip = 0;
                (0..area.width)
                    .filter_map(|x| {
                        // The cell after a wide character is only its second half.
                        if skip > 0 {
                            skip -= 1;
                            return None;
                        }
                        let symbol = buf[(x, y)].symbol();
                        skip = unicode_width::UnicodeWidthStr::width(symbol).saturating_sub(1);
                        Some(symbol)
                    })
                    .collect()
            })
            .collect();
        let (Some(text), Some(selection)) = (self.text_area, self.selection) else {
            return;
        };
        if selection.from == selection.to {
            return;
        }
        for y in text.top..text.bottom.min(area.height) {
            let row = text.first + usize::from(y - text.top);
            let Some((from, to)) = selection.columns(row) else {
                continue;
            };
            let line = self.last_screen[usize::from(y)].trim_end();
            let end = unicode_width::UnicodeWidthStr::width(line) as u16;
            let from = text.left.saturating_add(from);
            let to = text.left.saturating_add(to).saturating_add(1).min(end);
            if from < to {
                let marked = Rect::new(from, y, to - from, 1);
                buf.set_style(marked, Style::default().add_modifier(Modifier::REVERSED));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place(row: usize, column: u16) -> Place {
        Place { row, column }
    }

    #[test]
    fn a_wrapped_line_is_copied_as_one_line() {
        let rows = [
            ("The provider took a job off", false),
            ("the queue before it sent it.", true),
            ("", false),
            ("• next", false),
        ];
        let row_at = |row: usize| {
            rows.get(row).map(|(text, wrapped)| TextRow {
                text: (*text).to_owned(),
                wrapped: *wrapped,
            })
        };
        let mut selection = Selection {
            from: place(0, 4),
            to: place(3, 80),
            dragging: false,
        };
        let text = "provider took a job off the queue before it sent it.\n\n• next";
        assert_eq!(selected_text(&selection, row_at), text);
        // Dragging upwards selects the same.
        std::mem::swap(&mut selection.from, &mut selection.to);
        assert_eq!(selected_text(&selection, row_at), text);
    }

    #[test]
    fn columns_count_cells_not_letters() {
        assert_eq!(slice_columns("çığ 日本 x", 4, 7), "日本");
        assert_eq!(slice_columns("çığ 日本 x", 5, 5), "日");
        assert_eq!(slice_columns("abc", 1, 1), "b");
        assert_eq!(slice_columns("abc", 9, 12), "");
    }

    #[test]
    fn a_double_click_takes_the_whole_path() {
        let text = "see (src/queue.py) now";
        assert_eq!(word_at(text, 8), Some((5, 16)));
        assert_eq!(word_at(text, 20), Some((19, 21)));
        assert_eq!(word_at(text, 3), None);
        assert_eq!(word_at("in src/queue.py. The", 5), Some((3, 14)));
        assert_eq!(word_at("日本 x", 1), Some((0, 3)));
    }
}
