use ratatui::widgets::{BorderType, Padding};

/// Blank columns kept between a column box's border and its text, on each side.
const PANE_PADDING_X: u16 = 1;
/// Total horizontal cells a bordered, padded column box consumes (borders + padding).
pub(crate) const PANE_INSET: u16 = 2 + 2 * PANE_PADDING_X;

fn pane_padding() -> Padding {
    Padding::horizontal(PANE_PADDING_X)
}

use super::*;

fn render_welcome_lines(state: &AttachState) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    lines.push(Line::from(""));
    lines.extend(render_portrait_lines());
    lines.push(Line::from(""));
    let target = state.new_session_target_label();
    let effort = state.effort.map(|e| e.as_str()).unwrap_or("default");
    lines.push(Line::from(vec![
        Span::styled(
            "  dingo> ",
            Style::default()
                .fg(theme::accent())
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            "pack assembled, ready for orchestration.",
            Style::default().add_modifier(Modifier::BOLD),
        ),
    ]));
    lines.push(Line::from(Span::styled(
        format!(
            "  model: {target}  ·  mode: {}  ·  effort: {effort}",
            state.permission_mode
        ),
        Style::default().fg(Color::DarkGray),
    )));
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "  Type a prompt below and press Enter to start a session.",
        Style::default().fg(Color::DarkGray),
    )));
    lines.push(Line::from(Span::styled(
        "  Commands: /login  /model  /effort  /goal  /spawn  /skills  /learn  /commits  /diff  /help",
        Style::default().fg(Color::DarkGray),
    )));
    lines.push(Line::from(Span::styled(
        "  Tip: type $skill-name or @path in any prompt to attach skills or files.",
        Style::default().fg(Color::DarkGray),
    )));
    if !state.draft_entries.is_empty() {
        lines.push(Line::from(""));
        lines.extend(render_chat_entries(&state.draft_entries, RoleFilter::All));
    }
    lines
}

pub(crate) fn status_icon_and_color(
    run: &RunRecord,
    active_run_ids: &HashSet<String>,
) -> (&'static str, Color) {
    if active_run_ids.contains(&run.id) {
        ("●", Color::Yellow)
    } else {
        match run.status {
            RunStatus::ReadyForMerge => ("✓", Color::Green),
            RunStatus::Completed => ("★", Color::Green),
            RunStatus::Failed => ("✗", Color::Red),
            _ => ("○", Color::DarkGray),
        }
    }
}

pub(crate) fn compute_wrapped_max_scroll(lines: &[Line<'_>], width: u16, height: u16) -> usize {
    let inner_width = width.saturating_sub(PANE_INSET).max(1);
    let inner_height = height.saturating_sub(2) as usize;
    let wrapped_count = Paragraph::new(lines.to_vec())
        .wrap(Wrap { trim: false })
        .line_count(inner_width);
    wrapped_count.saturating_sub(inner_height)
}

/// Number of terminal rows `line` occupies when word-wrapped to `inner_width`.
fn wrapped_line_height(line: &Line<'_>, inner_width: u16) -> usize {
    Paragraph::new(vec![line.clone()])
        .wrap(Wrap { trim: false })
        .line_count(inner_width)
}

/// Returns the slice of `lines` and the residual `u16` scroll offset such that
/// `Paragraph::scroll` can render an offset beyond `u16::MAX`.
///
/// Whole original lines are skipped until the remaining wrapped offset fits in
/// a `u16`; the visible paragraph then scrolls by the residual amount.
pub(crate) fn prepare_scroll<'a, 'b>(
    lines: &'a [Line<'b>],
    inner_width: u16,
    scroll: usize,
    screen_bottom: u16,
) -> (&'a [Line<'b>], u16) {
    // Ratatui adds the viewport height and screen origin before subtracting scroll.
    let limit = usize::from(u16::MAX - screen_bottom);
    if scroll <= limit {
        return (lines, scroll as u16);
    }

    let mut consumed = 0usize;
    let mut skip = 0usize;
    while skip < lines.len() && scroll.saturating_sub(consumed) > limit {
        let next = consumed.saturating_add(wrapped_line_height(&lines[skip], inner_width));
        if next > scroll {
            break;
        }
        consumed = next;
        skip += 1;
    }
    let remainder = scroll.saturating_sub(consumed).min(limit) as u16;
    (&lines[skip..], remainder)
}

/// Renders the borderless single-column chat used by `Ctrl+S` select mode.
fn draw_select_mode_body(frame: &mut ratatui::Frame<'_>, state: &mut AttachState, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(1)])
        .split(area);

    let indicator = Paragraph::new(Line::from(Span::styled(
        " SELECT MODE (Ctrl+S to exit, /copy to copy)",
        Style::default()
            .bg(Color::Blue)
            .fg(Color::White)
            .add_modifier(Modifier::BOLD),
    )));
    frame.render_widget(indicator, chunks[0]);

    let chat_area = chunks[1];
    let selected_id = state.selected_run_id();
    state.ensure_chat_cache(selected_id.as_deref());
    state.last_chat_area = Some(chat_area);

    let width = chat_area.width.max(1);
    let height = chat_area.height as usize;
    let max_scroll = {
        let lines: &[Line<'static>] = state
            .render_cache
            .as_ref()
            .map(|cache| cache.lines.as_slice())
            .unwrap_or(&[]);
        Paragraph::new(lines.to_vec())
            .wrap(Wrap { trim: false })
            .line_count(width)
            .saturating_sub(height)
    };
    state.last_max_scroll = max_scroll;
    if state.auto_scroll || state.scroll > max_scroll {
        state.scroll = max_scroll;
    }

    let (visible, residual) = {
        let lines: &[Line<'static>] = state
            .render_cache
            .as_ref()
            .map(|cache| cache.lines.as_slice())
            .unwrap_or(&[]);
        prepare_scroll(lines, width, state.scroll, frame.area().bottom())
    };

    let panel: Paragraph<'static> = Paragraph::new(visible.to_vec())
        .wrap(Wrap { trim: false })
        .scroll((residual, 0));
    frame.render_widget(panel, chat_area);
}

/// Main chat title; while the user reads history it says how to get back to live output.
pub(crate) fn chat_title(state: &AttachState) -> String {
    let base = format!("Main Chat [filter: {}]", state.role_filter.label());
    let more_below = state.scroll < state.last_max_scroll;
    if state.unseen_below && more_below {
        format!("{base} · ↓ new messages (End: jump)")
    } else if !state.auto_scroll && more_below {
        format!("{base} · paused (End: live)")
    } else {
        base
    }
}

/// What the message box shows and how it is styled.
struct InputContent {
    title: String,
    text: String,
    /// Dim hint text rather than something the user typed.
    placeholder: bool,
    border: Style,
    /// Byte offset of the edit cursor inside `text`; `None` for read-only boxes.
    cursor: Option<usize>,
}

/// Builds the message box content for the focused column.
fn input_content(state: &AttachState, selected_id: Option<&str>) -> InputContent {
    let accent = Style::default().fg(theme::accent());
    let plain = |title: &str, text: String, border: Style| InputContent {
        title: title.to_owned(),
        text,
        placeholder: false,
        border,
        cursor: None,
    };
    let editable = |title: &str, prefix: &str, input: &TextInput, border: Style| InputContent {
        title: title.to_owned(),
        text: format!("{prefix}{}", input.as_str()),
        placeholder: false,
        border,
        cursor: Some(prefix.len() + input.cursor()),
    };
    if let Some(req) = state.pending_approvals.front() {
        let queue = &state.pending_approvals;
        let title = if queue.total() > 1 {
            format!(
                "Approval ({} of {}) (y: allow | n/Esc: deny)",
                queue.position(),
                queue.total()
            )
        } else {
            "Approval Required (y: allow | n/Esc: deny)".to_owned()
        };
        return plain(
            &title,
            format!(
                " [{}] {}  {}",
                state.run_label(&req.run_id),
                req.summary,
                req.input_preview
            ),
            Style::default().fg(Color::Magenta),
        );
    }
    let danger = Style::default().fg(Color::Red);
    if let Some((ref run_id, squash)) = state.confirm_merge {
        let action = if squash { "Squash merge" } else { "Merge" };
        return plain(
            "Confirm Merge",
            format!(
                " {action} {} into base branch? Press 'y' to confirm, any other key to cancel",
                state.run_label(run_id)
            ),
            accent,
        );
    }
    if let Some((ref run_id, steps)) = state.confirm_rewind {
        return plain(
            "Confirm Rewind",
            confirm_text(&state.run_label(run_id), steps),
            danger,
        );
    }
    if let Some(ref run_id) = state.confirm_delete {
        return plain(
            "Confirm Delete",
            format!(
                " Delete session {} permanently? Press 'y' to confirm, any other key to cancel",
                state.run_label(run_id)
            ),
            danger,
        );
    }
    if state.select_mode {
        return plain(
            "Select mode (mouse capture off)",
            " Drag to select and copy text. Ctrl+S or Esc returns to normal mode.".to_owned(),
            Style::default().fg(Color::DarkGray),
        );
    }
    match state.focus {
        FocusPane::Sessions => {
            if state.session_search_editing {
                editable(
                    "Search sessions (Enter: keep | Esc: clear)",
                    " / ",
                    &state.session_query,
                    accent,
                )
            } else if !state.session_query.is_empty() {
                plain(
                    "Filter (/: edit | Esc: clear)",
                    format!(" / {}", state.session_query),
                    accent,
                )
            } else {
                InputContent {
                    title: "Search".to_owned(),
                    text: " Press / to search sessions".to_owned(),
                    placeholder: true,
                    border: accent,
                    cursor: None,
                }
            }
        }
        FocusPane::Subagent => match &state.subagent_view {
            SubagentViewMode::Chat(sub_id) => {
                let prefix = format!(" [{}] > ", state.run_label(sub_id));
                editable(
                    "Message subagent (Enter: send | Esc: back)",
                    &prefix,
                    &state.subagent_input,
                    accent,
                )
            }
            SubagentViewMode::Graph => InputContent {
                title: "Subagent".to_owned(),
                text: " Select a node and press Enter to chat with it".to_owned(),
                placeholder: true,
                border: accent,
                cursor: None,
            },
        },
        FocusPane::Chat if state.new_session_draft => {
            let prefix = format!(" [new session · {}] > ", state.new_session_target_label());
            editable(
                "New session (Enter: start | /model: change model | Esc: cancel)",
                &prefix,
                &state.input_buf,
                accent,
            )
        }
        FocusPane::Chat => {
            let target = selected_id
                .map(|id| state.run_label(id))
                .unwrap_or_else(|| "new session".to_owned());
            let prefix = format!(" [{target}] > ");
            editable(
                "Message (Enter: send | Tab: pane | Esc: sessions)",
                &prefix,
                &state.input_buf,
                accent,
            )
        }
    }
}

/// Priority tier of a hint: higher tiers are kept first when space is tight.
const HINT_OPTIONAL: u8 = 0;
const HINT_NORMAL: u8 = 1;
const HINT_IMPORTANT: u8 = 2;
const HINT_CRITICAL: u8 = 3;

#[derive(Clone, Copy)]
pub(crate) struct Hint<'a> {
    label: &'a str,
    /// Compact fallback shown when the full label does not fit.
    short: &'a str,
    priority: u8,
}

const fn hint<'a>(label: &'a str, short: &'a str, priority: u8) -> Hint<'a> {
    Hint {
        label,
        short,
        priority,
    }
}

/// One-line contextual tip shown right above the message box.
fn focus_tooltip(state: &AttachState) -> Option<Vec<Hint<'static>>> {
    if !state.pending_approvals.is_empty()
        || state.confirm_merge.is_some()
        || state.confirm_rewind.is_some()
        || state.confirm_delete.is_some()
        || state.select_mode
    {
        return None;
    }
    Some(match state.focus {
        FocusPane::Sessions if state.session_search_editing => vec![
            hint("type to filter", "filter", HINT_IMPORTANT),
            hint("←/→ edit", "←/→", HINT_NORMAL),
            hint("Enter keep", "Enter", HINT_IMPORTANT),
            hint("Esc clear", "Esc", HINT_IMPORTANT),
            hint("wheel: scroll", "wheel", HINT_OPTIONAL),
        ],
        FocusPane::Sessions if !state.session_query.is_empty() => vec![
            hint("filter on", "filter", HINT_IMPORTANT),
            hint("/ edit", "/", HINT_IMPORTANT),
            hint("Esc clear", "Esc", HINT_IMPORTANT),
            hint("wheel: scroll", "wheel", HINT_OPTIONAL),
        ],
        FocusPane::Sessions => vec![
            hint("←/→/Space fold", "fold", HINT_IMPORTANT),
            hint("p: project", "p", HINT_NORMAL),
            hint("P/O: expand", "P/O", HINT_NORMAL),
            hint("/ search", "/", HINT_IMPORTANT),
            hint("wheel: scroll", "wheel", HINT_OPTIONAL),
            hint("click: select", "click", HINT_OPTIONAL),
        ],
        FocusPane::Chat if state.new_session_draft => vec![
            hint("Enter start", "Enter", HINT_IMPORTANT),
            hint("Esc cancel", "Esc", HINT_IMPORTANT),
        ],
        FocusPane::Chat if state.input_buf.starts_with('/') => vec![
            hint("Tab complete", "Tab", HINT_IMPORTANT),
            hint("↑/↓ choose", "↑/↓", HINT_IMPORTANT),
            hint("←/→ edit", "←/→", HINT_NORMAL),
        ],
        FocusPane::Chat => {
            if state.input_buf.is_empty() {
                vec![
                    hint("End: live", "End", HINT_IMPORTANT),
                    hint("wheel: scroll", "wheel", HINT_OPTIONAL),
                    hint("/help", "/help", HINT_IMPORTANT),
                ]
            } else {
                vec![
                    hint("Enter send", "Enter", HINT_IMPORTANT),
                    hint("End: line end", "End", HINT_IMPORTANT),
                    hint("Ctrl+V:image", "paste", HINT_NORMAL),
                    hint("←/→ edit", "←/→", HINT_NORMAL),
                    hint("/help", "/help", HINT_NORMAL),
                ]
            }
        }
        FocusPane::Subagent => match state.subagent_view {
            SubagentViewMode::Graph => vec![
                hint("↑/↓ node", "↑/↓", HINT_IMPORTANT),
                hint("Enter open chat", "Enter", HINT_IMPORTANT),
            ],
            SubagentViewMode::Chat(_) if state.subagent_input.is_empty() => vec![
                hint("Enter send", "Enter", HINT_IMPORTANT),
                hint("Ctrl+V:image", "paste", HINT_NORMAL),
                hint("End: live", "End", HINT_IMPORTANT),
                hint("↑/↓ or wheel: scroll", "↑/↓", HINT_OPTIONAL),
                hint("Esc back", "Esc", HINT_IMPORTANT),
            ],
            SubagentViewMode::Chat(_) => vec![
                hint("Enter send", "Enter", HINT_IMPORTANT),
                hint("Ctrl+V:image", "paste", HINT_NORMAL),
                hint("End: line end", "End", HINT_IMPORTANT),
                hint("↑/↓ or wheel: scroll", "↑/↓", HINT_OPTIONAL),
                hint("Esc back", "Esc", HINT_IMPORTANT),
            ],
        },
    })
}

/// Fits ranked hints after `lead`, joining them with `sep` and staying within `width` columns.
///
/// Higher-priority hints are placed first; each tries its full label, then its short label.
/// Hints that still do not fit are skipped, so the line never ends in a clipped word.
pub(crate) fn fit_hint_items(lead: &str, items: &[Hint<'_>], width: usize, sep: &str) -> String {
    use unicode_width::UnicodeWidthStr;
    let sep_width = UnicodeWidthStr::width(sep);
    let join = |chosen: &[Option<&str>], lead: &str| {
        let mut out = String::from(lead);
        for (count, item) in chosen.iter().flatten().enumerate() {
            if count > 0 || !lead.is_empty() {
                out.push_str(sep);
            }
            out.push_str(item);
        }
        out
    };

    let critical_indices: Vec<usize> = items
        .iter()
        .enumerate()
        .filter(|(_, item)| item.priority >= HINT_CRITICAL)
        .map(|(index, _)| index)
        .collect();
    let critical_min = if critical_indices.is_empty() {
        0
    } else {
        critical_indices
            .iter()
            .map(|&index| UnicodeWidthStr::width(items[index].label))
            .sum::<usize>()
            + sep_width * (critical_indices.len() - 1)
            + sep_width * usize::from(!lead.is_empty())
    };
    let max_lead = width.saturating_sub(critical_min);
    let lead = if UnicodeWidthStr::width(lead) > max_lead {
        if max_lead == 0 {
            String::new()
        } else {
            truncate(lead.trim_end(), max_lead)
        }
    } else {
        lead.to_owned()
    };

    let mut order: Vec<usize> = (0..items.len()).collect();
    order.sort_by_key(|&index| std::cmp::Reverse(items[index].priority));
    let mut chosen: Vec<Option<&str>> = vec![None; items.len()];
    for index in order {
        let item = &items[index];
        let candidates = [Some(item.label), Some(item.short)];
        for candidate in candidates.into_iter().flatten() {
            chosen[index] = Some(candidate);
            if UnicodeWidthStr::width(join(&chosen, &lead).as_str()) <= width {
                break;
            }
            chosen[index] = None;
        }
    }

    let line = join(&chosen, &lead);
    if UnicodeWidthStr::width(line.as_str()) <= width {
        return line;
    }
    if let Some(item) = items
        .iter()
        .max_by_key(|item| item.priority)
        .map(|item| item.short)
    {
        return truncate(item, width);
    }
    String::new()
}

/// Fits plain hints after `lead`, keeping the final item as the critical shortcut.
pub(crate) fn fit_hints(lead: &str, items: &[&str], width: usize) -> String {
    let hints: Vec<Hint<'_>> = items
        .iter()
        .enumerate()
        .map(|(index, label)| {
            let priority = if index + 1 == items.len() {
                HINT_CRITICAL
            } else {
                HINT_NORMAL
            };
            hint(label, label, priority)
        })
        .collect();
    fit_hint_items(lead, &hints, width, "  ")
}

/// Height of the message box (borders included) for `text` wrapped to `width`.
fn input_box_height(text: &str, width: u16, max_height: u16) -> u16 {
    let inner = width.saturating_sub(2).max(1);
    let lines = Paragraph::new(text.to_owned())
        .wrap(Wrap { trim: false })
        .line_count(inner)
        .min(u16::MAX as usize - 2) as u16;
    (lines + 2).clamp(3, max_height.max(3))
}

pub(crate) fn draw_attach_ui(frame: &mut ratatui::Frame<'_>, state: &mut AttachState) {
    state.last_terminal_width = frame.area().width;
    // Mouse geometry is rebuilt every frame so hidden panes never keep a stale rect.
    state.last_sessions_area = None;
    state.last_sessions_offset = 0;
    state.last_chat_area = None;
    state.last_subagent_area = None;
    let root_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(8),
            Constraint::Length(1),
        ])
        .split(frame.area());
    // Reserve a one-line live status band at the bottom of the body for the selected active run.
    let live_status = state
        .selected_run_id()
        .and_then(|id| state.live_status_line(&id));
    let (body_area, band_area) = if live_status.is_some() && root_chunks[1].height > 8 {
        let r = root_chunks[1];
        (
            Rect::new(r.x, r.y, r.width, r.height - 1),
            Some(Rect::new(r.x, r.y + r.height - 1, r.width, 1)),
        )
    } else {
        (root_chunks[1], None)
    };

    let conn_label = if state.reconnecting {
        "reconnecting"
    } else if state.connected {
        "connected"
    } else {
        "offline"
    };
    let spinner = if state.active_run_ids.is_empty() {
        String::new()
    } else {
        const FRAMES: [&str; 4] = ["|", "/", "-", "\\"];
        format!(" {}", FRAMES[(state.spinner_frame as usize) % FRAMES.len()])
    };
    let conn_dot = if state.connected {
        Span::styled(" ● ", Style::default().fg(Color::Green))
    } else {
        Span::styled(" ○ ", Style::default().fg(Color::Red))
    };
    let effort_suffix = state
        .effort
        .map(|e| format!(" · effort: {}", e.as_str()))
        .unwrap_or_default();
    let selected_run = state.selected_run().cloned();
    let header_line = match selected_run {
        Some(run) => {
            let route = run.routing.as_ref();
            let worker = route.and_then(|r| r.worker).unwrap_or(run.worker);
            let model = route.and_then(|r| r.model.as_deref()).unwrap_or("auto");
            let effort = route.and_then(|r| r.effort).map(|e| e.as_str()).unwrap_or("default");
            let effort_suffix = format!(" · next: {worker}/{model} · effort: {effort}");
            let cache = compute_cache_hit_pct(
                run.input_tokens,
                run.cache_read_tokens,
                run.cache_write_tokens,
            )
            .map(|p| format!("{p}%"))
            .unwrap_or_else(|| "-".to_owned());
            let ctx_pct = context_pct_label(state, &run);
            let quota_suffix = state
                .quota_snapshot
                .as_ref()
                .and_then(format_header_quota_badge)
                .map(|b| format!(" · {b}"))
                .unwrap_or_default();
            let branch = run.branch_name.as_deref().unwrap_or("none");
            Line::from(vec![
                Span::styled(
                    " dingo> ",
                    Style::default()
                        .fg(Color::Black)
                        .bg(theme::accent())
                        .add_modifier(Modifier::BOLD),
                ),
                conn_dot,
                Span::raw(format!(
                    "{conn_label}{spinner} · {} · {} ({}) · {}{effort_suffix} · branch: {} · in/out: {}/{} · cache: {} · ctx: {}{quota_suffix}",
                    state.permission_mode,
                    run.display_name(),
                    run.status.as_str(),
                    run.worker,
                    branch,
                    run.input_tokens,
                    run.output_tokens,
                    cache,
                    ctx_pct
                )),
            ])
        }
        None => Line::from(vec![
            Span::styled(
                " dingo> ",
                Style::default()
                    .fg(Color::Black)
                    .bg(theme::accent())
                    .add_modifier(Modifier::BOLD),
            ),
            conn_dot,
            Span::raw(format!(
                "{conn_label}{spinner} · mode: {} · backend: {}{effort_suffix}{} · type a task below and press Enter",
                state.permission_mode,
                state.default_worker,
                state
                    .quota_snapshot
                    .as_ref()
                    .and_then(format_header_quota_badge)
                    .map(|b| format!(" · {b}"))
                    .unwrap_or_default()
            )),
        ]),
    };
    let header = Paragraph::new(header_line).block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::DarkGray))
            .title(Span::styled(
                " Dingo Workspace ",
                Style::default()
                    .fg(theme::accent())
                    .add_modifier(Modifier::BOLD),
            )),
    );
    frame.render_widget(header, root_chunks[0]);

    let selected_id = state.selected_run_id();
    let show_subagent = state.is_subagent_pane_visible(frame.area().width);

    // The message box lives inside the focused column and is bound to its width.
    let mut body_chunks: Vec<Rect> = if state.select_mode {
        vec![body_area]
    } else {
        let body_constraints: Vec<Constraint> = match (state.show_sidebar, show_subagent) {
            (true, true) => vec![
                Constraint::Percentage(18),
                Constraint::Percentage(44),
                Constraint::Percentage(38),
            ],
            (false, true) => vec![Constraint::Percentage(52), Constraint::Percentage(48)],
            (true, false) => vec![Constraint::Percentage(26), Constraint::Percentage(74)],
            (false, false) => vec![Constraint::Percentage(100)],
        };
        Layout::default()
            .direction(Direction::Horizontal)
            .constraints(body_constraints)
            .split(body_area)
            .to_vec()
    };
    let chat_col = usize::from(state.show_sidebar);
    let input_col = if state.select_mode {
        0
    } else {
        match state.focus {
            FocusPane::Sessions if state.show_sidebar => 0,
            FocusPane::Subagent if show_subagent => chat_col + 1,
            _ => chat_col,
        }
    };
    let input = input_content(state, selected_id.as_deref());
    let col_rect = body_chunks[input_col];
    let box_h = input_box_height(
        &input.text,
        col_rect.width,
        (col_rect.height * 2 / 3).max(3),
    );
    let box_h = box_h.min(col_rect.height);
    let tip = focus_tooltip(state).filter(|_| col_rect.height >= box_h + 8);
    let tip_h = u16::from(tip.is_some());
    let content_h = col_rect.height.saturating_sub(box_h + tip_h);
    body_chunks[input_col] = Rect::new(col_rect.x, col_rect.y, col_rect.width, content_h);
    let tip_rect = Rect::new(col_rect.x, col_rect.y + content_h, col_rect.width, tip_h);
    let input_rect = Rect::new(
        col_rect.x,
        col_rect.y + content_h + tip_h,
        col_rect.width,
        box_h,
    );
    state.last_input_area = Some(input_rect);
    state.last_input_focus = state.focus;

    if state.select_mode {
        draw_select_mode_body(frame, state, body_chunks[0]);
    } else {
        let mut chunk_idx = 0usize;
        if state.show_sidebar {
            let sidebar_area = body_chunks[chunk_idx];
            chunk_idx += 1;

            let (session_border, session_border_type) = if state.focus == FocusPane::Sessions {
                (
                    Style::default()
                        .fg(theme::accent())
                        .add_modifier(Modifier::BOLD),
                    BorderType::Thick,
                )
            } else {
                (Style::default().fg(Color::DarkGray), BorderType::Rounded)
            };
            let session_inner_width = sidebar_area.width.saturating_sub(PANE_INSET) as usize;
            let rows = visible_session_rows(state);
            let mut items: Vec<ListItem<'_>> = rows
                .iter()
                .map(|row| {
                    let row = match row {
                        SessionRow::Header {
                            label,
                            runs,
                            collapsed,
                            ..
                        } => {
                            return ListItem::new(Line::from(Span::styled(
                                {
                                    let suffix = format!(" ({runs}) ──");
                                    let lead = if *collapsed { "── ▸ " } else { "── " };
                                    let room = session_inner_width.saturating_sub(
                                        lead.chars().count() + suffix.chars().count(),
                                    );
                                    format!(
                                        "{lead}{}{suffix}",
                                        super::text::truncate_start(label, room)
                                    )
                                },
                                Style::default()
                                    .fg(theme::accent())
                                    .add_modifier(Modifier::BOLD),
                            )));
                        }
                        SessionRow::Run(run_row) => run_row,
                    };
                    let run = &state.runs[row.run_idx];
                    let icon = if state.active_run_ids.contains(&run.id) {
                        "●"
                    } else {
                        match run.status {
                            RunStatus::ReadyForMerge => "✓",
                            RunStatus::Completed => "★",
                            RunStatus::Failed => "✗",
                            _ => "·",
                        }
                    };
                    let fold = if row.collapsed {
                        "▸ "
                    } else if row.has_children {
                        "▾ "
                    } else {
                        ""
                    };
                    let indent = if row.depth > 0 {
                        format!("{}  └─ {fold}", "  ".repeat(row.depth.saturating_sub(1)))
                    } else if fold.is_empty() {
                        "  ".to_owned()
                    } else {
                        fold.to_owned()
                    };
                    let prefix_chars = indent.chars().count();
                    let prompt_width = session_inner_width.saturating_sub(2 + prefix_chars).max(10);
                    let canonical_role = dingo_core::role_id_for_name(&run.role_name);
                    let role_tag = if canonical_role == "alpha" {
                        " · Alpha".to_owned()
                    } else if canonical_role == "scout" {
                        " · Scout".to_owned()
                    } else if canonical_role != "hunter" {
                        format!(" · {}", dingo_core::role_display_name(&canonical_role))
                    } else {
                        String::new()
                    };
                    let hidden_badge = if row.collapsed {
                        let active = row
                            .hidden
                            .iter()
                            .filter(|idx| state.active_run_ids.contains(&state.runs[**idx].id))
                            .count();
                        if active > 0 {
                            format!("  +{} ({active} ●)", row.hidden.len())
                        } else {
                            format!("  +{}", row.hidden.len())
                        }
                    } else {
                        String::new()
                    };
                    let line1 = Line::from(format!(
                        "{indent}{icon} {} · {}{role_tag}{hidden_badge}",
                        run.display_name(),
                        run.worker
                    ));
                    let line2_pad = " ".repeat(prefix_chars + 2);
                    let line2 = Line::from(format!(
                        "{line2_pad}{}",
                        truncate(&run.prompt, prompt_width)
                    ));
                    ListItem::new(vec![line1, line2])
                })
                .collect();

            if items.is_empty() && !state.session_query.is_empty() {
                items.push(ListItem::new(Line::from(Span::styled(
                    "  no sessions match",
                    Style::default().fg(Color::DarkGray),
                ))));
            }
            let mut list_state = ListState::default();
            let selected_row = rows.iter().position(
                |row| matches!(row, SessionRow::Run(r) if r.run_idx == state.selected_idx),
            );
            if let Some(pos) = selected_row.or_else(|| (!rows.is_empty()).then_some(0)) {
                list_state.select(Some(pos));
            }
            let title = if state.show_all_projects {
                format!("Sessions ({}) [all] (a:cwd)", state.runs.len())
            } else if state.all_runs.len() > state.runs.len() {
                format!(
                    "Sessions ({}/{}) [cwd] (a:all)",
                    state.runs.len(),
                    state.all_runs.len()
                )
            } else {
                format!("Sessions ({}) [cwd] (a:all)", state.runs.len())
            };
            let sessions_list = List::new(items)
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_type(session_border_type)
                        .padding(pane_padding())
                        .border_style(session_border)
                        .title(title),
                )
                .highlight_style(
                    Style::default()
                        .fg(Color::Black)
                        .bg(theme::accent())
                        .add_modifier(Modifier::BOLD),
                );
            frame.render_stateful_widget(sessions_list, sidebar_area, &mut list_state);
            state.last_sessions_area = Some(sidebar_area);
            state.last_sessions_offset = list_state.offset();
        }

        let chat_area = body_chunks[chunk_idx];
        chunk_idx += 1;

        let (chat_border, chat_border_type) = if state.focus == FocusPane::Chat {
            (
                Style::default()
                    .fg(theme::accent())
                    .add_modifier(Modifier::BOLD),
                BorderType::Thick,
            )
        } else {
            (Style::default().fg(Color::DarkGray), BorderType::Rounded)
        };

        let inner_width = chat_area.width.saturating_sub(PANE_INSET).max(1);

        let diff_lines: Option<Vec<Line<'static>>> = if state.right_mode == RightMode::Diff {
            Some(
                selected_id
                    .as_deref()
                    .and_then(|id| state.diffs.get(id))
                    .map(String::as_str)
                    .unwrap_or("(loading diff or no changes)")
                    .lines()
                    .map(|line| {
                        let style = if line.starts_with('+') && !line.starts_with("+++") {
                            Style::default().fg(Color::Green)
                        } else if line.starts_with('-') && !line.starts_with("---") {
                            Style::default().fg(Color::Red)
                        } else if line.starts_with("@@") {
                            Style::default().fg(Color::Cyan)
                        } else {
                            Style::default()
                        };
                        Line::from(Span::styled(line.to_owned(), style))
                    })
                    .collect(),
            )
        } else {
            None
        };

        let commit_lines: Option<Vec<Line<'static>>> = if state.right_mode == RightMode::Commits {
            Some(
                selected_id
                    .as_deref()
                    .and_then(|id| state.commits.get(id))
                    .map(String::as_str)
                    .unwrap_or("(loading commit log...)")
                    .lines()
                    .map(|line| {
                        let style = if line.starts_with(' ') && line.contains('|') {
                            Style::default().fg(Color::DarkGray)
                        } else if line.contains("insertion") || line.contains("deletion") {
                            Style::default().fg(Color::Yellow)
                        } else {
                            Style::default().fg(Color::Cyan)
                        };
                        Line::from(Span::styled(line.to_owned(), style))
                    })
                    .collect(),
            )
        } else {
            None
        };

        let show_welcome = state.right_mode == RightMode::Chat
            && (state.new_session_draft || selected_id.is_none());
        let welcome_lines = if show_welcome {
            Some(render_welcome_lines(state))
        } else {
            None
        };

        let max_scroll = match state.right_mode {
            RightMode::Chat => {
                if let Some(ref wlines) = welcome_lines {
                    compute_wrapped_max_scroll(wlines, chat_area.width, chat_area.height)
                } else {
                    state.ensure_chat_cache(selected_id.as_deref());
                    let lines: &[Line<'static>] = state
                        .render_cache
                        .as_ref()
                        .map(|cache| cache.lines.as_slice())
                        .unwrap_or(&[]);
                    compute_wrapped_max_scroll(lines, chat_area.width, chat_area.height)
                }
            }
            RightMode::Diff => {
                let lines: &[Line<'static>] = diff_lines.as_deref().unwrap_or(&[]);
                compute_wrapped_max_scroll(lines, chat_area.width, chat_area.height)
            }
            RightMode::Commits => {
                let lines: &[Line<'static>] = commit_lines.as_deref().unwrap_or(&[]);
                compute_wrapped_max_scroll(lines, chat_area.width, chat_area.height)
            }
        };
        state.last_max_scroll = max_scroll;
        if state.auto_scroll || state.scroll > max_scroll {
            state.scroll = max_scroll;
        }
        if state.auto_scroll || state.scroll >= max_scroll {
            state.unseen_below = false;
        }

        let right_title = match state.right_mode {
            RightMode::Chat if show_welcome => "New Session".to_owned(),
            RightMode::Chat => chat_title(state),
            RightMode::Diff => "Worktree Diff (Ctrl+D for chat)".to_owned(),
            RightMode::Commits => "Commit Log (Ctrl+L for chat)".to_owned(),
        };
        let right_panel: Paragraph<'static> = match state.right_mode {
            RightMode::Chat => {
                if let Some(wlines) = welcome_lines {
                    Paragraph::new(wlines)
                        .block(
                            Block::default()
                                .borders(Borders::ALL)
                                .border_type(chat_border_type)
                                .padding(pane_padding())
                                .border_style(chat_border)
                                .title(right_title),
                        )
                        .wrap(Wrap { trim: false })
                } else {
                    let lines: &[Line<'static>] = state
                        .render_cache
                        .as_ref()
                        .map(|cache| cache.lines.as_slice())
                        .unwrap_or(&[]);
                    let (visible, residual) =
                        prepare_scroll(lines, inner_width, state.scroll, frame.area().bottom());
                    Paragraph::new(visible.to_vec())
                        .block(
                            Block::default()
                                .borders(Borders::ALL)
                                .border_type(chat_border_type)
                                .padding(pane_padding())
                                .border_style(chat_border)
                                .title(right_title),
                        )
                        .wrap(Wrap { trim: false })
                        .scroll((residual, 0))
                }
            }
            RightMode::Diff => {
                let owned = diff_lines.unwrap_or_default();
                let (visible, residual) =
                    prepare_scroll(&owned, inner_width, state.scroll, frame.area().bottom());
                Paragraph::new(visible.to_vec())
                    .block(
                        Block::default()
                            .borders(Borders::ALL)
                            .border_type(chat_border_type)
                            .padding(pane_padding())
                            .border_style(chat_border)
                            .title(right_title),
                    )
                    .wrap(Wrap { trim: false })
                    .scroll((residual, 0))
            }
            RightMode::Commits => {
                let owned = commit_lines.unwrap_or_default();
                let (visible, residual) =
                    prepare_scroll(&owned, inner_width, state.scroll, frame.area().bottom());
                Paragraph::new(visible.to_vec())
                    .block(
                        Block::default()
                            .borders(Borders::ALL)
                            .border_type(chat_border_type)
                            .padding(pane_padding())
                            .border_style(chat_border)
                            .title(right_title),
                    )
                    .wrap(Wrap { trim: false })
                    .scroll((residual, 0))
            }
        };
        frame.render_widget(right_panel, chat_area);
        state.last_chat_area = Some(chat_area);

        if show_subagent {
            let full_sub_area = body_chunks[chunk_idx];
            state.last_subagent_area = Some(full_sub_area);
            let active_todos = if state.new_session_draft {
                None
            } else {
                selected_id
                    .as_deref()
                    .and_then(|id| state.todos_by_run.get(id))
                    .filter(|items| !items.is_empty())
            };
            let (sub_area, todo_area) = if let Some(items) = active_todos {
                if full_sub_area.height >= 12 {
                    let todo_h = (items.len() as u16 + 2).clamp(4, full_sub_area.height / 2);
                    let parts = Layout::default()
                        .direction(Direction::Vertical)
                        .constraints([Constraint::Min(5), Constraint::Length(todo_h)])
                        .split(full_sub_area);
                    (parts[0], Some(parts[1]))
                } else {
                    (full_sub_area, None)
                }
            } else {
                (full_sub_area, None)
            };
            let (sub_border, sub_border_type) = if state.focus == FocusPane::Subagent {
                (
                    Style::default()
                        .fg(theme::accent())
                        .add_modifier(Modifier::BOLD),
                    BorderType::Thick,
                )
            } else {
                (Style::default().fg(Color::DarkGray), BorderType::Rounded)
            };

            let (sub_title, sub_lines, sub_scroll) = if state.new_session_draft {
                let mut lines = Vec::new();
                lines.push(Line::from(""));
                lines.extend(render_sleeping_pup_lines(state.mascot_frame));
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(
                    "  New session draft.",
                    Style::default()
                        .fg(theme::accent())
                        .add_modifier(Modifier::BOLD),
                )));
                lines.push(Line::from(Span::styled(
                    "  Subagents will wake up here once started.",
                    Style::default().fg(Color::DarkGray),
                )));
                state.subagent_last_max_scroll = 0;
                ("Subagent Map (0) (Ctrl+G:hide)".to_owned(), lines, 0)
            } else {
                match state.subagent_view.clone() {
                    SubagentViewMode::Graph => {
                        let (lines, count) = if let Some((root_idx, desc)) =
                            collect_root_and_descendants(&state.runs, state.selected_idx)
                        {
                            let len = desc.len();
                            if len > 0 && state.graph_selected_idx >= len {
                                state.graph_selected_idx = len - 1;
                            }
                            let rendered = render_subagent_graph(
                                &state.runs,
                                &state.active_run_ids,
                                &state.last_activity,
                                root_idx,
                                &desc,
                                state.graph_selected_idx,
                                state.mascot_frame,
                                sub_area.width.saturating_sub(PANE_INSET).max(1) as usize,
                            );
                            (rendered, len)
                        } else {
                            let mut lines = Vec::new();
                            lines.push(Line::from(""));
                            lines.extend(render_sleeping_pup_lines(state.mascot_frame));
                            lines.push(Line::from(""));
                            lines.push(Line::from(Span::styled(
                                "  Select a session to view its subagent map.",
                                Style::default().fg(Color::DarkGray),
                            )));
                            (lines, 0)
                        };
                        state.subagent_last_max_scroll = 0;
                        (format!("Subagent Map ({count}) (Ctrl+G:hide)"), lines, 0)
                    }
                    SubagentViewMode::Chat(sub_id) => {
                        let entries = state.buffers.get(&sub_id).map(Vec::as_slice).unwrap_or(&[]);
                        let lines = render_chat_entries(entries, state.role_filter);
                        let sub_max =
                            compute_wrapped_max_scroll(&lines, sub_area.width, sub_area.height);
                        state.subagent_last_max_scroll = sub_max;
                        if state.subagent_auto_scroll || state.subagent_scroll > sub_max {
                            state.subagent_scroll = sub_max;
                        }
                        if state.subagent_auto_scroll || state.subagent_scroll >= sub_max {
                            state.subagent_unseen_below = false;
                        }
                        let label = state.run_label(&sub_id);
                        let mut title = format!("Subagent: {label} (Esc:map)");
                        if state.subagent_scroll < sub_max {
                            if state.subagent_unseen_below {
                                title.push_str(" · ↓ new messages (End: jump)");
                            } else if !state.subagent_auto_scroll {
                                title.push_str(" · paused (End: live)");
                            }
                        }
                        (title, lines, state.subagent_scroll)
                    }
                }
            };

            let sub_inner_width = sub_area.width.saturating_sub(PANE_INSET).max(1);
            let (sub_visible, sub_residual) = prepare_scroll(
                &sub_lines,
                sub_inner_width,
                sub_scroll,
                frame.area().bottom(),
            );
            let sub_panel: Paragraph<'static> = Paragraph::new(sub_visible.to_vec())
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_type(sub_border_type)
                        .padding(pane_padding())
                        .border_style(sub_border)
                        .title(sub_title),
                )
                .wrap(Wrap { trim: false })
                .scroll((sub_residual, 0));
            frame.render_widget(sub_panel, sub_area);
            if let (Some(t_area), Some(items)) = (todo_area, active_todos) {
                let done = items
                    .iter()
                    .filter(|t| t.status == TodoStatus::Completed)
                    .count();
                let todo_lines: Vec<Line<'static>> = items
                    .iter()
                    .map(|item| {
                        let (mark, style) = match item.status {
                            TodoStatus::Completed => ("[✓] ", Style::default().fg(Color::Green)),
                            TodoStatus::InProgress => {
                                ("[~] ", Style::default().fg(theme::accent()))
                            }
                            TodoStatus::Pending => ("[ ] ", Style::default().fg(Color::DarkGray)),
                            TodoStatus::Cancelled => ("[x] ", Style::default().fg(Color::Red)),
                        };
                        Line::from(vec![
                            Span::styled(mark, style),
                            Span::raw(item.content.clone()),
                        ])
                    })
                    .collect();
                let todo_panel = Paragraph::new(todo_lines)
                    .block(
                        Block::default()
                            .borders(Borders::ALL)
                            .border_type(BorderType::Rounded)
                            .border_style(Style::default().fg(Color::DarkGray))
                            .padding(pane_padding())
                            .title(format!("Todos ({done}/{})", items.len())),
                    )
                    .wrap(Wrap { trim: false });
                frame.render_widget(todo_panel, t_area);
            }
        }
    }

    if let Some(items) = tip {
        let text = fit_hint_items("", &items, tip_rect.width.saturating_sub(2) as usize, " · ");
        let line = Paragraph::new(text)
            .style(Style::default().add_modifier(Modifier::DIM | Modifier::ITALIC));
        frame.render_widget(
            line,
            Rect::new(
                tip_rect.x + 1,
                tip_rect.y,
                tip_rect.width.saturating_sub(1),
                1,
            ),
        );
    }
    state.last_input_width = input_rect.width.saturating_sub(2).max(1);
    {
        let inner_w = state.last_input_width as usize;
        let total = wrapped_line_count(&input.text, inner_w);
        let visible = input_rect.height.saturating_sub(2) as usize;
        let mut cursor_cell = None;
        let scroll = match input.cursor {
            Some(offset) => {
                let (row, col) = wrapped_cursor_position(&input.text, offset, inner_w);
                let col = col.min(inner_w.saturating_sub(1));
                let scroll = scroll_for_cursor(row, visible, total);
                cursor_cell = Some((row, col, scroll));
                scroll
            }
            None => total.saturating_sub(visible),
        };
        let text_style = if input.placeholder {
            Style::default().add_modifier(Modifier::DIM)
        } else {
            Style::default()
        };
        let input_box = Paragraph::new(input.text.clone())
            .style(text_style)
            .wrap(Wrap { trim: false })
            .scroll((scroll.min(u16::MAX as usize) as u16, 0))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(input.border)
                    .title(input.title.clone()),
            );
        frame.render_widget(input_box, input_rect);
        if let Some((row, col, scroll)) = cursor_cell {
            let x = input_rect.x + 1 + col as u16;
            let y = input_rect.y + 1 + row.saturating_sub(scroll) as u16;
            if x + 1 < input_rect.x + input_rect.width && y + 1 < input_rect.y + input_rect.height {
                frame.set_cursor_position(Position::new(x, y));
            }
        }
    }

    if let (Some(area), Some(text)) = (band_area, live_status.as_deref()) {
        let max_w = area.width.saturating_sub(4) as usize;
        let band = Paragraph::new(Line::from(vec![
            Span::styled(" ⟳ ", Style::default().fg(theme::accent())),
            Span::styled(
                truncate(text, max_w),
                Style::default()
                    .fg(Color::Gray)
                    .add_modifier(Modifier::ITALIC),
            ),
        ]));
        frame.render_widget(band, area);
    }

    if state.focus == FocusPane::Chat
        && !state.slash_dismissed
        && state.login.is_none()
        && state.pending_approvals.is_empty()
        && state.confirm_merge.is_none()
        && state.confirm_delete.is_none()
        && state.confirm_rewind.is_none()
    {
        let suggestions = compute_input_suggestions(
            &state.input_buf,
            state.quota_snapshot.as_ref(),
            &state.skills,
        );
        if !suggestions.is_empty() && body_area.height >= 3 {
            let max_rows = suggestions.len().min(12) as u16;
            let popup_height = (max_rows + 2).min(body_area.height);
            let popup_width = frame.area().width.saturating_sub(input_rect.x).min(96);
            let popup_y = input_rect.y.saturating_sub(popup_height);
            let popup_rect = Rect::new(input_rect.x, popup_y, popup_width, popup_height);

            let items: Vec<ListItem<'_>> = suggestions
                .iter()
                .map(|s| {
                    ListItem::new(Line::from(vec![
                        Span::styled(
                            format!(" {:<24} ", s.label),
                            Style::default()
                                .fg(theme::accent())
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(s.description.clone(), Style::default().fg(Color::Gray)),
                    ]))
                })
                .collect();

            let mut list_state = ListState::default();
            let selected = state.slash_selected_idx.min(suggestions.len() - 1);
            list_state.select(Some(selected));

            let is_skill_popup = state.input_buf.starts_with("/skill")
                || suggestions
                    .first()
                    .is_some_and(|s| s.label.starts_with('$'));
            let popup_title = if is_skill_popup {
                "Skills (Tab/Enter: insert | ↑/↓: select | Esc: close)"
            } else {
                "Slash Commands (Tab: complete | ↑/↓: select | Esc: close)"
            };

            frame.render_widget(Clear, popup_rect);
            let popup_list = List::new(items)
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(theme::accent()))
                        .title(popup_title),
                )
                .highlight_style(
                    Style::default()
                        .bg(Color::Blue)
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                );
            frame.render_stateful_widget(popup_list, popup_rect, &mut list_state);
        }
    }

    let width = root_chunks[2].width as usize;
    let help_line = if state.reconnecting {
        fit_hints(" Reconnecting to daemon...", &["Ctrl+Q: quit"], width)
    } else {
        let mut hints: Vec<Hint<'_>> = match state.focus {
            FocusPane::Sessions if state.session_search_editing => vec![
                hint("←/→:edit", "←/→", HINT_IMPORTANT),
                hint("Home/End", "Home", HINT_NORMAL),
                hint("^W/^U:del", "^W", HINT_NORMAL),
                hint("↑/↓:select", "↑/↓", HINT_IMPORTANT),
                hint("Enter:keep", "Enter", HINT_IMPORTANT),
                hint("Esc:clear", "Esc", HINT_IMPORTANT),
                hint("Tab:chat", "Tab", HINT_NORMAL),
                hint("^Q:quit", "^Q", HINT_CRITICAL),
            ],
            FocusPane::Sessions => vec![
                hint("↑/↓:select", "↑/↓", HINT_IMPORTANT),
                hint("←/→/Space:fold", "fold", HINT_IMPORTANT),
                hint("/:search", "/", HINT_IMPORTANT),
                hint("a:all/cwd", "a", HINT_NORMAL),
                hint("x:del", "x", HINT_NORMAL),
                hint("d:diff", "d", HINT_NORMAL),
                hint("m:merge", "m", HINT_NORMAL),
                hint("g:map", "g", HINT_IMPORTANT),
                hint("Tab:chat", "Tab", HINT_IMPORTANT),
                hint("^N:new", "^N", HINT_IMPORTANT),
                hint("wheel:scroll", "wheel", HINT_OPTIONAL),
                hint("click:select", "click", HINT_OPTIONAL),
                hint("^S:select", "^S", HINT_NORMAL),
                hint("^C:cancel", "^C", HINT_NORMAL),
                hint("^Q:quit", "^Q", HINT_CRITICAL),
            ],
            FocusPane::Chat => vec![
                hint("Enter:send", "Enter", HINT_IMPORTANT),
                hint("←/→:edit", "←/→", HINT_NORMAL),
                if state.input_buf.is_empty() {
                    hint("End:live", "End", HINT_IMPORTANT)
                } else {
                    hint("End:line end", "End", HINT_IMPORTANT)
                },
                hint("Alt+←/→:word", "Alt+←/→", HINT_NORMAL),
                hint("Del", "Del", HINT_NORMAL),
                hint("^W/^U:del", "^W", HINT_NORMAL),
                hint("↑/↓:history", "↑/↓", HINT_NORMAL),
                hint("wheel:scroll", "wheel", HINT_OPTIONAL),
                hint("Tab:pane", "Tab", HINT_IMPORTANT),
                hint("^N:new", "^N", HINT_IMPORTANT),
                hint("^S:select", "^S", HINT_NORMAL),
                hint("^C:cancel", "^C", HINT_NORMAL),
                hint("^G:map", "^G", HINT_NORMAL),
                hint("/help", "/help", HINT_NORMAL),
                hint("^Q:quit", "^Q", HINT_CRITICAL),
            ],
            FocusPane::Subagent => match state.subagent_view {
                SubagentViewMode::Graph => vec![
                    hint("↑/↓:node", "↑/↓", HINT_IMPORTANT),
                    hint("Enter:chat", "Enter", HINT_IMPORTANT),
                    hint("Tab:pane", "Tab", HINT_IMPORTANT),
                    hint("g/^G:hide", "g/^G", HINT_NORMAL),
                    hint("Esc:main chat", "Esc", HINT_IMPORTANT),
                    hint("^Q:quit", "^Q", HINT_CRITICAL),
                ],
                SubagentViewMode::Chat(_) => vec![
                    hint("Enter:send", "Enter", HINT_IMPORTANT),
                    hint("←/→:edit", "←/→", HINT_NORMAL),
                    if state.subagent_input.is_empty() {
                        hint("End:live", "End", HINT_IMPORTANT)
                    } else {
                        hint("End:line end", "End", HINT_IMPORTANT)
                    },
                    hint("^W/^U:del", "^W", HINT_NORMAL),
                    hint("↑/↓:scroll", "↑/↓", HINT_NORMAL),
                    hint("wheel:scroll", "wheel", HINT_OPTIONAL),
                    hint("Esc:back", "Esc", HINT_IMPORTANT),
                    hint("Tab:pane", "Tab", HINT_IMPORTANT),
                    hint("^G:hide", "^G", HINT_NORMAL),
                    hint("^Q:quit", "^Q", HINT_CRITICAL),
                ],
            },
        };
        if state.login.is_some() {
            hints = vec![
                hint("↑/↓:select", "↑/↓", HINT_IMPORTANT),
                hint("j/k:select", "j/k", HINT_NORMAL),
                hint("Enter:sign in / set key", "Enter", HINT_IMPORTANT),
                hint("x:remove key", "x", HINT_NORMAL),
                hint("c:copy cmd", "c", HINT_NORMAL),
                hint("r:refresh", "r", HINT_NORMAL),
                hint("Esc:close", "Esc", HINT_CRITICAL),
            ];
        } else if !state.pending_approvals.is_empty() {
            // One modal at a time: advertise the queue advance, not the pane keys.
            hints = vec![
                hint("y:allow", "y", HINT_CRITICAL),
                hint("n/Esc:deny", "n", HINT_CRITICAL),
                hint("^C:deny front", "^C", HINT_IMPORTANT),
                hint("then next queued", "next", HINT_OPTIONAL),
            ];
        }
        match state.banner.as_ref().or(state.status_msg.as_ref()) {
            Some(msg) => {
                // Keep the message readable and the focus hints available beside it.
                let msg_budget = (width / 2).max(20);
                let lead = format!(" {}  |", truncate(msg, msg_budget));
                fit_hint_items(&lead, &hints, width, "  ")
            }
            None => fit_hint_items(" ", &hints, width, "  "),
        }
    };
    let help = Paragraph::new(help_line).style(Style::default().add_modifier(Modifier::DIM));
    frame.render_widget(help, root_chunks[2]);

    // The Connections overlay is drawn last so it covers panes and popups.
    draw_login_modal(frame, state);
}
