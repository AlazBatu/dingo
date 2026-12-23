use super::*;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Hard cap on chat entries retained per run transcript. Oldest entries are
/// dropped first so long-lived sessions cannot grow without bound.
pub(crate) const MAX_CHAT_ENTRIES_PER_RUN: usize = 2_000;

/// Maximum number of run transcript buffers kept in memory at once. The least
/// recently used non-selected buffers are evicted when the cap is exceeded.
pub(crate) const MAX_CACHED_RUN_BUFFERS: usize = 16;

/// Drops the oldest entries so `entries` never exceeds [`MAX_CHAT_ENTRIES_PER_RUN`].
pub(crate) fn enforce_chat_cap(entries: &mut Vec<ChatEntry>) {
    if entries.len() > MAX_CHAT_ENTRIES_PER_RUN {
        let excess = entries.len() - MAX_CHAT_ENTRIES_PER_RUN;
        entries.drain(..excess);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StatusTag {
    Info,
    Worktree,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ChatEntry {
    User(String),
    AgentText {
        role: String,
        text: String,
    },
    Tool {
        role: String,
        summary: String,
        is_error: bool,
    },
    Verify {
        command: String,
        exit_code: i32,
        passed: bool,
    },
    Status {
        tag: StatusTag,
        text: String,
    },
}

pub(crate) fn apply_progress_to_entries(entries: &mut Vec<ChatEntry>, progress: &RunProgress) {
    match progress {
        RunProgress::RunStarted { prompt, .. } => {
            if entries.last() != Some(&ChatEntry::User(prompt.clone())) {
                entries.push(ChatEntry::User(prompt.clone()));
            }
        }
        RunProgress::StatusChanged {
            status,
            attempt,
            max_attempts,
        } => {
            entries.push(ChatEntry::Status {
                tag: StatusTag::Info,
                text: format!("{} (attempt {}/{})", status.as_str(), attempt, max_attempts),
            });
        }
        RunProgress::WorktreeCreated { branch, .. } => {
            entries.push(ChatEntry::Status {
                tag: StatusTag::Worktree,
                text: format!("worktree {branch}"),
            });
        }
        RunProgress::Agent { role, event } => {
            push_agent_event(entries, role, event);
        }
        RunProgress::Verification(res) => {
            push_verification(entries, res);
        }
        RunProgress::ReviewOutcome { approved, feedback } => {
            if *approved {
                entries.push(ChatEntry::Status {
                    tag: StatusTag::Info,
                    text: "review VERDICT: APPROVE".to_owned(),
                });
            } else {
                let msg = feedback.as_deref().unwrap_or("rejected");
                entries.push(ChatEntry::Status {
                    tag: StatusTag::Error,
                    text: format!("review VERDICT: REJECT: {msg}"),
                });
            }
        }
    }
}

pub(crate) fn push_agent_event(entries: &mut Vec<ChatEntry>, role: &str, event: &AgentEvent) {
    match event {
        AgentEvent::Started { cli, model, .. } => {
            let label = dingo_core::role_display_name(role);
            let text = match model {
                Some(m) => format!("{label} started ({cli} / {m})"),
                None => format!("{label} started ({cli})"),
            };
            entries.push(ChatEntry::Status {
                tag: StatusTag::Info,
                text,
            });
        }
        AgentEvent::TextDelta { text } => {
            if role == "user" {
                let trimmed = text.trim();
                if !trimmed.is_empty() && entries.last() != Some(&ChatEntry::User(text.clone())) {
                    entries.push(ChatEntry::User(text.clone()));
                }
                return;
            }
            if let Some(ChatEntry::AgentText {
                role: last_role,
                text: last_text,
            }) = entries.last_mut()
            {
                if last_role == role {
                    // Notices are whole messages, not pieces of a streamed one.
                    if role == "system" {
                        last_text.push('\n');
                    }
                    last_text.push_str(text);
                    return;
                }
            }
            entries.push(ChatEntry::AgentText {
                role: role.to_owned(),
                text: text.clone(),
            });
        }
        AgentEvent::ToolCall { name, input } => {
            entries.push(ChatEntry::Tool {
                role: role.to_owned(),
                summary: format_tool_call_summary(name, input),
                is_error: false,
            });
        }
        AgentEvent::ToolResult { name, is_error, .. } => {
            if *is_error {
                entries.push(ChatEntry::Tool {
                    role: role.to_owned(),
                    summary: format!("tool_result: {name} (error)"),
                    is_error: true,
                });
            }
        }
        AgentEvent::Thinking { .. } | AgentEvent::Usage { .. } => {}
        AgentEvent::Completed { summary } => {
            if let Some(text) = summary.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                let already_streamed = !matches!(role, "goal" | "system")
                    && matches!(
                        entries.last(),
                        Some(ChatEntry::AgentText { role: last_role, text: last_text })
                            if last_role == role && !last_text.trim().is_empty()
                    );
                if !already_streamed {
                    entries.push(ChatEntry::AgentText {
                        role: role.to_owned(),
                        text: text.to_owned(),
                    });
                }
            }
        }
        AgentEvent::Failed { message } => {
            let label = dingo_core::role_display_name(role);
            entries.push(ChatEntry::Status {
                tag: StatusTag::Error,
                text: format!("{label} failed: {message}"),
            });
        }
        AgentEvent::Unknown => {}
    }
}

pub(crate) fn push_verification(entries: &mut Vec<ChatEntry>, res: &VerificationResult) {
    if res.not_run {
        entries.push(ChatEntry::Status {
            tag: StatusTag::Error,
            text: format!("verify not run: {} ({})", res.command, res.detail()),
        });
        return;
    }
    entries.push(ChatEntry::Verify {
        command: res.command.clone(),
        exit_code: res.exit_code,
        passed: res.passed,
    });
}

fn role_label_and_color(role: &str) -> (String, Color) {
    let color = match dingo_core::role_id_for_name(role)
        .to_ascii_lowercase()
        .as_str()
    {
        "alpha" => Color::Cyan,
        "scout" => Color::Blue,
        "watchdog" => Color::Magenta,
        "hunter" => Color::Green,
        "goal" => Color::Yellow,
        "adviser" | "advisor" => Color::Cyan,
        _ => Color::Cyan,
    };
    let label = match role.trim().to_ascii_lowercase().as_str() {
        "goal" => "Goal".to_owned(),
        "adviser" | "advisor" => "Adviser".to_owned(),
        "" => "Agent".to_owned(),
        _ => dingo_core::role_display_name(role),
    };
    (label, color)
}

fn push_plain(spans: &mut Vec<Span<'static>>, text: &str, style: Style) {
    if !text.is_empty() {
        spans.push(Span::styled(text.to_owned(), style));
    }
}

/// Parses inline `**bold**` and `` `code` `` markers into styled spans.
///
/// Unclosed markers are left as literal text instead of being swallowed, and
/// slicing only happens on ASCII marker boundaries so multi-byte UTF-8 text is
/// never split mid-character.
fn markdown_inline_spans(text: &str, base: Style) -> Vec<Span<'static>> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut plain_start = 0usize;
    let mut i = 0usize;
    while i < text.len() {
        let rest = &text[i..];
        if rest.starts_with("**") {
            if let Some(rel) = text[i + 2..].find("**") {
                let end = i + 2 + rel;
                push_plain(&mut spans, &text[plain_start..i], base);
                let inner = text[i + 2..end].to_owned();
                if !inner.is_empty() {
                    spans.push(Span::styled(inner, base.add_modifier(Modifier::BOLD)));
                }
                i = end + 2;
                plain_start = i;
                continue;
            }
            break;
        }
        if rest.starts_with('`') {
            if let Some(rel) = text[i + 1..].find('`') {
                let end = i + 1 + rel;
                push_plain(&mut spans, &text[plain_start..i], base);
                let inner = text[i + 1..end].to_owned();
                if !inner.is_empty() {
                    spans.push(Span::styled(inner, base.fg(Color::Yellow)));
                }
                i = end + 1;
                plain_start = i;
                continue;
            }
            break;
        }
        let step = rest.chars().next().map(char::len_utf8).unwrap_or(1);
        i += step;
    }
    push_plain(&mut spans, &text[plain_start..], base);
    spans
}

fn split_markdown_heading(line: &str) -> Option<(&str, Style)> {
    if let Some(content) = line.strip_prefix("### ") {
        return Some((
            content,
            Style::default()
                .fg(Color::Blue)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if let Some(content) = line.strip_prefix("## ") {
        return Some((
            content,
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if let Some(content) = line.strip_prefix("# ") {
        return Some((
            content,
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
        ));
    }
    None
}

/// Fallback width used when the terminal size cannot be detected (`COLUMNS`
/// unset and the process has no tty, e.g. piped output or tests).
const DEFAULT_MARKDOWN_WIDTH: usize = 100;

/// Minimum readable content width per table column. Below this the horizontal
/// grid is abandoned in favour of a vertical "label: value" list.
const MIN_TABLE_COL_WIDTH: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TableAlign {
    Left,
    Center,
    Right,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MarkdownTable {
    headers: Vec<String>,
    aligns: Vec<TableAlign>,
    rows: Vec<Vec<String>>,
}

/// Picks the column budget for Markdown rendering.
///
/// `COLUMNS` wins when present (it is what most terminals export and it keeps
/// output stable in scripts); otherwise the real terminal width is queried. A
/// small margin is subtracted so the outer chat pane owns the last columns.
fn markdown_render_width() -> usize {
    if let Ok(raw) = std::env::var("COLUMNS") {
        if let Ok(cols) = raw.trim().parse::<usize>() {
            if cols > 0 {
                return cols.saturating_sub(2).max(1);
            }
        }
    }
    match crossterm::terminal::size() {
        Ok((cols, _)) if cols > 0 => (cols as usize).saturating_sub(2).max(1),
        _ => DEFAULT_MARKDOWN_WIDTH,
    }
}

/// Renders a lightweight, zero-dependency Markdown text block to terminal lines.
pub(crate) fn render_markdown(text: &str) -> Vec<Line<'static>> {
    render_markdown_with_width(text, markdown_render_width())
}

/// Renders Markdown for a fixed column budget. Split out from [`render_markdown`]
/// so table layout is deterministic and testable without a real tty.
fn render_markdown_with_width(text: &str, width: usize) -> Vec<Line<'static>> {
    let width = width.max(1);
    let raws: Vec<&str> = text.split('\n').collect();
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut in_code = false;
    let mut i = 0usize;

    while i < raws.len() {
        let raw = raws[i];

        if in_code {
            if raw.trim_start().starts_with("```") {
                lines.push(Line::from(Span::styled(
                    "  ╰─",
                    Style::default().fg(Color::DarkGray),
                )));
                in_code = false;
                i += 1;
                continue;
            }
            lines.push(Line::from(Span::styled(
                format!("  │ {raw}"),
                Style::default().fg(Color::Cyan),
            )));
            i += 1;
            continue;
        }

        if let Some(rest) = raw.trim_start().strip_prefix("```") {
            in_code = true;
            let lang = rest.trim();
            let frame = Style::default().fg(Color::DarkGray);
            if lang.is_empty() {
                lines.push(Line::from(Span::styled("  ╭─", frame)));
            } else {
                lines.push(Line::from(Span::styled(format!("  ╭─ {lang}"), frame)));
            }
            i += 1;
            continue;
        }

        if let Some((content, style)) = split_markdown_heading(raw) {
            lines.push(Line::from(markdown_inline_spans(content, style)));
            i += 1;
            continue;
        }

        if let Some((table, consumed)) = table_at(&raws, i) {
            render_table(&table, width, &mut lines);
            i += consumed;
            continue;
        }

        lines.push(Line::from(markdown_inline_spans(raw, Style::default())));
        i += 1;
    }

    if in_code {
        lines.push(Line::from(Span::styled(
            "  ╰─",
            Style::default().fg(Color::DarkGray),
        )));
    }

    lines
}

/// True when `line` looks like a table row: leading pipe plus at least one more
/// pipe. A lone `|` or free-form prose containing a pipe stays plain text.
fn is_table_row(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with('|') && trimmed.matches('|').count() >= 2
}

/// Splits a table row into trimmed cells, tolerating a missing trailing pipe.
fn split_table_cells(line: &str) -> Vec<String> {
    let trimmed = line.trim();
    let inner = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    inner
        .split('|')
        .map(|cell| cell.trim().to_owned())
        .collect()
}

/// Parses a `---` / `:---` / `:---:` / `---:` separator row.
fn parse_table_separator(line: &str) -> Option<Vec<TableAlign>> {
    if !is_table_row(line) {
        return None;
    }
    let mut aligns = Vec::new();
    for cell in split_table_cells(line) {
        let spec = cell.trim();
        if spec.len() < 3 {
            return None;
        }
        let left = spec.starts_with(':');
        let right = spec.ends_with(':');
        let dashes = spec.trim_start_matches(':').trim_end_matches(':');
        if dashes.is_empty() || !dashes.chars().all(|c| c == '-') {
            return None;
        }
        aligns.push(match (left, right) {
            (true, true) => TableAlign::Center,
            (false, true) => TableAlign::Right,
            _ => TableAlign::Left,
        });
    }
    if aligns.is_empty() {
        None
    } else {
        Some(aligns)
    }
}

/// Detects a header row followed by a separator row and returns the table plus
/// the number of source lines consumed. A code fence terminates body scanning,
/// so fenced content is never interpreted as a table.
fn table_at(raws: &[&str], start: usize) -> Option<(MarkdownTable, usize)> {
    let header_line = *raws.get(start)?;
    if !is_table_row(header_line) {
        return None;
    }
    let separator_line = *raws.get(start + 1)?;
    if separator_line.trim_start().starts_with("```") {
        return None;
    }
    let aligns = parse_table_separator(separator_line)?;
    let headers = split_table_cells(header_line);
    if headers.len() != aligns.len() {
        return None;
    }

    let mut rows = Vec::new();
    let mut idx = start + 2;
    while let Some(line) = raws.get(idx) {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("```") || !is_table_row(line) {
            break;
        }
        let mut cells = split_table_cells(line);
        cells.resize(headers.len(), String::new());
        rows.push(cells);
        idx += 1;
    }

    Some((
        MarkdownTable {
            headers,
            aligns,
            rows,
        },
        idx - start,
    ))
}

/// Visible width of a cell once inline Markdown markers are removed.
fn inline_display_width(text: &str) -> usize {
    markdown_inline_spans(text, Style::default())
        .iter()
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
        .sum()
}

fn spans_width(spans: &[Span<'_>]) -> usize {
    spans
        .iter()
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
        .sum()
}

/// Computes per-column content widths for `max_width` total terminal columns.
///
/// Returns `None` when the table cannot be laid out readably (too many columns
/// for the budget), signalling the caller to fall back to a vertical list.
fn table_column_widths(table: &MarkdownTable, max_width: usize) -> Option<Vec<usize>> {
    let cols = table.headers.len();
    if cols == 0 {
        return None;
    }
    // Each column costs " cell " plus a "│" separator between columns.
    let overhead = 3 * cols - 1;
    let budget = max_width.saturating_sub(overhead);
    if budget < cols * MIN_TABLE_COL_WIDTH {
        return None;
    }

    let mut widths = vec![1usize; cols];
    for (col, slot) in widths.iter_mut().enumerate() {
        let mut widest = inline_display_width(&table.headers[col]);
        for row in &table.rows {
            widest = widest.max(inline_display_width(&row[col]));
        }
        *slot = widest.max(1).min(budget);
    }

    while widths.iter().sum::<usize>() > budget {
        let Some((idx, _)) = widths
            .iter()
            .enumerate()
            .filter(|(_, w)| **w > 1)
            .max_by_key(|(_, w)| **w)
        else {
            break;
        };
        widths[idx] -= 1;
    }

    if widths.iter().sum::<usize>() > budget {
        None
    } else {
        Some(widths)
    }
}

/// Wraps inline-styled text to `width` columns, preserving span styles.
///
/// Breaks prefer whitespace; an unbroken token is hard-split. Wide glyphs are
/// measured with `unicode-width`, so CJK/emoji cells wrap without overflow.
fn wrap_inline(text: &str, base: Style, width: usize) -> Vec<Vec<Span<'static>>> {
    let width = width.max(1);
    let mut chars: Vec<(char, Style)> = Vec::new();
    for span in markdown_inline_spans(text, base) {
        for ch in span.content.chars() {
            chars.push((ch, span.style));
        }
    }
    if chars.is_empty() {
        return vec![Vec::new()];
    }

    let mut lines: Vec<Vec<(char, Style)>> = Vec::new();
    let mut line: Vec<(char, Style)> = Vec::new();
    let mut line_width = 0usize;
    let mut idx = 0usize;

    while idx < chars.len() {
        let (ch, style) = chars[idx];
        let char_width = UnicodeWidthChar::width(ch).unwrap_or(0);
        if line_width + char_width > width && !line.is_empty() {
            if let Some(space) = line.iter().rposition(|(c, _)| *c == ' ') {
                let rest = line.split_off(space + 1);
                while matches!(line.last(), Some((c, _)) if *c == ' ') {
                    line.pop();
                }
                lines.push(std::mem::take(&mut line));
                line = rest;
                line_width = line
                    .iter()
                    .map(|(c, _)| UnicodeWidthChar::width(*c).unwrap_or(0))
                    .sum();
                continue;
            }
            lines.push(std::mem::take(&mut line));
            line_width = 0;
            continue;
        }
        line.push((ch, style));
        line_width += char_width;
        idx += 1;
    }
    if !line.is_empty() {
        lines.push(line);
    }

    lines
        .into_iter()
        .map(|line| {
            let mut spans: Vec<Span<'static>> = Vec::new();
            for (ch, style) in line {
                if let Some(last) = spans.last_mut() {
                    if last.style == style {
                        last.content.to_mut().push(ch);
                        continue;
                    }
                }
                spans.push(Span::styled(ch.to_string(), style));
            }
            spans
        })
        .collect()
}

/// Pads one rendered line to `width` columns according to `align`.
fn align_line(
    mut spans: Vec<Span<'static>>,
    align: TableAlign,
    width: usize,
) -> Vec<Span<'static>> {
    let pad = width.saturating_sub(spans_width(&spans));
    let (lead, trail) = match align {
        TableAlign::Left => (0, pad),
        TableAlign::Right => (pad, 0),
        TableAlign::Center => (pad / 2, pad - pad / 2),
    };
    if lead > 0 {
        spans.insert(0, Span::raw(" ".repeat(lead)));
    }
    if trail > 0 {
        spans.push(Span::raw(" ".repeat(trail)));
    }
    spans
}

/// Renders a table grid with bold header, alignment-aware padding, and a thin
/// rule under the header. Cells wrap when the total width exceeds the budget.
fn render_table(table: &MarkdownTable, max_width: usize, lines: &mut Vec<Line<'static>>) {
    let Some(widths) = table_column_widths(table, max_width) else {
        render_table_vertical(table, lines);
        return;
    };

    let cols = table.headers.len();
    let border = Style::default().fg(Color::DarkGray);
    let header_style = Style::default().add_modifier(Modifier::BOLD);

    let mut header_wrapped: Vec<Vec<Vec<Span<'static>>>> = Vec::with_capacity(cols);
    for (col, header) in table.headers.iter().enumerate() {
        header_wrapped.push(wrap_inline(header, header_style, widths[col]));
    }
    push_table_row(&header_wrapped, &widths, &table.aligns, &border, lines);

    let mut rule: Vec<Span<'static>> = Vec::with_capacity(cols * 2);
    for (col, width) in widths.iter().enumerate() {
        if col > 0 {
            rule.push(Span::styled("┼", border));
        }
        rule.push(Span::styled("─".repeat(width + 2), border));
    }
    lines.push(Line::from(rule));

    for row in &table.rows {
        let mut wrapped: Vec<Vec<Vec<Span<'static>>>> = Vec::with_capacity(cols);
        for (col, cell) in row.iter().enumerate() {
            wrapped.push(wrap_inline(cell, Style::default(), widths[col]));
        }
        push_table_row(&wrapped, &widths, &table.aligns, &border, lines);
    }
}

/// Emits the physical lines for one logical row, padding each cell to the
/// tallest cell in that row so vertical separators stay straight.
fn push_table_row(
    wrapped: &[Vec<Vec<Span<'static>>>],
    widths: &[usize],
    aligns: &[TableAlign],
    border: &Style,
    lines: &mut Vec<Line<'static>>,
) {
    let height = wrapped.iter().map(Vec::len).max().unwrap_or(1).max(1);
    for line_idx in 0..height {
        let mut spans: Vec<Span<'static>> = Vec::new();
        for (col, width) in widths.iter().enumerate() {
            if col > 0 {
                spans.push(Span::styled("│", *border));
            }
            let content = wrapped[col].get(line_idx).cloned().unwrap_or_default();
            let aligned = align_line(content, aligns[col], *width);
            spans.push(Span::raw(" "));
            spans.extend(aligned);
            spans.push(Span::raw(" "));
        }
        lines.push(Line::from(spans));
    }
}

/// Vertical fallback: one `label: value` line per cell, grouped per row.
fn render_table_vertical(table: &MarkdownTable, lines: &mut Vec<Line<'static>>) {
    let label_style = Style::default().add_modifier(Modifier::BOLD);
    let colon_style = Style::default().fg(Color::DarkGray);

    if table.rows.is_empty() {
        for header in &table.headers {
            lines.push(Line::from(markdown_inline_spans(header, label_style)));
        }
        return;
    }

    for (row_idx, row) in table.rows.iter().enumerate() {
        if row_idx > 0 {
            lines.push(Line::default());
        }
        for (col, header) in table.headers.iter().enumerate() {
            let mut spans = markdown_inline_spans(header, label_style);
            spans.push(Span::styled(": ", colon_style));
            spans.extend(markdown_inline_spans(&row[col], Style::default()));
            lines.push(Line::from(spans));
        }
    }
}

/// Extracts clean, borderless plaintext for clipboard export.
///
/// With `latest_only` it returns the most recent assistant response; otherwise
/// it returns the whole readable transcript without box-drawing characters.
pub(crate) fn extract_plain_transcript(entries: &[ChatEntry], latest_only: bool) -> String {
    if latest_only {
        return entries
            .iter()
            .rev()
            .find_map(|entry| match entry {
                ChatEntry::AgentText { role, text }
                    if role != "system" && !text.trim().is_empty() =>
                {
                    Some(text.trim().to_owned())
                }
                _ => None,
            })
            .unwrap_or_default();
    }

    let mut blocks: Vec<String> = Vec::new();
    for entry in entries {
        match entry {
            ChatEntry::User(prompt) => {
                if !prompt.trim().is_empty() {
                    blocks.push(format!("You: {}", prompt.trim()));
                }
            }
            ChatEntry::AgentText { role, text } => {
                if role == "system" || text.trim().is_empty() {
                    continue;
                }
                let (label, _) = role_label_and_color(role);
                blocks.push(format!("{label}:\n{}", text.trim()));
            }
            ChatEntry::Tool { summary, .. } => blocks.push(format!("- {summary}")),
            ChatEntry::Verify {
                command, passed, ..
            } => blocks.push(format!(
                "- verify: {command} ({})",
                if *passed { "ok" } else { "failed" }
            )),
            ChatEntry::Status { text, .. } => blocks.push(format!("- {text}")),
        }
    }
    blocks.join("\n\n")
}

pub(crate) fn render_chat_entries(entries: &[ChatEntry], filter: RoleFilter) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = Vec::new();

    for entry in entries.iter().filter(|e| filter.matches(e)) {
        match entry {
            ChatEntry::User(prompt) => {
                if !lines.is_empty() {
                    lines.push(Line::default());
                }
                lines.push(Line::from(Span::styled(
                    "You",
                    Style::default()
                        .fg(Color::Blue)
                        .add_modifier(Modifier::BOLD),
                )));
                for raw in prompt.split('\n') {
                    lines.push(Line::from(Span::raw(raw.to_owned())));
                }
            }
            ChatEntry::AgentText { role, text } => {
                if role == "system" {
                    for raw in text.split('\n') {
                        lines.push(Line::from(Span::styled(
                            format!("  • {raw}"),
                            Style::default().fg(Color::Cyan),
                        )));
                    }
                    continue;
                }
                if !lines.is_empty() {
                    lines.push(Line::default());
                }
                let (label, color) = role_label_and_color(role);
                lines.push(Line::from(Span::styled(
                    label,
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                )));
                lines.extend(render_markdown(text));
            }
            ChatEntry::Tool {
                summary, is_error, ..
            } => {
                let style = if *is_error {
                    Style::default().fg(Color::Red)
                } else {
                    Style::default().add_modifier(Modifier::DIM)
                };
                lines.push(Line::from(Span::styled(format!("  ↳ {summary}"), style)));
            }
            ChatEntry::Verify {
                command,
                exit_code,
                passed,
            } => {
                if *passed {
                    lines.push(Line::from(Span::styled(
                        format!("  ✓ verify: {command}"),
                        Style::default().fg(Color::Green),
                    )));
                } else {
                    lines.push(Line::from(Span::styled(
                        format!("  ✗ verify: {command} (exit {exit_code})"),
                        Style::default().fg(Color::Red),
                    )));
                }
            }
            ChatEntry::Status { tag, text } => {
                let color = match tag {
                    StatusTag::Info => Color::Cyan,
                    StatusTag::Worktree => Color::Blue,
                    StatusTag::Error => Color::Red,
                };
                lines.push(Line::from(Span::styled(
                    format!("  • {text}"),
                    Style::default().fg(color),
                )));
            }
        }
    }

    lines
}

fn short_path_label(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let parts: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() >= 2 {
        format!("{}/{}", parts[parts.len() - 2], parts[parts.len() - 1])
    } else {
        trimmed.to_owned()
    }
}

/// Compact checklist line for `update_steps` / `todo_write` calls (`▶ title (2/5)`), or `None`
/// for any other tool.
pub(crate) fn live_steps_label(name: &str, input: &serde_json::Value) -> Option<String> {
    let (key, done_status, active_status, title_key) = match name {
        "update_steps" => ("steps", "done", "in_progress", "title"),
        "todo_write" => ("items", "completed", "in_progress", "content"),
        _ => return None,
    };
    let items = input.get(key)?.as_array()?;
    fn status_of(i: &serde_json::Value) -> Option<&str> {
        i.get("status").and_then(|v| v.as_str())
    }
    let done = items
        .iter()
        .filter(|i| status_of(i) == Some(done_status))
        .count();
    let total = items.len();
    let active = items
        .iter()
        .find(|i| status_of(i) == Some(active_status))
        .and_then(|i| i.get(title_key).and_then(|v| v.as_str()));
    Some(match active {
        Some(title) => format!("▶ {} ({done}/{total})", truncate(title, 48)),
        None => format!("steps {done}/{total}"),
    })
}

pub(crate) fn format_tool_call_summary(name: &str, input: &serde_json::Value) -> String {
    if name == "update_steps" {
        if let Some(steps) = input.get("steps").and_then(serde_json::Value::as_array) {
            let total = steps.len();
            let done = steps
                .iter()
                .filter(|s| s.get("status").and_then(|v| v.as_str()) == Some("done"))
                .count();
            let active = steps
                .iter()
                .find(|s| s.get("status").and_then(|v| v.as_str()) == Some("in_progress"))
                .and_then(|s| s.get("title").and_then(|v| v.as_str()));
            if let Some(title) = active {
                return format!("steps ({done}/{total}): ▶ {}", truncate(title, 64));
            }
            return format!("steps ({done}/{total} done)");
        }
    }
    if name == "todo_write" {
        if let Some(items) = input.get("items").and_then(serde_json::Value::as_array) {
            let done = items
                .iter()
                .filter(|i| i.get("status").and_then(|v| v.as_str()) == Some("completed"))
                .count();
            return format!("todo_write: {done}/{} completed", items.len());
        }
    }
    let path_arg = input
        .get("path")
        .or_else(|| input.get("Path"))
        .and_then(serde_json::Value::as_str);
    if let Some(path) = path_arg {
        let short = short_path_label(path);
        if !short.is_empty() {
            return format!("{name}: {short}");
        }
    }
    let cmd_arg = input
        .get("command")
        .or_else(|| input.get("CommandLine"))
        .and_then(serde_json::Value::as_str);
    if let Some(cmd) = cmd_arg {
        let single: String = cmd.split_whitespace().collect::<Vec<_>>().join(" ");
        if !single.is_empty() {
            return format!("{name}: {}", truncate(&single, 72));
        }
    }
    if let Some(pattern) = input
        .get("pattern")
        .or_else(|| input.get("query"))
        .and_then(serde_json::Value::as_str)
    {
        if !pattern.trim().is_empty() {
            return format!("{name}: {}", truncate(pattern.trim(), 56));
        }
    }
    format!("tool_call: {name}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line_text(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>()
    }

    fn rendered(text: &str, width: usize) -> Vec<String> {
        render_markdown_with_width(text, width)
            .iter()
            .map(line_text)
            .collect()
    }

    #[test]
    fn markdown_table_renders_golden_grid_with_bold_header() {
        let text = "| Ad | Yaş |\n|:---|---:|\n| Ali | 30 |\n| Veli | 7 |";
        let lines = rendered(text, 80);
        assert_eq!(
            lines,
            vec![
                " Ad   │ Yaş ",
                "──────┼─────",
                " Ali  │  30 ",
                " Veli │   7 ",
            ]
        );

        let header = render_markdown_with_width(text, 80);
        let has_bold_header = header[0].spans.iter().any(|span| {
            span.content.contains("Ad") && span.style.add_modifier.contains(Modifier::BOLD)
        });
        assert!(has_bold_header, "header cells must render bold");
    }

    #[test]
    fn markdown_table_honours_left_center_right_separators() {
        let text = "| A | Orta | Sağlam |\n|:--|:--:|--:|\n| uzun | x | q |";
        let lines = rendered(text, 80);

        assert_eq!(lines[2], " uzun │  x   │      q ");

        let cells: Vec<&str> = lines[2].split('│').map(str::trim).collect();
        assert_eq!(cells, vec!["uzun", "x", "q"]);

        let segments: Vec<&str> = lines[2].split('│').collect();
        assert_eq!(segments[0], " uzun ");
        assert_eq!(segments[1], "  x   ", "center alignment pads both sides");
        assert_eq!(segments[2], "      q ", "right alignment pads on the left");
    }

    #[test]
    fn markdown_table_wraps_cells_when_narrow() {
        let text =
            "| Konu | Açıklama |\n|---|---|\n| bir | bu uzun açıklama metni mutlaka sarmalanmalı |";
        let lines = rendered(text, 30);

        assert!(
            lines.len() > 3,
            "a long cell must increase row height, got {lines:?}"
        );
        for line in &lines {
            assert!(
                UnicodeWidthStr::width(line.as_str()) <= 30,
                "wrapped line overflows 30 columns: {line:?}"
            );
        }
        let joined = lines.join(" ");
        assert!(
            joined.contains("sarmalanmalı"),
            "cell text must survive wrapping"
        );
        assert!(lines[0].contains("Konu") && lines[0].contains("Açıklama"));
    }

    #[test]
    fn markdown_table_falls_back_to_vertical_list_when_too_narrow() {
        let text = "| Ad | Yaş | Şehir | Rol |\n|---|---|---|---|\n| Ali | 30 | Ankara | Worker |\n| Veli | 25 | İzmir | Planner |";
        let lines = rendered(text, 20);

        assert!(
            lines.iter().all(|line| !line.contains('│')),
            "narrow table must not use a horizontal grid: {lines:?}"
        );
        assert!(lines.iter().any(|line| line == "Ad: Ali"));
        assert!(lines.iter().any(|line| line == "Şehir: Ankara"));
        assert!(lines.iter().any(|line| line == "Rol: Worker"));
        assert!(
            lines.iter().any(|line| line.trim().is_empty()),
            "rows in a vertical fallback are separated by a blank line"
        );
    }

    #[test]
    fn markdown_table_ignores_pipes_inside_code_fence() {
        let text = "```\n| a | b |\n|---|---|\n```";
        let lines = rendered(text, 80);

        assert!(
            lines.iter().all(|line| !line.contains('┼')),
            "fenced pipes must not become a table: {lines:?}"
        );
        assert!(lines.iter().any(|line| line.contains("| a | b |")));
        assert!(lines.iter().any(|line| line.contains("|---|---|")));
    }

    #[test]
    fn markdown_single_pipe_line_stays_plain_text() {
        let lines = rendered("| tek satır |", 80);
        assert_eq!(lines, vec!["| tek satır |".to_owned()]);
    }

    #[test]
    fn markdown_table_renders_inline_markup_inside_cells() {
        let text = "| Başlık | Not |\n|---|---|\n| **kalın** | `kod` |";
        let lines = render_markdown_with_width(text, 80);

        let has_bold_cell = lines.iter().flat_map(|line| line.spans.iter()).any(|span| {
            span.content.contains("kalın") && span.style.add_modifier.contains(Modifier::BOLD)
        });
        assert!(has_bold_cell, "**bold** inside a cell must render bold");

        let has_code_cell = lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .any(|span| span.content.contains("kod") && span.style.fg == Some(Color::Yellow));
        assert!(has_code_cell, "`code` inside a cell must keep its color");
    }
}
