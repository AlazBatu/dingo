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
    /// Something the person has to know before they go on.
    Warning,
    Error,
}

/// What a tool call does, as far as the person cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StepKind {
    Read,
    Change,
    Run,
    Search,
    /// Starts another agent, which has its own line in the trail.
    Ask,
    /// Updates the plan, which has its own place on the Agents screen.
    Plan,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StepState {
    Running,
    Done,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Step {
    pub(crate) role: String,
    /// The tool's own name, to find the call a result belongs to.
    pub(crate) tool: String,
    pub(crate) kind: StepKind,
    /// A short sentence: `Read src/queue.py`.
    pub(crate) label: String,
    pub(crate) state: StepState,
    /// What a failed call said.
    pub(crate) error: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ChatEntry {
    User(String),
    AgentText {
        role: String,
        text: String,
    },
    /// What the model thought, or another agent's report. Shown only with the steps.
    Thinking(String),
    Tool(Step),
    /// Another agent started here. Its state is read from its own run.
    Agent(String),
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

pub(crate) fn info(text: impl Into<String>) -> ChatEntry {
    ChatEntry::Status {
        tag: StatusTag::Info,
        text: text.into(),
    }
}

pub(crate) fn problem(text: impl Into<String>) -> ChatEntry {
    ChatEntry::Status {
        tag: StatusTag::Error,
        text: text.into(),
    }
}

pub(crate) fn apply_progress_to_entries(entries: &mut Vec<ChatEntry>, progress: &RunProgress) {
    match progress {
        RunProgress::RunStarted { prompt, .. } => {
            if !prompt.trim().is_empty() && entries.last() != Some(&ChatEntry::User(prompt.clone()))
            {
                entries.push(ChatEntry::User(prompt.clone()));
            }
        }
        RunProgress::StatusChanged {
            status,
            attempt,
            max_attempts,
        } => {
            // The title line shows the state. Only a further attempt is news.
            if *status == RunStatus::Running && *attempt > 1 {
                entries.push(info(format!(
                    "Trying again, attempt {attempt} of {max_attempts}"
                )));
            }
            if status.is_terminal() {
                finish_steps(entries);
            }
        }
        RunProgress::WorktreeCreated { .. } => {}
        RunProgress::Agent { role, event } => {
            push_agent_event(entries, role, event);
        }
        RunProgress::Verification(res) => {
            push_verification(entries, res);
        }
        RunProgress::ReviewOutcome { approved, feedback } => {
            entries.push(if *approved {
                info("The review found no problems")
            } else {
                problem(format!(
                    "The review asks for changes: {}",
                    feedback.as_deref().unwrap_or("no reason given")
                ))
            });
        }
    }
}

/// No call keeps running after its turn has ended, even without a result.
fn finish_steps(entries: &mut [ChatEntry]) {
    for entry in entries.iter_mut().rev() {
        match entry {
            ChatEntry::Tool(step) if step.state == StepState::Running => {
                step.state = StepState::Done;
            }
            ChatEntry::User(_) => return,
            _ => {}
        }
    }
}

pub(crate) fn push_agent_event(entries: &mut Vec<ChatEntry>, role: &str, event: &AgentEvent) {
    match event {
        AgentEvent::Started { .. } => {
            // An answer to a question starts a turn with no message in between. What the agent
            // says then is a new paragraph.
            if let Some(ChatEntry::AgentText { text, .. }) = entries.last_mut() {
                if !text.ends_with("\n\n") {
                    text.push_str("\n\n");
                }
            }
        }
        AgentEvent::TextDelta { text } => {
            if role == "user" {
                let trimmed = text.trim();
                if !trimmed.is_empty() && entries.last() != Some(&ChatEntry::User(text.clone())) {
                    finish_steps(entries);
                    entries.push(ChatEntry::User(text.clone()));
                }
                return;
            }
            if role == "system" && push_system_note(entries, text) {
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
            entries.push(ChatEntry::Tool(Step {
                role: role.to_owned(),
                tool: name.clone(),
                kind: step_kind(name),
                label: step_label(name, input),
                state: StepState::Running,
                error: String::new(),
            }));
        }
        AgentEvent::ToolResult {
            name,
            is_error,
            output,
        } => finish_step(entries, role, name, *is_error, output),
        AgentEvent::Thinking { text } => {
            if text.trim().is_empty() {
                return;
            }
            if let Some(ChatEntry::Thinking(last)) = entries.last_mut() {
                last.push_str(text);
            } else {
                entries.push(ChatEntry::Thinking(text.clone()));
            }
        }
        AgentEvent::Usage { .. } => {}
        AgentEvent::Completed { summary } => {
            finish_steps(entries);
            if let Some(text) = summary.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                let already_streamed = !matches!(role, "goal" | "system")
                    && matches!(
                        entries.last(),
                        Some(ChatEntry::AgentText { role: last_role, text: last_text })
                            if last_role == role && !last_text.trim().is_empty()
                    );
                let noted = role == "system" && push_system_note(entries, text);
                if !already_streamed && !noted {
                    entries.push(ChatEntry::AgentText {
                        role: role.to_owned(),
                        text: text.to_owned(),
                    });
                }
            }
        }
        AgentEvent::Failed { message } => {
            finish_steps(entries);
            let label = dingo_core::role_display_name(role);
            entries.push(problem(format!("{label} stopped: {message}")));
        }
        AgentEvent::Notice { .. } | AgentEvent::Unknown => {}
    }
}

/// Dingo writes some lines into the conversation for the model. Tells the person what matters
/// in them, and returns `false` for any other text.
fn push_system_note(entries: &mut Vec<ChatEntry>, text: &str) -> bool {
    let text = text.trim();
    if text.starts_with("[workdir changed:") {
        return true;
    }
    if let Some(warning) = text.strip_prefix("[warning] ") {
        let warning = ChatEntry::Status {
            tag: StatusTag::Warning,
            text: warning_sentence(warning),
        };
        // The same warning after every turn is one warning.
        if !entries.contains(&warning) {
            entries.push(warning);
        }
        return true;
    }
    let Some((name, rest)) = text
        .strip_prefix("[subagent notification] ")
        .and_then(|rest| rest.split_once(" ("))
    else {
        return false;
    };
    let (head, report) = rest.split_once('\n').unwrap_or((rest, ""));
    let how = match head
        .rsplit("status ")
        .next()
        .map(|s| s.trim_end_matches('.'))
    {
        Some("failed") => "was stopped by a problem",
        Some("cancelled") => "was stopped",
        _ => "finished",
    };
    entries.push(info(format!("{name} {how}")));
    let report: Vec<&str> = report
        .lines()
        .filter(|line| {
            !["Run: ", "Role: ", "Review its result with "]
                .iter()
                .any(|lead| line.starts_with(lead))
        })
        .map(|line| line.strip_prefix("Summary: ").unwrap_or(line))
        .collect();
    let report = report.join("\n");
    if !report.trim().is_empty() {
        entries.push(ChatEntry::Thinking(report));
    }
    true
}

/// A warning as a sentence: `the file changes …: it went on in another directory`.
fn warning_sentence(warning: &str) -> String {
    let undo = "the file changes of this turn cannot be undone";
    if warning == format!("{undo}: it went on in another directory") {
        return "The file changes of this turn cannot be undone. The agent went on in another folder."
            .to_owned();
    }
    let mut chars = warning.trim().chars();
    let first = chars.next().map(|ch| ch.to_uppercase().to_string());
    let sentence = first.unwrap_or_default() + chars.as_str();
    if sentence.ends_with(['.', '!', '?', ')']) {
        sentence
    } else {
        format!("{sentence}.")
    }
}

/// Files a result under its call. Some tools answer with a call id instead of the tool's
/// name, so without a match by name it belongs to the oldest call that still runs.
fn finish_step(entries: &mut [ChatEntry], role: &str, name: &str, failed: bool, output: &str) {
    let mut oldest = None;
    let mut named = None;
    for (idx, entry) in entries.iter().enumerate().rev() {
        match entry {
            ChatEntry::User(_) => break,
            ChatEntry::Tool(step) if step.state == StepState::Running && step.role == role => {
                oldest = Some(idx);
                if step.tool == name {
                    named = Some(idx);
                }
            }
            _ => {}
        }
    }
    let Some(ChatEntry::Tool(step)) = named.or(oldest).and_then(|idx| entries.get_mut(idx)) else {
        return;
    };
    step.state = if failed {
        StepState::Failed
    } else {
        StepState::Done
    };
    if failed {
        step.error = output.trim().chars().take(600).collect();
    }
}

pub(crate) fn push_verification(entries: &mut Vec<ChatEntry>, res: &VerificationResult) {
    if res.not_run {
        entries.push(problem(format!(
            "The check did not run: {} ({})",
            res.command,
            res.detail()
        )));
        return;
    }
    entries.push(ChatEntry::Verify {
        command: res.command.clone(),
        exit_code: res.exit_code,
        passed: res.passed,
    });
}

pub(crate) fn role_label(role: &str) -> String {
    match role.trim().to_ascii_lowercase().as_str() {
        "goal" => "Goal".to_owned(),
        "adviser" | "advisor" => "Adviser".to_owned(),
        "" => "Agent".to_owned(),
        _ => dingo_core::role_display_name(role),
    }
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
                    spans.push(Span::styled(inner, base.patch(theme::ink(Ink::Code))));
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
    let content = line
        .strip_prefix("#### ")
        .or_else(|| line.strip_prefix("### "))
        .or_else(|| line.strip_prefix("## "))
        .or_else(|| line.strip_prefix("# "))?;
    Some((content, theme::bold(Ink::Text)))
}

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

/// Renders Markdown for `width` columns. Tables are laid out to fit; other lines still have
/// to be wrapped with [`wrap_line`].
pub(crate) fn render_markdown(text: &str, width: usize) -> Vec<Line<'static>> {
    let width = width.max(1);
    let raws: Vec<&str> = text.split('\n').collect();
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut in_code = false;
    let mut i = 0usize;

    while i < raws.len() {
        let raw = raws[i];
        let fence = raw.trim_start().starts_with("```");
        i += 1;
        if fence {
            in_code = !in_code;
            continue;
        }
        if in_code {
            lines.push(Line::from(vec![
                Span::styled("│ ", theme::ink(Ink::Line)),
                Span::styled(raw.replace('\t', "    "), theme::ink(Ink::Code)),
            ]));
            continue;
        }
        if let Some((content, style)) = split_markdown_heading(raw) {
            lines.push(Line::from(markdown_inline_spans(content, style)));
            continue;
        }
        if let Some((table, consumed)) = table_at(&raws, i - 1) {
            render_table(&table, width, &mut lines);
            i += consumed - 1;
            continue;
        }
        let body = raw.trim_start();
        let indent = &raw[..raw.len() - body.len()];
        if let Some(item) = body.strip_prefix("- ").or_else(|| body.strip_prefix("* ")) {
            let mut spans = vec![Span::styled(format!("{indent}• "), theme::ink(Ink::Mute))];
            spans.extend(markdown_inline_spans(item, theme::ink(Ink::Text)));
            lines.push(Line::from(spans));
            continue;
        }
        lines.push(Line::from(markdown_inline_spans(
            raw,
            theme::ink(Ink::Text),
        )));
    }
    lines
}

/// Wraps one styled line to `width` columns. Further rows of a list item start under its text,
/// and further rows of code keep the rule on the left.
pub(crate) fn wrap_line(line: Line<'static>, width: usize) -> Vec<Line<'static>> {
    let width = width.max(8);
    if spans_width(&line.spans) <= width {
        return vec![line];
    }
    let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
    let body = text.trim_start();
    let indent = text.len() - body.len();
    let code = body.starts_with("│ ");
    let number = body
        .find(". ")
        .filter(|&n| n > 0 && n < 4 && body[..n].bytes().all(|b| b.is_ascii_digit()));
    let hang = if code || body.starts_with("• ") {
        indent + 2
    } else {
        number.map_or(indent, |n| indent + n + 2)
    }
    .min(width / 2);

    let chars: Vec<(char, Style)> = line
        .spans
        .iter()
        .flat_map(|span| span.content.chars().map(|ch| (ch, span.style)))
        .collect();
    let mut rows = Vec::new();
    let mut start = 0;
    while start < chars.len() {
        let lead = if rows.is_empty() { 0 } else { hang };
        let mut used = lead;
        let mut end = start;
        let mut space = None;
        while end < chars.len() {
            let w = UnicodeWidthChar::width(chars[end].0).unwrap_or(0);
            if used + w > width {
                break;
            }
            if chars[end].0 == ' ' {
                space = Some(end);
            }
            used += w;
            end += 1;
        }
        let mut next = end;
        if end < chars.len() && !code {
            if chars[end].0 == ' ' {
                next = end + 1;
            } else if let Some(space) = space.filter(|&at| at > start + hang.min(at)) {
                end = space;
                next = space + 1;
            }
        }
        // A character wider than the whole row must not stop the loop.
        next = next.max(start + 1);
        let mut spans = Vec::new();
        if lead > 0 {
            spans.push(if code {
                Span::styled("│ ", theme::ink(Ink::Line))
            } else {
                Span::raw(" ".repeat(lead))
            });
        }
        spans.extend(join_chars(&chars[start..end.max(start)]));
        rows.push(Line::from(spans));
        start = next;
    }
    rows
}

/// Joins neighbours of the same style into spans.
fn join_chars(chars: &[(char, Style)]) -> Vec<Span<'static>> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    for &(ch, style) in chars {
        match spans.last_mut() {
            Some(last) if last.style == style => last.content.to_mut().push(ch),
            _ => spans.push(Span::styled(ch.to_string(), style)),
        }
    }
    spans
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

    lines.into_iter().map(|line| join_chars(&line)).collect()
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
    let border = theme::ink(Ink::Line);
    let header_style = theme::bold(Ink::Text);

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
            wrapped.push(wrap_inline(cell, theme::ink(Ink::Text), widths[col]));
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
    let label_style = theme::bold(Ink::Text);
    let colon_style = theme::ink(Ink::Mute);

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
            spans.extend(markdown_inline_spans(&row[col], theme::ink(Ink::Text)));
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
                let label = role_label(role);
                blocks.push(format!("{label}:\n{}", text.trim()));
            }
            ChatEntry::Tool(step) => blocks.push(format!("- {}", step.label)),
            ChatEntry::Agent(_) | ChatEntry::Thinking(_) => {}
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

/// The tool's own name without the prefix of the server that offers it.
fn bare_tool_name(name: &str) -> String {
    name.rsplit("__")
        .next()
        .unwrap_or(name)
        .to_ascii_lowercase()
}

pub(crate) fn step_kind(name: &str) -> StepKind {
    match bare_tool_name(name).as_str() {
        "read" | "read_file" | "view" | "cat" | "view_file" | "list_dir" | "ls" => StepKind::Read,
        "edit" | "write" | "multiedit" | "write_file" | "edit_file" | "apply_patch" | "patch"
        | "str_replace" | "create_file" | "notebookedit" => StepKind::Change,
        "bash" | "shell" | "run_command" | "exec" | "exec_command" => StepKind::Run,
        "grep" | "glob" | "search" | "find" | "websearch" | "web_search" | "grep_search"
        | "codebase_search" => StepKind::Search,
        "dispatch" | "task" | "agent" | "spawn" | "spawn_subagent" | "dispatch_agent" => {
            StepKind::Ask
        }
        "update_steps" | "todo_write" | "todowrite" | "update_plan" => StepKind::Plan,
        _ => StepKind::Other,
    }
}

/// Says what a tool call does in a few words, for example `Read src/queue.py`.
pub(crate) fn step_label(name: &str, input: &serde_json::Value) -> String {
    if let Some(plan) = live_steps_label(name, input) {
        return format!("Plan: {plan}");
    }
    let field = |names: &[&str]| {
        names
            .iter()
            .filter_map(|n| input.get(n).and_then(serde_json::Value::as_str))
            .map(|v| v.split_whitespace().collect::<Vec<_>>().join(" "))
            .find(|v| !v.is_empty())
    };
    let path = field(&[
        "path",
        "Path",
        "file_path",
        "filePath",
        "notebook_path",
        "AbsolutePath",
    ])
    .map(|p| short_path_label(&p))
    .filter(|p| !p.is_empty());
    let command = field(&["command", "CommandLine", "cmd"]);
    let query = field(&["pattern", "query", "Query"]);
    let kind = step_kind(name);
    let tool = bare_tool_name(name).replace('_', " ");
    let (verb, what) = match kind {
        StepKind::Read => ("Read", path.or(query)),
        StepKind::Change => ("Changed", path),
        StepKind::Run => ("Ran", command),
        StepKind::Search => ("Searched for", query.or(path)),
        StepKind::Ask => ("Asked", field(&["prompt", "task", "description"])),
        StepKind::Plan => ("Updated the plan", None),
        StepKind::Other => (
            "Used",
            path.or(command).or(query).map(|w| format!("{tool}: {w}")),
        ),
    };
    match what {
        Some(what) => format!("{verb} {what}"),
        None if kind == StepKind::Plan => verb.to_owned(),
        None => format!("Used {tool}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn system(text: &str, completed: bool) -> Vec<ChatEntry> {
        let text = text.to_owned();
        let event = if completed {
            AgentEvent::Completed {
                summary: Some(text),
            }
        } else {
            AgentEvent::TextDelta { text }
        };
        let mut entries = Vec::new();
        push_agent_event(&mut entries, "system", &event);
        entries
    }

    #[test]
    fn a_turn_without_a_message_starts_a_paragraph() {
        let mut entries = Vec::new();
        for text in ["One.", "Two."] {
            let started = AgentEvent::Started {
                cli: ProviderId::CLAUDE,
                model: None,
                session_id: None,
            };
            push_agent_event(&mut entries, "alpha", &started);
            let said = AgentEvent::TextDelta {
                text: text.to_owned(),
            };
            push_agent_event(&mut entries, "alpha", &said);
            let done = AgentEvent::Completed {
                summary: Some(text.to_owned()),
            };
            push_agent_event(&mut entries, "alpha", &done);
        }
        let text = "One.\n\nTwo.".to_owned();
        let role = "alpha".to_owned();
        assert_eq!(entries, [ChatEntry::AgentText { role, text }]);
    }

    #[test]
    fn notes_for_the_model_are_not_shown_to_the_person() {
        let moved = "[workdir changed: /a -> /b; earlier turns compacted, fresh session]";
        assert!(system(moved, true).is_empty());

        let report = "[subagent notification] Astral (166da65d) finished with status completed.\n\
            Run: 166da65d-dfe6\nRole: Watchdog\nSummary: All good.\nTwo notes.\n\
            Review its result with read_subagent or read_run_logs, then continue the parent task.";
        assert_eq!(
            system(report, false),
            [
                info("Astral finished"),
                ChatEntry::Thinking("All good.\nTwo notes.".to_owned())
            ]
        );
        let failed = "[subagent notification] Vega (1) finished with status failed.";
        assert_eq!(
            system(failed, false),
            [info("Vega was stopped by a problem")]
        );
    }

    #[test]
    fn a_warning_is_a_plain_sentence() {
        let sentence = |text: &str| match &system(text, false)[..] {
            [ChatEntry::Status {
                tag: StatusTag::Warning,
                text,
            }] => text.clone(),
            other => panic!("{other:?}"),
        };
        let undo = "[warning] the file changes of this turn cannot be undone";
        assert_eq!(
            sentence(&format!("{undo}: it went on in another directory")),
            "The file changes of this turn cannot be undone. The agent went on in another folder."
        );
        let mut twice = system("[warning] one", false);
        assert!(push_system_note(&mut twice, "[warning] one"));
        assert_eq!(twice.len(), 1);
        assert_eq!(
            sentence(&format!("{undo}: git is busy")),
            "The file changes of this turn cannot be undone: git is busy."
        );
    }

    fn line_text(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>()
    }

    fn rendered(text: &str, width: usize) -> Vec<String> {
        render_markdown(text, width).iter().map(line_text).collect()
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

        let header = render_markdown(text, 80);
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
        let lines = render_markdown(text, 80);

        let has_bold_cell = lines.iter().flat_map(|line| line.spans.iter()).any(|span| {
            span.content.contains("kalın") && span.style.add_modifier.contains(Modifier::BOLD)
        });
        assert!(has_bold_cell, "**bold** inside a cell must render bold");

        let has_code_cell = lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .any(|span| span.content.contains("kod") && span.style == theme::ink(Ink::Code));
        assert!(has_code_cell, "`code` inside a cell must keep its color");
    }
}
