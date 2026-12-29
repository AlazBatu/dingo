//! Draws the window. One conversation fills it; every other screen opens over it.

use super::*;
use ratatui::buffer::Buffer;
use unicode_width::UnicodeWidthStr;

/// Column of the lane, shared with [`render_trail`].
const LANE_X: u16 = 1;
/// Column of the text in the message box.
const INPUT_X: u16 = 7;
/// First row below the title.
const TOP: u16 = 2;
/// From this width on, the changed files stand beside the change.
const WIDE: u16 = 100;

pub(crate) type Spans = Vec<Span<'static>>;

fn text(content: impl Into<String>, ink: Ink) -> Span<'static> {
    Span::styled(content.into(), theme::ink(ink))
}

fn strong(content: impl Into<String>, ink: Ink) -> Span<'static> {
    Span::styled(content.into(), theme::bold(ink))
}

fn width_of(spans: &[Span<'_>]) -> u16 {
    spans
        .iter()
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
        .sum::<usize>()
        .min(u16::MAX as usize) as u16
}

/// Writes `spans` from column `x`, cut at the right edge.
fn put(buf: &mut Buffer, x: u16, y: u16, spans: &[Span<'static>]) {
    let area = buf.area;
    if y < area.height && x < area.width {
        buf.set_line(x, y, &Line::from(spans.to_vec()), area.width - x);
    }
}

/// Writes `spans` so that they end one column before the right edge.
fn put_right(buf: &mut Buffer, y: u16, spans: &[Span<'static>]) {
    let x = buf.area.width.saturating_sub(width_of(spans) + 1);
    put(buf, x, y, spans);
}

/// The title of a screen that opened over the conversation, and what it shows.
fn heading(title: &str, about: &str) -> Spans {
    let mut spans = glasses().to_vec();
    spans.push(strong(title.to_owned(), Ink::Text));
    if !about.is_empty() {
        spans.push(text(format!("  {about}"), Ink::Soft));
    }
    spans
}

/// Draws the name above a page of `rows` rows, if the window has room for both. Returns the
/// first row below it.
fn draw_name(buf: &mut Buffer, rows: usize) -> u16 {
    let logo = logo_lines();
    let below = logo.len() as u16 + 2;
    if usize::from(buf.area.height) < usize::from(below) + rows + 2 {
        return 0;
    }
    for (idx, line) in logo.iter().enumerate() {
        put(buf, 1, 1 + idx as u16, &line.spans);
    }
    below
}

fn mark_row(buf: &mut Buffer, y: u16, from: u16, to: u16) {
    let area = Rect::new(from, y, to.saturating_sub(from), 1).intersection(buf.area);
    buf.set_style(area, theme::row());
}

/// `Tab sessions   F1 keys`.
fn hint_spans(hints: &[(&str, &str)]) -> Spans {
    let mut spans = Vec::new();
    for (idx, (key, what)) in hints.iter().enumerate() {
        if idx > 0 {
            spans.push(Span::raw("   "));
        }
        spans.push(text(*key, Ink::Soft));
        spans.push(text(format!(" {what}"), Ink::Mute));
    }
    spans
}

/// The bottom row: how things are on the left, the keys that work here on the right. Keys
/// that do not fit are left out from the front, so the last one always stays.
pub(crate) fn footer(buf: &mut Buffer, state: &AttachState, left: Spans, hints: &[(&str, &str)]) {
    let y = buf.area.height - 1;
    let news = state.banner.as_ref().or(state.status_msg.as_ref());
    let left = match news {
        _ if state.reconnecting => vec![text("Dingo does not answer. Trying again.", Ink::Wait)],
        Some(news) => vec![text(news.clone(), Ink::Text)],
        // The conversation shows the approval itself.
        None if state.screen != Screen::Chat
            && state.front().is_some_and(
                |front| !matches!(front, Front::Question(question) if question.assumed),
            ) =>
        {
            vec![text("An agent waits for your answer", Ink::Wait)]
        }
        None => left,
    };
    let room = buf.area.width.saturating_sub(4);
    let left_width = width_of(&left).min(room * 3 / 5);
    let mut shown = hints;
    while shown.len() > 1 && width_of(&hint_spans(shown)) + left_width > room {
        shown = &shown[1..];
    }
    let hints = hint_spans(shown);
    let left_room = room.saturating_sub(width_of(&hints)) as usize;
    put(buf, 1, y, &cut_spans(left, left_room));
    put_right(buf, y, &hints);
}

/// Cuts `spans` to `width` columns and marks the cut.
fn cut_spans(spans: Spans, width: usize) -> Spans {
    if usize::from(width_of(&spans)) <= width {
        return spans;
    }
    let mut out = Vec::new();
    let mut left = width.saturating_sub(1);
    for span in spans {
        let mut kept = String::new();
        for ch in span.content.chars() {
            let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
            if w > left {
                kept.push('…');
                out.push(Span::styled(kept, span.style));
                return out;
            }
            left -= w;
            kept.push(ch);
        }
        out.push(Span::styled(kept, span.style));
    }
    out
}

pub(crate) fn draw_attach_ui(frame: &mut ratatui::Frame<'_>, state: &mut AttachState) {
    state.last_rows.clear();
    state.approval_changed();
    let area = frame.area();
    // Any row can be selected. A screen with longer text says where that text is.
    state.text_area = Some(TextArea {
        bottom: area.height,
        ..TextArea::default()
    });
    if area.width < 40 || area.height < 12 {
        let note = "Dingo needs a window of at least 40 by 12.";
        put(frame.buffer_mut(), 0, 0, &[text(note, Ink::Text)]);
        return;
    }
    match state.screen {
        Screen::Chat => draw_chat(frame, state),
        Screen::Sessions => draw_sessions(frame, state),
        Screen::Changes => draw_changes(frame, state),
        Screen::Agents => draw_agents(frame, state),
        Screen::Help => draw_help(frame, state),
        Screen::Page => draw_page(frame, state),
    }
    state.finish_frame(frame.buffer_mut());
    draw_login_modal(frame, state);
}

// ---------------------------------------------------------------- conversation

fn draw_chat(frame: &mut ratatui::Frame<'_>, state: &mut AttachState) {
    let area = frame.area();
    let selected = state.selected_run_id().filter(|_| !state.new_session_draft);
    let empty = selected.is_none() && state.draft_entries.is_empty();

    let input_width = area.width.saturating_sub(INPUT_X + 1).max(1);
    state.last_input_width = input_width;
    let noting = state.questions.noting.is_some();
    let box_text = state.note_input().cloned();
    let box_text = box_text.unwrap_or_else(|| state.input_buf.clone());
    let input = box_text.as_str().to_owned();
    let input_rows = visual_lines(&input, input_width as usize);
    let shown_rows = input_rows
        .len()
        .clamp(1, (area.height as usize / 3).clamp(1, 10));

    let waiting = queue_rows(state, selected.as_deref(), area.width);
    let used = shown_rows - 1 + waiting.len();
    let asking = asked(state, area.width, area.height.saturating_sub(used as u16));
    state.questions.follow = false;
    // The start screen has no room for a question.
    let empty = empty && asking.is_none();
    if let Some(asked) = &asking {
        state.approval_scroll = asked.from;
    }
    (state.approval_rest, state.approval_page) = asking
        .as_ref()
        .map_or((0, 0), |asked| (asked.rest, asked.page));
    let footer_rows = 2;
    let mut input_y = area.height - footer_rows - shown_rows as u16;
    let lane = if asking.is_some() {
        asking.as_ref().map_or(Ink::Accent, |asked| asked.ink)
    } else {
        Ink::Accent
    };
    let dashed = asking.is_some();
    let mark = if dashed { "┆" } else { "│" };

    if empty {
        // A low window has room for the name, but not for its drawing.
        let logo = if area.height >= 18 {
            logo_lines()
        } else {
            vec![Line::from(strong("Dingo", Ink::Text))]
        };
        // The drawing, a gap, the folder, the news, two rows of lane, the message box.
        let height = logo.len() as u16 + 5 + shown_rows as u16;
        let top = area.height.saturating_sub(footer_rows + height) / 2;
        draw_start(frame.buffer_mut(), state, top, &logo);
        let below = top + logo.len() as u16 + 3;
        for y in below..below + 2 {
            put(frame.buffer_mut(), LANE_X, y, &[text(mark, lane)]);
        }
        input_y = below + 2;
    } else {
        draw_title(frame.buffer_mut(), state, selected.as_deref());
    }

    // From the message box upwards: waiting messages, the open question, the conversation.
    let mut bottom = input_y;
    if !empty && asking.is_none() {
        bottom -= 1;
        put(frame.buffer_mut(), LANE_X, bottom, &[text(mark, lane)]);
    }
    let asking = asking.map(|asked| asked.rows).unwrap_or_default();
    for rows in [waiting, asking] {
        let space = bottom.saturating_sub(TOP) as usize;
        let from = rows.len().saturating_sub(space);
        let kept = &rows[from..];
        bottom -= kept.len() as u16;
        for (idx, row) in kept.iter().enumerate() {
            put(frame.buffer_mut(), 0, bottom + idx as u16, &row.spans);
        }
    }
    if !empty {
        draw_trail(
            frame.buffer_mut(),
            state,
            selected.as_deref(),
            bottom,
            mark,
            lane,
        );
    }

    // The message box is the end of the trail.
    let (row, col) = wrapped_cursor_position(&input, box_text.cursor(), input_width as usize);
    let scroll = scroll_for_cursor(row, shown_rows, input_rows.len());
    let buf = frame.buffer_mut();
    put(
        buf,
        LANE_X,
        input_y,
        &[text("╰──", lane), Span::raw(" "), strong("›", lane)],
    );
    if input.is_empty() {
        let hint = if noting {
            "Write a note for the agent".to_owned()
        } else {
            placeholder(state, selected.as_deref())
        };
        put(buf, INPUT_X, input_y, &[text(hint, Ink::Mute)]);
    }
    for (idx, line) in input_rows.iter().skip(scroll).take(shown_rows).enumerate() {
        put(
            buf,
            INPUT_X,
            input_y + idx as u16,
            &[text(line.clone(), Ink::Text)],
        );
    }
    draw_suggestions(buf, state, input_y);

    let left = status_spans(state, selected.as_deref());
    let working = selected
        .as_deref()
        .is_some_and(|id| state.active_run_ids.contains(id));
    let hints: &[(&str, &str)] = if working {
        &[
            ("Ctrl+D", "changes"),
            ("Esc", "stop"),
            ("Tab", "sessions"),
            ("F1", "keys"),
        ]
    } else if empty {
        &[
            ("Shift+Tab", "plan first"),
            ("Tab", "sessions"),
            ("F1", "keys"),
        ]
    } else {
        &[("Ctrl+D", "changes"), ("Tab", "sessions"), ("F1", "keys")]
    };
    footer(buf, state, left, hints);
    if state.login.is_none() {
        frame.set_cursor_position(Position::new(
            (INPUT_X + col as u16).min(area.width - 1),
            input_y + row.saturating_sub(scroll) as u16,
        ));
    }
}

fn draw_start(buf: &mut Buffer, state: &AttachState, top: u16, logo: &[Line<'static>]) {
    for (idx, line) in logo.iter().enumerate() {
        put(buf, LANE_X, top + idx as u16, &line.spans);
    }
    let y = top + logo.len() as u16 + 1;
    let room = buf.area.width.saturating_sub(LANE_X + 1) as usize;
    // The end of a path says more than its start.
    let path = truncate_start(&project_label(&state.project_root), room);
    put(buf, LANE_X, y, &[text(path, Ink::Mute)]);
    let items = session_items(state);
    let count = |group| items.iter().filter(|item| item.group == group).count();
    let (waiting, working) = (count(Group::Waiting), count(Group::Working));
    let news = match (waiting, working) {
        (0, 0) => None,
        (0, 1) => Some(text("1 session is working", Ink::Accent)),
        (0, n) => Some(text(format!("{n} sessions are working"), Ink::Accent)),
        (1, _) => Some(text("1 session waits for you", Ink::Wait)),
        (n, _) => Some(text(format!("{n} sessions wait for you"), Ink::Wait)),
    };
    if let Some(news) = news {
        put(buf, LANE_X, y + 1, &[news]);
    }
}

fn draw_title(buf: &mut Buffer, state: &AttachState, selected: Option<&str>) {
    let Some(run) = selected.and_then(|id| state.run(id)) else {
        put(buf, 1, 0, &[text("New session", Ink::Soft)]);
        return;
    };
    let (note, ink) = state.run_note(run);
    let mark = match ink {
        Ink::Wait => "◆",
        Ink::Accent => "●",
        Ink::Good => "✓",
        Ink::Bad => "✕",
        _ => "○",
    };
    let note = if ink == Ink::Accent {
        "working".to_owned()
    } else {
        note
    };
    let right = [text(format!("{mark} {note}"), ink)];
    let mut left = Vec::new();
    let parent = run.parent_run_id.as_deref().and_then(|id| state.run(id));
    if let Some(parent) = parent {
        left.push(text(
            format!("{} › ", truncate(&state.run_title(parent), 30)),
            Ink::Mute,
        ));
        left.push(strong(
            format!("{} ", run.display_name()),
            theme::role_ink(&run.role_name),
        ));
    }
    left.push(text(state.run_title(run), Ink::Soft));
    let room = buf.area.width.saturating_sub(width_of(&right) + 4) as usize;
    put(buf, 1, 0, &cut_spans(left, room));
    put_right(buf, 0, &right);
}

fn draw_trail(
    buf: &mut Buffer,
    state: &mut AttachState,
    selected: Option<&str>,
    bottom: u16,
    mark: &'static str,
    lane: Ink,
) {
    let width = buf.area.width as usize - 1;
    let height = bottom.saturating_sub(TOP) as usize;
    let draft;
    let tail = selected
        .map(|id| tail_rows(state, id, width))
        .unwrap_or_default();
    state.ensure_chat_cache(selected, width);
    let lines: &[Line<'static>] = match (&state.render_cache, selected) {
        (Some(cache), Some(_)) => &cache.lines,
        _ => {
            draft = render_trail(&TrailInput {
                entries: &state.draft_entries,
                agents: &|_| Vec::new(),
                lane: Ink::Accent,
                width,
                show_steps: false,
            })
            .lines;
            &draft
        }
    };
    let total = lines.len() + tail.len();
    let max_scroll = total.saturating_sub(height);
    let scroll = if state.auto_scroll {
        max_scroll
    } else {
        state.scroll.min(max_scroll)
    };
    let shown = lines.iter().chain(&tail).skip(scroll).take(height);
    let mut y = TOP;
    for line in shown {
        put(buf, 0, y, &line.spans);
        y += 1;
    }
    for y in y..bottom {
        put(buf, LANE_X, y, &[text(mark, lane)]);
    }
    if scroll < max_scroll && height > 2 {
        let words = if state.unseen_below {
            "New text below"
        } else {
            "More below"
        };
        let hint = [
            text(format!("  {words}  "), Ink::Accent),
            text("End", Ink::Soft),
        ];
        let x = buf.area.width.saturating_sub(width_of(&hint) + 1);
        put(buf, x, bottom - 1, &hint);
    }
    let entries = selected
        .and_then(|id| state.buffers.get(id))
        .unwrap_or(&state.draft_entries);
    state.text_area = Some(TextArea {
        top: TOP,
        bottom,
        left: text_column(entries) as u16,
        first: scroll,
    });
    state.scroll = scroll;
    state.last_max_scroll = max_scroll;
    if scroll >= max_scroll {
        state.unseen_below = false;
    }
}

/// Rows after the last entry: what the agent does now, or what the person can do next.
fn tail_rows(state: &AttachState, run_id: &str, width: usize) -> Vec<Line<'static>> {
    let Some(run) = state.run(run_id) else {
        return Vec::new();
    };
    let lane = theme::role_ink(&run.role_name);
    let gap = Line::from(vec![Span::raw(" "), text("│", lane)]);
    let entries = state.buffers.get(run_id).map(Vec::as_slice).unwrap_or(&[]);
    let pad = text_column(entries) - 2;
    let row = |mark: Span<'static>, mut spans: Spans| {
        let mut all = vec![Span::raw(" "), mark, Span::raw(" ".repeat(pad))];
        all.append(&mut spans);
        Line::from(cut_spans(all, width))
    };
    if state.active_run_ids.contains(run_id) {
        if state.pending_approvals.iter().any(|a| a.run_id == run_id) {
            return Vec::new();
        }
        let mark = if state.spinner_frame % 6 < 3 {
            "●"
        } else {
            "○"
        };
        let mut spans = vec![text(
            state
                .live_status_line(run_id)
                .unwrap_or_else(|| "Thinking".to_owned()),
            Ink::Soft,
        )];
        if let Some(started) = state.turn_started.get(run_id) {
            spans.push(text(
                format!("   {}", duration(started.elapsed())),
                Ink::Mute,
            ));
        }
        return vec![gap, row(text(mark, lane), spans)];
    }
    if run.status != RunStatus::ReadyForMerge {
        return Vec::new();
    }
    let mut spans = vec![strong("Ready to merge", Ink::Good)];
    if let Some(diff) = state.diffs.get(run_id) {
        let files = parse_diff(diff);
        let (added, removed) = change_totals(&files);
        spans.push(text(
            format!(
                "   {} {}",
                files.len(),
                if files.len() == 1 { "file" } else { "files" }
            ),
            Ink::Soft,
        ));
        spans.push(text(format!("  +{added}"), Ink::Good));
        spans.push(text(format!(" −{removed}"), Ink::Bad));
    }
    spans.push(text("   Ctrl+D shows the changes", Ink::Mute));
    vec![gap, row(text("✓", Ink::Good), spans)]
}

/// `48 s`, `3 min 12 s`, `1 h 5 min`.
fn duration(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    match seconds {
        0..=59 => format!("{seconds} s"),
        60..=3599 => format!("{} min {} s", seconds / 60, seconds % 60),
        _ => format!("{} h {} min", seconds / 3600, seconds % 3600 / 60),
    }
}

fn queue_rows(state: &AttachState, selected: Option<&str>, width: u16) -> Vec<Line<'static>> {
    let Some(waiting) = selected.and_then(|id| state.queued.get(id)) else {
        return Vec::new();
    };
    let mut rows = vec![Line::from(vec![Span::raw(" "), text("┆", Ink::Accent)])];
    for message in waiting {
        rows.push(Line::from(cut_spans(
            vec![
                Span::raw(" "),
                text("┆ ", Ink::Accent),
                text("Next  ", Ink::Mute),
                text(
                    message
                        .text
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" "),
                    Ink::Soft,
                ),
            ],
            width as usize - 2,
        )));
    }
    rows
}

fn placeholder(state: &AttachState, selected: Option<&str>) -> String {
    if state.plan_first {
        return "What should the plan cover?".to_owned();
    }
    let Some(run) = selected.and_then(|id| state.run(id)) else {
        return match &state.draft_bot {
            Some((_, name)) => format!("What should {name} do?"),
            None => "What should the pack do?".to_owned(),
        };
    };
    if state.front().is_some() {
        return "Write a message, or answer above".to_owned();
    }
    if state.active_run_ids.contains(&run.id) {
        return "Write the next message. It is sent when this turn ends.".to_owned();
    }
    let who = if run.parent_run_id.is_some() {
        run.display_name()
    } else {
        role_label(&run.role_name)
    };
    format!("Message {who}")
}

/// Model, effort and permissions of the next turn.
fn status_spans(state: &mut AttachState, selected: Option<&str>) -> Spans {
    let run = selected.and_then(|id| state.run(id)).cloned();
    let mut spans = Vec::new();
    if state.plan_first {
        spans.push(text("Plan first   ", Ink::Accent));
    }
    let mut parts = Vec::new();
    match &run {
        Some(run) => {
            let route = run.routing.clone().unwrap_or_default();
            let provider = route.provider.unwrap_or(run.provider);
            parts.push(route.model.unwrap_or_else(|| provider.to_string()));
            parts.extend(route.effort.map(|effort| effort.as_str().to_owned()));
        }
        None => {
            parts.push(state.new_session_target_label());
            parts.extend(state.effort.map(|effort| effort.as_str().to_owned()));
        }
    }
    parts.push(
        match state.permission_mode {
            PermissionMode::Auto => "works on its own",
            PermissionMode::Ask => "asks first",
            PermissionMode::ReadOnly => "changes nothing",
        }
        .to_owned(),
    );
    if let Some(run) = &run {
        let used = context_pct_label(state, run);
        if used != "0%" && used != "-" {
            parts.push(format!("{used} of memory"));
        }
    }
    spans.push(text(parts.join("  "), Ink::Mute));
    spans
}

fn draw_suggestions(buf: &mut Buffer, state: &mut AttachState, input_y: u16) {
    let suggestions = state.open_suggestions();
    if suggestions.is_empty() {
        return;
    }
    let height = suggestions
        .len()
        .min(10)
        .min(input_y.saturating_sub(1) as usize);
    let selected = state.slash_selected_idx.min(suggestions.len() - 1);
    let from = (selected + 1).saturating_sub(height);
    let top = input_y - height as u16;
    let label_width = suggestions
        .iter()
        .map(|s| UnicodeWidthStr::width(s.label.as_str()))
        .max()
        .unwrap_or(0)
        .clamp(14, 44) as u16;
    let area = buf.area;
    Clear.render(
        Rect::new(0, top.saturating_sub(1), area.width, height as u16 + 1),
        buf,
    );
    for (idx, item) in suggestions.iter().enumerate().skip(from).take(height) {
        let y = top + (idx - from) as u16;
        put(buf, LANE_X, y, &[text("│", Ink::Accent)]);
        let ink = if idx == selected {
            Ink::Accent
        } else {
            Ink::Text
        };
        put(
            buf,
            INPUT_X,
            y,
            &[text(truncate(&item.label, label_width as usize), ink)],
        );
        let room = area.width.saturating_sub(INPUT_X + label_width + 4) as usize;
        put(
            buf,
            INPUT_X + label_width + 2,
            y,
            &[text(truncate(&item.description, room), Ink::Mute)],
        );
        if idx == selected {
            mark_row(buf, y, INPUT_X - 1, area.width - 1);
        }
    }
}

// ---------------------------------------------------------------- questions

/// The open approval or question, drawn above the message box.
struct Asked {
    ink: Ink,
    rows: Vec<Line<'static>>,
    /// First line of the request on screen.
    from: usize,
    /// Lines of the request below what fits.
    rest: usize,
    /// Lines that fit at once.
    page: usize,
}

fn asked(state: &AttachState, width: u16, height: u16) -> Option<Asked> {
    let room = (width as usize).saturating_sub(12).min(100);
    let simple = |body: Vec<(String, Ink)>| -> Vec<(usize, Spans)> {
        body.into_iter()
            .enumerate()
            .map(|(idx, (line, ink))| {
                let span = if idx == 0 {
                    strong(line, ink)
                } else {
                    text(line, ink)
                };
                (0, vec![span])
            })
            .collect()
    };
    let mut hint = "← →  Enter";
    let mut place = (1, 1);
    let mut focus = None;
    let (ink, title, body, answers, pick) = if let Some(question) = &state.question {
        let (ink, title, body) = question_text(state, question);
        let body = body.lines().map(|line| (line.to_owned(), Ink::Text));
        let pick = state.question_pick;
        (ink, title, simple(body.collect()), question.answers(), pick)
    } else {
        let card = match state.front()? {
            Front::Approval(request) => {
                place = (
                    state.pending_approvals.position(),
                    state.pending_approvals.total(),
                );
                QuestionCard {
                    title: approval_title(state, request),
                    rows: simple(approval_lines(request)),
                    focus: 0,
                    answers: APPROVAL_ANSWERS,
                    hint,
                    waiting: place.1,
                }
            }
            Front::Question(question) => question_card(state, question),
            Front::Settled => settled_card(),
        };
        hint = card.hint;
        place.1 = card.waiting;
        focus = state.questions.follow.then_some(card.focus);
        (
            Ink::Wait,
            card.title,
            card.rows,
            card.answers,
            state.approval_pick,
        )
    };
    let lane = |mark: &'static str| vec![Span::raw(" "), text(mark, ink)];
    let row = |spans: Spans| {
        let mut all = lane("┆");
        all.push(Span::raw(" ".repeat(7)));
        all.extend(spans);
        Line::from(all)
    };
    let mut rows = vec![Line::from(lane("┆"))];
    let mut head = lane("◆");
    head.push(Span::raw(" ".repeat(7)));
    let count = if place.1 > 1 {
        format!("   {} of {}", place.0, place.1)
    } else {
        String::new()
    };
    let title_room = (width as usize).saturating_sub(10 + count.len());
    head.push(strong(truncate(&title, title_room), ink));
    head.push(text(count, Ink::Mute));
    rows.push(Line::from(head));
    rows.push(Line::from(lane("┆")));
    let mut focus_line = None;
    let mut lines: Vec<Spans> = Vec::new();
    for (idx, (indent, spans)) in body.into_iter().enumerate() {
        if focus == Some(idx) {
            focus_line = Some(lines.len());
        }
        for line in wrap_line(Line::from(spans), room - indent) {
            let mut spans = vec![Span::raw(" ".repeat(indent))];
            spans.extend(line.spans);
            lines.push(spans);
        }
    }
    // The title, the message box and the rows around the request need the rest of the window.
    let page = (height as usize).saturating_sub(12).clamp(3, 30);
    let mut from = state.approval_scroll;
    if state.question.is_some() {
        from = 0;
    } else if let Some(line) = focus_line {
        from = line;
    }
    let from = from.min(lines.len().saturating_sub(page));
    let rest = lines.len().saturating_sub(from + page);
    let count = lines.len();
    rows.extend(lines.into_iter().skip(from).take(page).map(row));
    if count > page {
        let place = format!(
            "Lines {} to {} of {count}",
            from + 1,
            (from + page).min(count)
        );
        // On a question the arrows choose an option, and Enter reads on.
        let approval = matches!(state.front(), Some(Front::Approval(_)));
        let key = match (approval, rest) {
            (true, _) => "   ↑ ↓",
            (false, 0) => "",
            _ => "   Enter",
        };
        let what = if key.is_empty() { "" } else { " read on" };
        rows.push(row(vec![
            text(place, Ink::Wait),
            text(key, Ink::Soft),
            text(what, Ink::Mute),
        ]));
    }
    rows.push(Line::from(lane("┆")));
    // An answer needs an empty message box, so that no typed letter or Enter can give it.
    let live = state.question.is_some() || state.input_buf.is_empty();
    let mut spans = Vec::new();
    for (idx, answer) in answers.iter().enumerate() {
        let label = format!(" {answer} ");
        spans.push(if live && idx == pick {
            Span::styled(label, theme::chosen(ink))
        } else {
            text(label, Ink::Soft)
        });
        spans.push(Span::raw("  "));
    }
    spans.push(if live {
        text(format!(" {hint}"), Ink::Mute)
    } else {
        text(" Send or clear your message, then answer", Ink::Mute)
    });
    rows.push(row(spans));
    rows.push(Line::from(lane("┆")));
    Some(Asked {
        ink,
        rows,
        from,
        rest,
        page,
    })
}

fn question_text(state: &AttachState, question: &Question) -> (Ink, String, String) {
    let title = question
        .run_id()
        .and_then(|id| state.run(id))
        .map_or_else(|| "this session".to_owned(), |run| state.run_title(run));
    let title = truncate(&title, 60);
    match question {
        Question::Permissions => (
            Ink::Wait,
            "What may agents do?".to_owned(),
            "This counts for every session that starts its next turn.".to_owned(),
        ),
        Question::Merge { run_id } => {
            let base = state
                .run(run_id)
                .and_then(|run| run.base_branch.clone())
                .unwrap_or_else(|| "your branch".to_owned());
            let files = state.diffs.get(run_id).map(|diff| parse_diff(diff).len());
            let what = match files {
                Some(1) => "1 file changes in your project.".to_owned(),
                Some(n) => format!("{n} files change in your project."),
                None => "The changes go into your project.".to_owned(),
            };
            (
                Ink::Accent,
                format!("Merge into {base}?"),
                format!("{title}\n{what}"),
            )
        }
        Question::Delete { .. } => (
            Ink::Bad,
            "Delete this session?".to_owned(),
            format!("{title}\nThe conversation and its unmerged changes are gone for good."),
        ),
        Question::Rewind { steps, .. } => (
            Ink::Wait,
            format!(
                "Go back {}?",
                if *steps == 1 {
                    "one turn".to_owned()
                } else {
                    format!("{steps} turns")
                }
            ),
            format!("{title}\nThe conversation and the files these turns changed go back."),
        ),
    }
}

/// Puts the open question over the bottom of another screen. Returns the first row it uses.
fn draw_question(buf: &mut Buffer, state: &AttachState) -> u16 {
    let end = buf.area.height - 1;
    if state.question.is_none() {
        return end;
    }
    let Some(Asked { rows, .. }) = asked(state, buf.area.width, buf.area.height) else {
        return end;
    };
    let top = end.saturating_sub(rows.len() as u16);
    Clear.render(Rect::new(0, top, buf.area.width, end - top), buf);
    for (idx, row) in rows.iter().enumerate() {
        put(buf, 0, top + idx as u16, &row.spans);
    }
    top
}

const ANSWER_HINTS: &[(&str, &str)] = &[("← →", "choose"), ("Enter", "answer"), ("Esc", "cancel")];

// ---------------------------------------------------------------- sessions

enum ListRow {
    Blank,
    Head(&'static str),
    Entry(usize),
}

fn draw_sessions(frame: &mut ratatui::Frame<'_>, state: &mut AttachState) {
    let area = frame.area();
    let entries = list_entries(state);
    state.list_sel = state.list_sel.min(entries.len().saturating_sub(1));
    let buf = frame.buffer_mut();
    put(buf, 1, 0, &heading("Sessions", ""));
    let scope = if state.show_all_projects {
        ("all projects".to_owned(), "only this one")
    } else {
        (project_label(&state.project_root), "all projects")
    };
    put_right(
        buf,
        0,
        &[
            text(format!("{}   ", truncate_start(&scope.0, 40)), Ink::Mute),
            text("Ctrl+A", Ink::Soft),
            text(format!(" {}", scope.1), Ink::Mute),
        ],
    );
    put(buf, 1, 2, &[strong("› ", Ink::Accent)]);
    let query = state.session_query.as_str().to_owned();
    if query.is_empty() {
        put(
            buf,
            3,
            2,
            &[text("Find a session, a message or a command", Ink::Mute)],
        );
    } else {
        put(buf, 3, 2, &[text(query.clone(), Ink::Text)]);
    }

    let mut rows = Vec::new();
    let mut head = "";
    for (idx, entry) in entries.iter().enumerate() {
        let title = match entry {
            ListEntry::Session(item) => item.group.title(),
            ListEntry::Command(_) => "Commands",
        };
        if title != head {
            if !rows.is_empty() {
                rows.push(ListRow::Blank);
            }
            rows.push(ListRow::Head(title));
            head = title;
        }
        rows.push(ListRow::Entry(idx));
    }
    let top = 4;
    let end = draw_question(buf, state);
    let height = end.saturating_sub(top + 1) as usize;
    let selected = rows
        .iter()
        .position(|row| matches!(row, ListRow::Entry(idx) if *idx == state.list_sel))
        .unwrap_or(0);
    // The heading above the first entry stays visible with it.
    let first = if selected <= 1 { 0 } else { selected };
    state.list_top = state
        .list_top
        .min(first)
        .max((selected + 1).saturating_sub(height))
        .min(rows.len().saturating_sub(height));
    let now = dingo_core::store::now_ms();
    let mut clickable = Vec::new();
    for (offset, row) in rows.iter().skip(state.list_top).take(height).enumerate() {
        let y = top + offset as u16;
        match row {
            ListRow::Blank => {}
            ListRow::Head(title) => put(buf, 1, y, &[text(*title, Ink::Mute)]),
            ListRow::Entry(idx) => {
                clickable.push((y, *idx));
                let on = *idx == state.list_sel;
                match &entries[*idx] {
                    ListEntry::Session(item) => session_row(buf, state, item, y, on, now),
                    ListEntry::Command(command) => {
                        put(buf, 3, y, &[text(command.label.clone(), Ink::Text)]);
                        put(buf, 24, y, &[text(command.description.clone(), Ink::Mute)]);
                    }
                }
                if on {
                    mark_row(buf, y, 0, area.width);
                }
            }
        }
    }
    if entries.is_empty() {
        let words = if query.is_empty() {
            "No sessions yet. Ctrl+N starts the first one."
        } else {
            "Nothing matches. Esc clears the search."
        };
        put(buf, 3, top, &[text(words, Ink::Soft)]);
    }
    state.last_rows = clickable;
    let count = session_items(state).len();
    let left = if state.all_runs.len() >= SESSION_LIMIT {
        format!("The newest {SESSION_LIMIT} are listed. /search finds older ones.")
    } else {
        format!(
            "{count} {}",
            if count == 1 { "session" } else { "sessions" }
        )
    };
    let hints: &[(&str, &str)] = if state.question.is_some() {
        ANSWER_HINTS
    } else {
        &[
            ("Ctrl+X", "delete"),
            ("Ctrl+N", "new"),
            ("Enter", "open"),
            ("Esc", "back"),
        ]
    };
    footer(buf, state, vec![text(left, Ink::Mute)], hints);
    if state.question.is_none() {
        let (_, col) = wrapped_cursor_position(&query, state.session_query.cursor(), 500);
        frame.set_cursor_position(Position::new((3 + col as u16).min(area.width - 1), 2));
    }
}

fn session_row(
    buf: &mut Buffer,
    state: &AttachState,
    item: &SessionItem,
    y: u16,
    on: bool,
    now: i64,
) {
    let run = &state.runs[item.run_idx];
    let asking = item
        .agents
        .iter()
        .chain([&item.run_idx])
        .any(|&idx| state.waits_for_answer(&state.runs[idx].id));
    let working = item
        .agents
        .iter()
        .filter(|&&idx| state.active_run_ids.contains(&state.runs[idx].id))
        .count();
    let (note, ink) = match item.group {
        Group::Waiting if asking => ("waits for your answer".to_owned(), Ink::Wait),
        Group::Working if working == 1 => ("1 agent working".to_owned(), Ink::Accent),
        Group::Working if working > 1 => (format!("{working} agents working"), Ink::Accent),
        Group::Working => ("working".to_owned(), Ink::Accent),
        _ => state.run_note(run),
    };
    let mark = match item.group {
        Group::Waiting => "◆",
        _ if ink == Ink::Bad => "✕",
        _ if ink == Ink::Mute => "○",
        _ => "●",
    };
    let mark_ink = if item.group == Group::Earlier && ink == Ink::Good {
        Ink::Mute
    } else {
        ink
    };
    // The session's lane with a stop for each agent, as in the conversation.
    let mut lane = vec![text(mark, mark_ink)];
    for &idx in item.agents.iter().take(3) {
        lane.push(text("─", Ink::Line));
        lane.push(text("●", theme::role_ink(&state.runs[idx].role_name)));
    }
    if item.agents.len() > 3 {
        lane.push(text(format!("+{}", item.agents.len() - 3), Ink::Mute));
    }
    put(buf, 1, y, &lane);
    let note = if item.group == Group::Earlier && ink == Ink::Good {
        String::new()
    } else {
        note
    };
    let note = if state.show_all_projects && note.is_empty() {
        run.project_root
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    } else {
        note
    };
    let age = short_age(run.updated_at_ms, now);
    let width = buf.area.width;
    let title_x = 12;
    let age_x = width.saturating_sub(UnicodeWidthStr::width(age.as_str()) as u16 + 1);
    let note_x = width.saturating_sub(9 + UnicodeWidthStr::width(note.as_str()) as u16);
    let room = note_x.saturating_sub(title_x + 2) as usize;
    let style = if on {
        theme::bold(Ink::Text)
    } else {
        theme::ink(Ink::Soft)
    };
    put(
        buf,
        title_x,
        y,
        &[Span::styled(truncate(&state.run_title(run), room), style)],
    );
    let note_ink = if ink == Ink::Good || ink == Ink::Accent {
        Ink::Mute
    } else {
        ink
    };
    put(buf, note_x, y, &[text(note, note_ink)]);
    put(buf, age_x, y, &[text(age, Ink::Mute)]);
}

// ---------------------------------------------------------------- changes

fn draw_changes(frame: &mut ratatui::Frame<'_>, state: &mut AttachState) {
    let area = frame.area();
    let run_id = state.selected_run_id().unwrap_or_default();
    let title = state
        .run(&run_id)
        .map(|run| state.run_title(run))
        .unwrap_or_default();
    let files = state.diffs.get(&run_id).map(|diff| parse_diff(diff));
    let buf = frame.buffer_mut();
    let mut right = Vec::new();
    if let Some(files) = files.as_ref().filter(|files| !files.is_empty()) {
        let (added, removed) = change_totals(files);
        let count = files.len();
        right.push(text(
            format!("{count} {}  ", if count == 1 { "file" } else { "files" }),
            Ink::Mute,
        ));
        right.push(text(format!("+{added}"), Ink::Good));
        right.push(text(format!(" −{removed}"), Ink::Bad));
    }
    let room = area.width.saturating_sub(width_of(&right) + 4) as usize;
    let left = heading("Changes", &title);
    put(buf, 1, 0, &cut_spans(left, room));
    put_right(buf, 0, &right);

    let end = draw_question(buf, state);
    let mergeable = state.run(&run_id).is_some_and(can_merge);
    let mut clickable = Vec::new();
    let mut max_scroll = 0;
    match files.as_deref() {
        None => put(buf, 1, TOP, &[text("Reading the changes", Ink::Mute)]),
        Some([]) => {
            let words = "This session has no changes of its own to merge.";
            put(buf, 1, TOP, &[text(words, Ink::Soft)]);
        }
        Some(files) => {
            state.change_file = state.change_file.min(files.len() - 1);
            let file = &files[state.change_file];
            let height = end.saturating_sub(TOP + 3) as usize;
            let wide = area.width >= WIDE;
            let x = if wide { 36 } else { 1 };
            if wide {
                let from = (state.change_file + 1).saturating_sub(height);
                for (idx, file) in files.iter().enumerate().skip(from).take(height) {
                    let y = TOP + (idx - from) as u16;
                    clickable.push((y, idx));
                    put(
                        buf,
                        1,
                        y,
                        &[text(truncate_start(&file.path, 21), Ink::Soft)],
                    );
                    put(buf, 24, y, &[text(format!("+{}", file.added), Ink::Good)]);
                    if file.removed > 0 {
                        put(buf, 29, y, &[text(format!("−{}", file.removed), Ink::Bad)]);
                    }
                    if idx == state.change_file {
                        mark_row(buf, y, 0, 34);
                    }
                }
            }
            let mut head = Vec::new();
            if !wide && files.len() > 1 {
                let place = format!("{} of {}   ", state.change_file + 1, files.len());
                head.push(text(place, Ink::Mute));
            }
            head.push(strong(file.path.clone(), Ink::Text));
            if !file.note.is_empty() {
                head.push(text(format!("   {}", file.note), Ink::Mute));
            }
            put(buf, x, TOP, &head);
            max_scroll = file.lines.len().saturating_sub(height);
            state.change_scroll = state.change_scroll.min(max_scroll);
            state.text_area = Some(TextArea {
                top: TOP + 2,
                bottom: end.saturating_sub(1),
                left: x + 9,
                first: state.change_scroll,
            });
            for (idx, line) in file
                .lines
                .iter()
                .skip(state.change_scroll)
                .take(height)
                .enumerate()
            {
                let y = TOP + 2 + idx as u16;
                let (mark, ink) = match line.kind {
                    ChangeKind::Added => ("+", Ink::Good),
                    ChangeKind::Removed => ("−", Ink::Bad),
                    ChangeKind::Same => (" ", Ink::Soft),
                    ChangeKind::Part => ("", Ink::Mute),
                };
                if let Some(number) = line.number {
                    put(buf, x, y, &[text(format!("{number:>5}"), Ink::Line)]);
                }
                put(buf, x + 7, y, &[text(format!("{mark} {}", line.text), ink)]);
            }
        }
    }
    state.last_max_scroll = max_scroll;
    state.last_rows = clickable;
    let hints: &[(&str, &str)] = match (&state.question, mergeable) {
        (Some(_), _) => ANSWER_HINTS,
        (None, true) => &[
            ("↑ ↓", "scroll"),
            ("← →", "file"),
            ("c", "comment"),
            ("m", "merge"),
            ("Esc", "back"),
        ],
        (None, false) => &[("↑ ↓", "scroll"), ("← →", "file"), ("Esc", "back")],
    };
    let more = max_scroll.saturating_sub(state.change_scroll);
    let left = if more > 0 {
        vec![text(format!("{more} more lines"), Ink::Mute)]
    } else {
        Vec::new()
    };
    footer(buf, state, left, hints);
}

// ---------------------------------------------------------------- agents

/// All agents of the open session, whichever of them is open.
pub(crate) fn session_agents(state: &AttachState) -> Vec<AgentLine> {
    let Some((root, _)) = collect_root_and_descendants(&state.runs, state.selected_idx) else {
        return Vec::new();
    };
    state
        .children_of(&state.runs[root].id)
        .iter()
        .flat_map(|id| state.agent_lines(id))
        .collect()
}

fn draw_agents(frame: &mut ratatui::Frame<'_>, state: &mut AttachState) {
    let agents = session_agents(state);
    state.list_sel = state.list_sel.min(agents.len().saturating_sub(1));
    let root = collect_root_and_descendants(&state.runs, state.selected_idx)
        .map(|(root, _)| &state.runs[root]);
    let (root_id, title) = root
        .map(|run| (run.id.clone(), state.run_title(run)))
        .unwrap_or_default();
    let buf = frame.buffer_mut();
    let area = buf.area;
    let left = heading("Agents", &title);
    put(buf, 1, 0, &cut_spans(left, area.width as usize - 2));
    let plan = state
        .todos_by_run
        .get(&root_id)
        .cloned()
        .unwrap_or_default();
    let mut y = TOP;
    let end = area.height - 2;
    if agents.is_empty() {
        let words = "This session works alone. Alpha starts agents when a task has several parts.";
        put(buf, 1, y, &[text(words, Ink::Soft)]);
        y += 1;
    }
    let height = (end.saturating_sub(TOP) as usize)
        .saturating_sub(if plan.is_empty() {
            0
        } else {
            plan.len().min(8) + 2
        })
        .max(3);
    let from = (state.list_sel + 1).saturating_sub(height);
    let mut clickable = Vec::new();
    for (idx, agent) in agents.iter().enumerate().skip(from).take(height) {
        clickable.push((y, idx));
        let x = 1 + (agent.depth.min(4) as u16 - 1) * 2;
        let ink = theme::role_ink(&agent.role);
        put(
            buf,
            x,
            y,
            &[text(if agent.running { "◉" } else { "●" }, ink)],
        );
        put(
            buf,
            10,
            y,
            &[text(truncate(&role_label(&agent.role), 9), Ink::Mute)],
        );
        put(buf, 20, y, &agent_text(agent, area.width as usize - 21));
        if idx == state.list_sel {
            mark_row(buf, y, 0, area.width);
        }
        y += 1;
    }
    if !plan.is_empty() {
        y += 1;
        put(buf, 1, y, &[text("Plan", Ink::Mute)]);
        for item in &plan {
            y += 1;
            if y >= end {
                break;
            }
            let (mark, ink) = match item.status {
                TodoStatus::Completed => ("✓", Ink::Good),
                TodoStatus::InProgress => ("●", Ink::Accent),
                TodoStatus::Pending => ("○", Ink::Mute),
                TodoStatus::Cancelled => ("✕", Ink::Mute),
            };
            put(
                buf,
                1,
                y,
                &[
                    text(mark, ink),
                    Span::raw(" "),
                    text(item.content.clone(), Ink::Soft),
                ],
            );
        }
    }
    state.last_rows = clickable;
    footer(
        buf,
        state,
        Vec::new(),
        &[("↑ ↓", "choose"), ("Enter", "open"), ("Esc", "back")],
    );
}

// ---------------------------------------------------------------- keys

pub(crate) const KEYS: [(&str, &[(&str, &str)]); 3] = [
    (
        "Everywhere",
        &[
            ("Tab", "Sessions, search and commands"),
            ("Ctrl+N", "New session"),
            ("Ctrl+D", "Changes, and merge from there"),
            ("Ctrl+T", "Agents and the plan"),
            ("Ctrl+P", "Pages: routines, bots, notes, settings"),
            ("Ctrl+O", "Show or hide the steps"),
            ("Mouse", "Select text. It is copied at once."),
            ("F1", "This page"),
            ("Ctrl+C twice", "Close. Sessions keep working."),
        ],
    ),
    (
        "Message box",
        &[
            ("Enter", "Send"),
            ("Ctrl+J", "New line, also Alt+Enter"),
            ("Shift+Tab", "Plan first, change nothing"),
            ("Esc", "Stop the agent, from an empty box"),
            ("↑", "Take back a waiting or earlier message"),
            ("PgUp PgDn", "Scroll. End goes back down."),
            ("Ctrl+V", "Add a picture from the clipboard"),
            ("@ $ /", "Files, skills and commands"),
        ],
    ),
    (
        "Lists",
        &[
            ("↑ ↓ Enter", "Choose and open"),
            ("Ctrl+A", "All projects or only this one"),
            ("Ctrl+X", "Delete a session"),
            ("← →", "Next file, next answer"),
            ("m  c", "Merge or comment, on the Changes page"),
        ],
    ),
];

fn draw_help(frame: &mut ratatui::Frame<'_>, state: &mut AttachState) {
    let buf = frame.buffer_mut();
    let area = buf.area;
    let columns = if area.width >= 110 { 2 } else { 1 };
    let mut heights = [0usize; 2];
    let mut placed: Vec<(u16, usize, Spans)> = Vec::new();
    for (idx, (title, keys)) in KEYS.iter().enumerate() {
        let column = if columns == 2 { idx % 2 } else { 0 };
        let x = 1 + column as u16 * (area.width / 2);
        let start = heights[column];
        placed.push((x, start, vec![text(*title, Ink::Mute)]));
        for (row, (key, what)) in keys.iter().enumerate() {
            placed.push((
                x,
                start + 1 + row,
                vec![
                    strong(format!("{key:<14}"), Ink::Text),
                    text(*what, Ink::Soft),
                ],
            ));
        }
        heights[column] += keys.len() + 2;
    }
    let rows = heights[0].max(heights[1]);
    let name = draw_name(buf, rows + 1);
    put(buf, 1, name, &heading("Keys", ""));
    let top = name + TOP;
    let height = area.height.saturating_sub(top + 1) as usize;
    state.last_max_scroll = rows.saturating_sub(height + 1);
    state.list_top = state.list_top.min(state.last_max_scroll);
    for (x, row, spans) in placed {
        if row >= state.list_top && row - state.list_top < height {
            put(buf, x, top + (row - state.list_top) as u16, &spans);
        }
    }
    let hints: &[(&str, &str)] = if state.last_max_scroll > 0 {
        &[("↑ ↓", "scroll"), ("Esc", "back")]
    } else {
        &[("Esc", "back")]
    };
    footer(buf, state, Vec::new(), hints);
}

// ---------------------------------------------------------------- pages

fn draw_page(frame: &mut ratatui::Frame<'_>, state: &mut AttachState) {
    let area = frame.area();
    let Some(page) = state.page.take() else {
        return;
    };
    let (page, cursor) = draw_page_body(frame.buffer_mut(), state, page);
    let hints = page_hints(&page);
    let hints: Vec<(&str, &str)> = hints
        .iter()
        .map(|(key, what)| (key.as_str(), what.as_str()))
        .collect();
    let hints = if state.question.is_some() {
        ANSWER_HINTS.to_vec()
    } else {
        hints
    };
    let left = match (page.deleting, &page.error) {
        (Some(_), _) => vec![text("Press x again to delete it for good", Ink::Bad)],
        (None, Some(error)) => vec![text(error.clone(), Ink::Bad)],
        (None, None) => Vec::new(),
    };
    footer(frame.buffer_mut(), state, left, &hints);
    state.page = Some(page);
    if let Some((x, y)) = cursor.filter(|_| state.login.is_none()) {
        frame.set_cursor_position(Position::new(x.min(area.width - 1), y));
    }
}

fn draw_page_body(
    buf: &mut Buffer,
    state: &mut AttachState,
    mut page: Page,
) -> (Page, Option<(u16, u16)>) {
    let area = buf.area;
    let width = area.width;
    let open = page
        .reading
        .and_then(|idx| page.rows.as_ref()?.get(idx).cloned());
    let head = heading(
        page.kind.title(),
        open.as_ref().map_or("", |row| &row.title),
    );
    let note = open
        .as_ref()
        .map(|row| row.note.clone())
        .unwrap_or_default();
    let right = [text(note, Ink::Mute)];
    let room = width.saturating_sub(width_of(&right) + 4) as usize;
    let name = if page.kind == PageKind::Index {
        draw_name(buf, PageKind::ALL.len() + 1)
    } else {
        0
    };
    put(buf, 1, name, &cut_spans(head, room));
    put_right(buf, name, &right);

    let top = name + TOP;
    let mut end = draw_question(buf, state).min(area.height - 2);
    let mut cursor = None;
    if let Some(form) = &page.form {
        let rows = form_rows(form, width, area.height / 2);
        end = end.saturating_sub(rows.0.len() as u16);
        for (idx, spans) in rows.0.iter().enumerate() {
            put(buf, 0, end + idx as u16, spans);
        }
        let (x, row) = rows.1;
        state.last_input_width = width.saturating_sub(FORM_X + 1).max(1);
        cursor = Some((x, end + row));
    }

    let height = end.saturating_sub(top) as usize;
    if let Some(row) = &open {
        let room = (width as usize - 2).min(100);
        let lines: Vec<Line<'static>> = render_markdown(row.text.trim(), room)
            .into_iter()
            .flat_map(|line| wrap_line(line, room))
            .collect();
        let most = lines.len().saturating_sub(height);
        let talk = page.kind == PageKind::Rooms;
        // A discussion shows its newest words; scrolling counts from there.
        page.scroll = page.scroll.min(most);
        let from = if talk {
            most - page.scroll
        } else {
            page.scroll
        };
        for (idx, line) in lines.iter().skip(from).take(height).enumerate() {
            put(buf, 1, top + idx as u16, &line.spans);
        }
        return (page, cursor);
    }
    let Some(rows) = &page.rows else {
        let words = if page.error.is_some() { "" } else { "Loading" };
        put(buf, 1, top, &[text(words, Ink::Mute)]);
        return (page, cursor);
    };
    if rows.is_empty() && page.form.is_none() {
        put(buf, 1, top, &[text(page.kind.when_empty(), Ink::Soft)]);
    }
    state.list_sel = state.list_sel.min(rows.len().saturating_sub(1));
    let mut lines = Vec::new();
    for (idx, row) in rows.iter().enumerate() {
        let new_group = idx == 0 || rows[idx - 1].group != row.group;
        if new_group && !row.group.is_empty() {
            if idx > 0 {
                lines.push(None);
            }
            lines.push(Some(Err(row.group.clone())));
        }
        lines.push(Some(Ok(idx)));
    }
    let selected = lines
        .iter()
        .position(|line| matches!(line, Some(Ok(idx)) if *idx == state.list_sel))
        .unwrap_or(0);
    let from = (selected + 1).saturating_sub(height);
    let title_width = if page.kind == PageKind::Index {
        let titles = PageKind::ALL.iter().map(|page| page.title().len());
        titles.max().unwrap_or(0) as u16 + 3
    } else {
        0
    };
    for (offset, line) in lines.iter().skip(from).take(height).enumerate() {
        let y = top + offset as u16;
        match line {
            None => {}
            Some(Err(group)) => put(buf, 1, y, &[text(group.clone(), Ink::Mute)]),
            Some(Ok(idx)) => {
                let row = &rows[*idx];
                state.last_rows.push((y, *idx));
                let on = *idx == state.list_sel && page.form.is_none();
                let style = if on {
                    theme::bold(Ink::Text)
                } else {
                    theme::ink(Ink::Soft)
                };
                let note_room = (width / 2) as usize;
                let note = truncate(&row.note, note_room);
                let used = UnicodeWidthStr::width(note.as_str());
                let room = (width as usize).saturating_sub(used + 6);
                let title = Span::styled(truncate(&row.title, room), style);
                if title_width > 0 {
                    put(buf, 3, y, &[title]);
                    put(buf, 3 + title_width, y, &[text(row.note.clone(), row.tone)]);
                } else {
                    put(buf, 3, y, &[title]);
                    put_right(buf, y, &[text(note, row.tone)]);
                }
                if on {
                    mark_row(buf, y, 0, width);
                }
            }
        }
    }
    (page, cursor)
}

/// Column where the fields of a form start.
const FORM_X: u16 = 14;

/// The rows of a form, and the cell of the cursor inside them.
fn form_rows(form: &Form, width: u16, most: u16) -> (Vec<Spans>, (u16, u16)) {
    let lane = |mark: &'static str| vec![Span::raw(" "), text(mark, Ink::Accent)];
    let room = width.saturating_sub(FORM_X + 1).max(1) as usize;
    let mut rows = vec![lane("│")];
    if !form.title.is_empty() {
        let mut head = lane("●");
        head.push(Span::raw("  "));
        head.push(strong(form.title.clone(), Ink::Accent));
        rows.push(head);
        rows.push(lane("│"));
    }
    let mut cursor = (FORM_X, 0);
    let last = form.fields.len() - 1;
    for (idx, field) in form.fields.iter().enumerate() {
        let value = field.input.as_str();
        let mut lines = visual_lines(value, room);
        let (row, col) = wrapped_cursor_position(value, field.input.cursor(), room);
        // A long text shows the part around the cursor.
        let fits = (most as usize).saturating_sub(form.fields.len() + 4).max(1);
        let skip = scroll_for_cursor(row, fits, lines.len());
        lines = lines.into_iter().skip(skip).take(fits).collect();
        if idx == form.at {
            cursor = (FORM_X + col as u16, (rows.len() + row - skip) as u16);
        }
        let on = idx == form.at;
        for (line, content) in lines.iter().enumerate() {
            let mark = if idx == last && line + 1 == lines.len() {
                "╰──"
            } else {
                "│  "
            };
            let mut spans = lane(mark);
            let label = if line == 0 { field.label } else { "" };
            let ink = if on { Ink::Text } else { Ink::Mute };
            spans.push(text(format!("{label:<10}"), ink));
            if value.is_empty() {
                spans.push(text(field.hint, Ink::Mute));
            } else {
                spans.push(text(
                    content.clone(),
                    if on { Ink::Text } else { Ink::Soft },
                ));
            }
            rows.push(spans);
        }
    }
    if !form.error.is_empty() {
        rows.push(vec![Span::raw("     "), text(form.error.clone(), Ink::Bad)]);
    }
    (rows, cursor)
}
