//! The wheel scrolls the page or moves the cursor of a list. A click opens a row.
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
    if state.select_mode || state.login.is_some() || state.question.is_some() {
        return;
    }
    let delta = match mouse.kind {
        MouseEventKind::ScrollUp => -1isize,
        MouseEventKind::ScrollDown => 1,
        MouseEventKind::Down(MouseButton::Left) => {
            let hit = state.last_rows.iter().find(|(y, _)| *y == mouse.row);
            if let Some(&(_, idx)) = hit {
                // A form on top of the list takes no clicks.
                if state.page.as_ref().is_some_and(|page| page.form.is_some())
                    && state.screen == Screen::Page
                {
                    return;
                }
                state.list_sel = idx;
                open_list_entry(state, idx, writer);
            }
            state.dirty = true;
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
                page.scroll = page.scroll.saturating_add_signed(delta * WHEEL_STEP);
            }
        }
        Screen::Sessions | Screen::Agents | Screen::Page => {
            state.list_sel = state.list_sel.saturating_add_signed(delta);
        }
        Screen::Help => state.list_top = state.list_top.saturating_add_signed(delta),
    }
    state.dirty = true;
}
