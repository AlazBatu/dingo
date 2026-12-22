//! Mouse support: wheel scrolling per pane and click selection in the Sessions list.
//!
//! Geometry is recorded by [`super::view::draw_attach_ui`] (`last_*_area` fields on
//! [`AttachState`]) and only read here, so drawing never depends on event handling. Every
//! hit-test runs against `Option<Rect>` and returns `None` for hidden panes, and clicking
//! outside a known pane is ignored.

use super::*;
use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

/// Transcript rows scrolled per mouse wheel tick.
pub(crate) const WHEEL_STEP: isize = 3;

/// Which Sessions row a click landed on (index into the visible row list).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionsHit {
    Header(usize),
    Run(usize),
}

/// Height in terminal lines of one Sessions list row (headings are one line, runs two).
fn session_row_height(row: &SessionRow) -> u16 {
    match row {
        SessionRow::Header { .. } => 1,
        SessionRow::Run(_) => 2,
    }
}

/// Maps a click `y` (0 = first content line below the border) to a visible Sessions row.
///
/// `offset` is the first visible item index reported by the last list render, so scrolled
/// lists map correctly. Returns `None` below the last row.
pub(crate) fn session_row_at_y(rows: &[SessionRow], offset: usize, y: u16) -> Option<SessionsHit> {
    let mut row_top = 0u16;
    for (idx, row) in rows.iter().enumerate().skip(offset) {
        let height = session_row_height(row);
        if y < row_top.saturating_add(height) {
            return Some(match row {
                SessionRow::Header { .. } => SessionsHit::Header(idx),
                SessionRow::Run(_) => SessionsHit::Run(idx),
            });
        }
        row_top = row_top.saturating_add(height);
    }
    None
}

/// New transcript offset after one wheel tick: clamped to `0..=max_scroll`, never wrapping.
pub(crate) fn wheel_scroll(scroll: usize, max_scroll: usize, delta: isize) -> usize {
    let next = if delta < 0 {
        scroll.saturating_sub(delta.unsigned_abs())
    } else {
        scroll.saturating_add(delta as usize)
    };
    next.min(max_scroll)
}

impl AttachState {
    /// Scrolls the main transcript by one wheel tick; moving up pauses live follow, and
    /// reaching the bottom again resumes it (same state as `PgUp`/`PgDn`/`End`).
    pub(crate) fn scroll_chat_by(&mut self, delta: isize) {
        self.scroll = wheel_scroll(self.scroll, self.last_max_scroll, delta);
        if delta < 0 {
            self.auto_scroll = false;
        } else if self.scroll >= self.last_max_scroll {
            self.auto_scroll = true;
        }
        self.dirty = true;
    }

    /// Scrolls the subagent transcript by one wheel tick with the same pause/resume rules.
    pub(crate) fn scroll_subagent_by(&mut self, delta: isize) {
        self.subagent_scroll =
            wheel_scroll(self.subagent_scroll, self.subagent_last_max_scroll, delta);
        if delta < 0 {
            self.subagent_auto_scroll = false;
        } else if self.subagent_scroll >= self.subagent_last_max_scroll {
            self.subagent_auto_scroll = true;
            self.subagent_unseen_below = false;
        }
        self.dirty = true;
    }
}

/// `true` when `area` contains the mouse position.
fn hit(area: Option<Rect>, mouse: &MouseEvent) -> bool {
    area.is_some_and(|area| area.contains(Position::new(mouse.column, mouse.row)))
}

/// Handles one crossterm mouse event. Unhandled kinds (move, drag, other buttons) are ignored.
pub(crate) fn handle_mouse_event(
    state: &mut AttachState,
    mouse: MouseEvent,
    writer: &mut LocalStream,
) {
    if state.select_mode
        || state.login.is_some()
        || !state.pending_approvals.is_empty()
        || state.confirm_merge.is_some()
        || state.confirm_delete.is_some()
        || state.confirm_rewind.is_some()
    {
        return;
    }
    match mouse.kind {
        MouseEventKind::ScrollUp => handle_wheel(state, &mouse, -WHEEL_STEP, writer),
        MouseEventKind::ScrollDown => handle_wheel(state, &mouse, WHEEL_STEP, writer),
        MouseEventKind::Down(MouseButton::Left) => handle_left_click(state, &mouse, writer),
        _ => {}
    }
}

/// Wheel over a pane scrolls that pane; with no geometry (before the first draw) it falls
/// back to the focused pane like the keyboard does.
fn handle_wheel(
    state: &mut AttachState,
    mouse: &MouseEvent,
    delta: isize,
    writer: &mut LocalStream,
) {
    if hit(state.last_sessions_area, mouse) {
        step_tree_selection(state, delta, writer);
        state.dirty = true;
        return;
    }
    if hit(state.last_subagent_area, mouse) {
        if matches!(state.subagent_view, SubagentViewMode::Graph) {
            step_graph_selection(state, delta.signum());
        } else {
            state.scroll_subagent_by(delta);
        }
        return;
    }
    if hit(state.last_chat_area, mouse) {
        state.scroll_chat_by(delta);
        return;
    }
    if state.focus == FocusPane::Subagent {
        if matches!(state.subagent_view, SubagentViewMode::Graph) {
            step_graph_selection(state, delta.signum());
        } else {
            state.scroll_subagent_by(delta);
        }
    } else {
        state.scroll_chat_by(delta);
    }
}

/// Left click: a Sessions row selects (or a heading folds its group), the message box takes
/// focus, everything else is ignored.
fn handle_left_click(state: &mut AttachState, mouse: &MouseEvent, writer: &mut LocalStream) {
    if hit(state.last_sessions_area, mouse) {
        state.focus = FocusPane::Sessions;
        click_sessions_row(state, mouse, writer);
        state.dirty = true;
        return;
    }
    if hit(state.last_input_area, mouse) {
        state.focus = state.last_input_focus;
        if state.focus == FocusPane::Sessions {
            state.session_search_editing = true;
        }
        state.dirty = true;
    }
}

/// Resolves the clicked Sessions row: select a run, or fold/unfold a project heading.
fn click_sessions_row(state: &mut AttachState, mouse: &MouseEvent, writer: &mut LocalStream) {
    let Some(area) = state.last_sessions_area else {
        return;
    };
    // Content starts below the top border; the horizontal padding columns are clickable too.
    let inner_top = area.y.saturating_add(1);
    let inner_bottom = area.y.saturating_add(area.height).saturating_sub(1);
    if mouse.row < inner_top || mouse.row >= inner_bottom {
        return;
    }
    let rows = visible_session_rows(state);
    let Some(found) = session_row_at_y(&rows, state.last_sessions_offset, mouse.row - inner_top)
    else {
        return;
    };
    match found {
        SessionsHit::Run(idx) => {
            if let Some(SessionRow::Run(row)) = rows.get(idx) {
                select_run_idx(state, row.run_idx, writer);
            }
        }
        SessionsHit::Header(idx) => {
            if let Some(SessionRow::Header { root, .. }) = rows.get(idx) {
                let root = root.clone();
                if !state.session_query.is_empty() {
                    state.banner =
                        Some("clear the Sessions filter to fold project groups".to_owned());
                } else {
                    toggle_project_group(state, &root, writer);
                }
            }
        }
    }
}
