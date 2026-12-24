//! The wheel scrolls the page or moves the cursor of a list. A click opens a row, and dragging
//! selects text ([`super::selection`]).
//!
//! The rows come from the last frame ([`AttachState::last_rows`]), so drawing never depends on
//! event handling.

use super::*;
use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

/// Rows per wheel step.
const WHEEL_STEP: isize = 3;

impl AttachState {
    /// Scrolls the conversation. Going up stops following new text, reaching the end follows
    /// it again.
    pub(crate) fn scroll_chat_by(&mut self, delta: isize) {
        self.scroll = self
            .scroll
            .saturating_add_signed(delta)
            .min(self.last_max_scroll);
        self.auto_scroll = self.scroll >= self.last_max_scroll;
        self.dirty = true;
    }
}

pub(crate) fn handle_mouse_event(
    state: &mut AttachState,
    mouse: MouseEvent,
    writer: &mut LocalStream,
) {
    if state.login.is_some() || state.question.is_some() {
        return;
    }
    let delta = match mouse.kind {
        MouseEventKind::ScrollUp => -1isize,
        MouseEventKind::ScrollDown => 1,
        MouseEventKind::Down(MouseButton::Left) => {
            state.press_text(mouse.column, mouse.row);
            state.dirty = true;
            return;
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            state.drag_text(mouse.column, mouse.row);
            state.dirty = true;
            return;
        }
        MouseEventKind::Up(MouseButton::Left) => {
            state.dirty = true;
            match state.release_text() {
                Some(text) => {
                    state.banner = Some(match copy_to_clipboard(&text) {
                        Ok(_) => "Copied".to_owned(),
                        Err(err) => format!("The text could not be copied: {err}"),
                    });
                }
                None => click(state, &mouse, writer),
            }
            return;
        }
        _ => return,
    };
    match state.screen {
        Screen::Chat => state.scroll_chat_by(delta * WHEEL_STEP),
        Screen::Changes => {
            state.change_scroll = state
                .change_scroll
                .saturating_add_signed(delta * WHEEL_STEP);
        }
        Screen::Page
            if state
                .page
                .as_ref()
                .is_some_and(|page| page.reading.is_some()) =>
        {
            if let Some(page) = state.page.as_mut() {
                // A discussion stands at its end and counts from there.
                let step = if page.kind == PageKind::Rooms {
                    -delta
                } else {
                    delta
                };
                page.scroll = page.scroll.saturating_add_signed(step * WHEEL_STEP);
            }
        }
        Screen::Sessions | Screen::Agents | Screen::Page => {
            state.list_sel = state.list_sel.saturating_add_signed(delta);
        }
        Screen::Help => state.list_top = state.list_top.saturating_add_signed(delta),
    }
    state.dirty = true;
}

/// Opens the row under the pointer.
fn click(state: &mut AttachState, mouse: &MouseEvent, writer: &mut LocalStream) {
    let form = state.page.as_ref().is_some_and(|page| page.form.is_some());
    if state.screen == Screen::Page && form {
        // A form on top of the list takes no clicks.
        return;
    }
    // On the Changes page the list of files stands left of the text.
    let in_text = state
        .text_area
        .is_some_and(|area| state.screen == Screen::Changes && mouse.column >= area.left);
    let hit = state.last_rows.iter().find(|(y, _)| *y == mouse.row);
    if let Some(&(_, idx)) = hit.filter(|_| !in_text) {
        state.list_sel = idx;
        open_list_entry(state, idx, writer);
    }
}
