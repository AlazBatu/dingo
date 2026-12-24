//! The conversation as a trail: one lane for the session, and a branch for each agent it sends out.
//!
//! Every row this module returns already fits the width it was given, so the number of rows is
//! also the scroll height.

use super::*;
use unicode_width::UnicodeWidthStr;

/// Column of the session's own lane. Each level of agents is two columns further right.
const LANE: usize = 1;
/// Names longer than this are cut, so that they never push the text away.
const MAX_NAME: usize = 9;

/// One agent as the trail and the Agents screen show it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AgentLine {
    pub(crate) run_id: String,
    /// 1 for an agent of the session itself, 2 for an agent of that agent.
    pub(crate) depth: usize,
    pub(crate) name: String,
    pub(crate) role: String,
    pub(crate) task: String,
    pub(crate) note: String,
    pub(crate) tone: Ink,
    pub(crate) running: bool,
}

pub(crate) struct TrailInput<'a> {
    pub(crate) entries: &'a [ChatEntry],
    /// The run named in [`ChatEntry::Agent`], followed by the agents it started.
    pub(crate) agents: &'a dyn Fn(&str) -> Vec<AgentLine>,
    pub(crate) lane: Ink,
    pub(crate) width: usize,
    pub(crate) show_steps: bool,
}

/// Marks a message that asks for a plan. The web page writes the same words.
pub(crate) const PLAN_DIRECTIVE: &str = "[PLAN MODE: read-only exploration — inspect files and propose a concrete step-by-step plan without modifying files]\n\n";

/// Removes what a Dingo window put in front of a message for the model. The flag says whether
/// the message asked for a plan.
pub(crate) fn strip_directives(raw: &str) -> (String, bool) {
    let mut text = raw;
    let mut plan = false;
    loop {
        let start = text.trim_start();
        if start.starts_with("[SOUL:") {
            if let Some((_, rest)) = start.split_once("[/SOUL]") {
                text = rest;
                continue;
            }
        }
        if start.starts_with("[PLAN MODE:") {
            if let Some((_, rest)) = start.split_once(']') {
                text = rest;
                plan = true;
                continue;
            }
        }
        // An untouched message keeps its own indentation.
        let text = if text.len() == raw.len() { raw } else { start };
        return (text.to_owned(), plan);
    }
}

/// The finished rows of a conversation.
pub(crate) struct RenderedTrail {
    pub(crate) lines: Vec<Line<'static>>,
    /// Rows that go on where the one above was too long for the window.
    pub(crate) wrapped: HashSet<usize>,
}

struct Trail {
    rows: Vec<Line<'static>>,
    wrapped: HashSet<usize>,
    lane: Ink,
    /// Column where the text starts.
    text: usize,
    width: usize,
}

impl Trail {
    fn room(&self) -> usize {
        self.width.saturating_sub(self.text).clamp(8, 100)
    }

    /// One row: `mark` on the lane, `name` beside it, then `content`.
    fn row(&mut self, mark: Span<'static>, name: Span<'static>, content: Line<'static>) {
        let pad = self
            .text
            .saturating_sub(LANE + 2 + UnicodeWidthStr::width(name.content.as_ref()));
        let mut spans = vec![
            Span::raw(" ".repeat(LANE)),
            mark,
            Span::raw(" "),
            name,
            Span::raw(" ".repeat(pad)),
        ];
        spans.extend(content.spans);
        self.rows.push(Line::from(spans));
    }

    fn lane_mark(&self) -> Span<'static> {
        Span::styled("│", theme::ink(self.lane))
    }

    fn gap(&mut self) {
        if !self.rows.is_empty() {
            let row = Line::from(vec![Span::raw(" ".repeat(LANE)), self.lane_mark()]);
            self.rows.push(row);
        }
    }

    /// Text that starts with `mark` and `name` and keeps the lane for its further rows.
    fn block(&mut self, mark: Span<'static>, name: Span<'static>, lines: Vec<Line<'static>>) {
        let mut first = Some((mark, name));
        for line in lines {
            for (idx, row) in wrap_line(line, self.room()).into_iter().enumerate() {
                if idx > 0 {
                    self.wrapped.insert(self.rows.len());
                }
                let (mark, name) = first
                    .take()
                    .unwrap_or_else(|| (self.lane_mark(), Span::raw("")));
                self.row(mark, name, row);
            }
        }
    }

    fn plain(&mut self, lines: Vec<Line<'static>>) {
        let mark = self.lane_mark();
        self.block(mark, Span::raw(""), lines);
    }
}

/// Column where the text of these entries starts, right of the longest name.
pub(crate) fn text_column(entries: &[ChatEntry]) -> usize {
    let name_width = entries
        .iter()
        .filter_map(|entry| match entry {
            ChatEntry::AgentText { role, .. } if role != "system" => {
                Some(UnicodeWidthStr::width(role_label(role).as_str()).min(MAX_NAME))
            }
            _ => None,
        })
        .max()
        .unwrap_or(0)
        .max(5);
    LANE + 2 + name_width + 1
}

pub(crate) fn render_trail(input: &TrailInput<'_>) -> RenderedTrail {
    let mut trail = Trail {
        rows: Vec::new(),
        wrapped: HashSet::new(),
        lane: input.lane,
        text: text_column(input.entries),
        width: input.width,
    };
    // Who spoke last. A name is shown again after somebody else had the word.
    let mut speaker: Option<&str> = None;
    let mut idx = 0;
    while let Some(entry) = input.entries.get(idx) {
        idx += 1;
        match entry {
            ChatEntry::User(prompt) => {
                trail.gap();
                let style = theme::bold(Ink::Text);
                let (prompt, plan) = strip_directives(prompt);
                if plan {
                    trail.plain(vec![Line::styled("Plan first", theme::ink(Ink::Accent))]);
                }
                let lines = prompt
                    .trim_end()
                    .split('\n')
                    .map(|raw| Line::styled(raw.replace('\t', "    "), style))
                    .collect();
                trail.block(
                    Span::styled("○", theme::ink(Ink::Text)),
                    Span::styled("You", theme::ink(Ink::Mute)),
                    lines,
                );
                speaker = None;
            }
            ChatEntry::AgentText { role, text } if role == "system" => {
                trail.gap();
                let style = theme::ink(Ink::Soft);
                trail.plain(
                    text.split('\n')
                        .map(|raw| Line::styled(raw.to_owned(), style))
                        .collect(),
                );
            }
            ChatEntry::AgentText { role, text } => {
                let text = text.trim_matches('\n');
                if text.trim().is_empty() {
                    continue;
                }
                trail.gap();
                let lines = render_markdown(text, trail.room());
                if speaker == Some(role.as_str()) {
                    trail.plain(lines);
                } else {
                    let ink = theme::role_ink(role);
                    trail.block(
                        Span::styled("●", theme::ink(ink)),
                        Span::styled(truncate(&role_label(role), MAX_NAME), theme::ink(ink)),
                        lines,
                    );
                }
                speaker = Some(role);
            }
            ChatEntry::Tool(_) | ChatEntry::Thinking(_) => {
                let start = idx - 1;
                while matches!(
                    input.entries.get(idx),
                    Some(ChatEntry::Tool(_) | ChatEntry::Thinking(_))
                ) {
                    idx += 1;
                }
                let steps = &input.entries[start..idx];
                if input.show_steps {
                    step_rows(&mut trail, steps);
                } else if let Some(line) = steps_summary(steps) {
                    trail.plain(vec![line]);
                }
            }
            ChatEntry::Agent(id) => {
                let mut agents = (input.agents)(id);
                while let Some(ChatEntry::Agent(id)) = input.entries.get(idx) {
                    agents.extend((input.agents)(id));
                    idx += 1;
                }
                agent_rows(&mut trail, &agents);
                speaker = None;
            }
            ChatEntry::Verify {
                command,
                exit_code,
                passed,
            } => {
                trail.gap();
                let (mark, ink, words) = if *passed {
                    ("✓", Ink::Good, "Check passed".to_owned())
                } else {
                    ("✕", Ink::Bad, format!("Check failed with code {exit_code}"))
                };
                let line = Line::from(vec![
                    Span::styled(words, theme::bold(ink)),
                    Span::styled(format!("   {command}"), theme::ink(Ink::Mute)),
                ]);
                trail.block(
                    Span::styled(mark, theme::ink(ink)),
                    Span::raw(""),
                    vec![line],
                );
            }
            ChatEntry::Status { tag, text } => {
                let after_status = idx >= 2
                    && matches!(input.entries.get(idx - 2), Some(ChatEntry::Status { .. }));
                if !after_status {
                    trail.gap();
                }
                let (mark, ink) = match tag {
                    StatusTag::Info => (trail.lane_mark(), Ink::Soft),
                    StatusTag::Warning => (Span::styled("!", theme::bold(Ink::Wait)), Ink::Text),
                    StatusTag::Error => (Span::styled("✕", theme::ink(Ink::Bad)), Ink::Text),
                };
                let style = theme::ink(ink);
                let lines = text
                    .split('\n')
                    .map(|raw| Line::styled(raw.to_owned(), style))
                    .collect();
                trail.block(mark, Span::raw(""), lines);
            }
        }
    }
    RenderedTrail {
        lines: trail.rows,
        wrapped: trail.wrapped,
    }
}

fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// `4 files read, 2 commands run, 1 failed`.
fn steps_summary(steps: &[ChatEntry]) -> Option<Line<'static>> {
    let calls: Vec<&Step> = steps
        .iter()
        .filter_map(|entry| match entry {
            // A call that still runs, or waits for an answer, has not been done yet.
            ChatEntry::Tool(step) if step.state != StepState::Running => Some(step),
            _ => None,
        })
        .collect();
    let count = |kind: StepKind| {
        let labels = calls
            .iter()
            .filter(|step| step.kind == kind)
            .map(|step| step.label.as_str());
        // Reading one file twice is still one file, but a command that ran twice ran twice.
        if matches!(kind, StepKind::Read | StepKind::Change) {
            labels.collect::<HashSet<_>>().len()
        } else {
            labels.count()
        }
    };
    let parts: Vec<String> = [
        (StepKind::Read, "file read", "files read"),
        (StepKind::Change, "file changed", "files changed"),
        (StepKind::Search, "search", "searches"),
        (StepKind::Run, "command run", "commands run"),
        (StepKind::Other, "other step", "other steps"),
    ]
    .into_iter()
    .filter_map(|(kind, one, many)| {
        let n = count(kind);
        (n > 0).then(|| plural(n, one, many))
    })
    .collect();
    if parts.is_empty() {
        return None;
    }
    let mut spans = vec![Span::styled(parts.join(", "), theme::ink(Ink::Mute))];
    let failed = calls
        .iter()
        .filter(|step| step.state == StepState::Failed)
        .count();
    if failed > 0 {
        spans.push(Span::styled(", ", theme::ink(Ink::Mute)));
        spans.push(Span::styled(
            format!("{failed} failed"),
            theme::ink(Ink::Bad),
        ));
    }
    Some(Line::from(spans))
}

fn step_rows(trail: &mut Trail, steps: &[ChatEntry]) {
    let mute = theme::ink(Ink::Mute);
    for entry in steps {
        match entry {
            ChatEntry::Tool(step) => {
                let (mark, ink) = match step.state {
                    StepState::Running => ("●", Ink::Accent),
                    StepState::Done => ("✓", Ink::Good),
                    StepState::Failed => ("✕", Ink::Bad),
                };
                let label = truncate(&step.label, trail.room().saturating_sub(2));
                let (verb, what) = label.split_once(' ').unwrap_or((&label, ""));
                trail.plain(vec![Line::from(vec![
                    Span::styled(format!("{mark} "), theme::ink(ink)),
                    Span::styled(format!("{verb} "), theme::ink(Ink::Soft)),
                    Span::styled(what.to_owned(), mute),
                ])]);
                let room = trail.room().saturating_sub(4);
                let error: Vec<Line<'static>> = step
                    .error
                    .lines()
                    .filter(|line| !line.trim().is_empty())
                    .take(4)
                    .map(|line| Line::styled(format!("    {}", truncate(line, room)), mute))
                    .collect();
                trail.plain(error);
            }
            ChatEntry::Thinking(text) => {
                let style = mute.add_modifier(Modifier::ITALIC);
                trail.plain(
                    text.trim()
                        .lines()
                        .map(|line| Line::styled(line.to_owned(), style))
                        .collect(),
                );
            }
            _ => {}
        }
    }
}

/// The lanes left of an agent: `mark(level)` gives what stands on each level's lane.
fn lanes(levels: usize, mut mark: impl FnMut(usize) -> Span<'static>) -> Vec<Span<'static>> {
    let mut spans = vec![Span::raw(" ".repeat(LANE))];
    for level in 0..=levels {
        if level > 0 {
            spans.push(Span::raw(" "));
        }
        spans.push(mark(level));
    }
    spans
}

/// Draws the branches of `agents`, which come parent first.
fn agent_rows(trail: &mut Trail, agents: &[AgentLine]) {
    if agents.is_empty() {
        return;
    }
    // The ink of the lane that is open on each level.
    let mut open = vec![trail.lane];
    for agent in agents {
        let depth = agent.depth.clamp(1, open.len()).min(4);
        let ink = theme::role_ink(&agent.role);
        let shares_lane = depth < open.len();
        if depth + 1 < open.len() {
            trail.rows.push(close_row(&open, depth));
            open.truncate(depth + 1);
        }
        // An agent that follows another one on the same level shares its lane.
        open.truncate(depth);
        if !shares_lane {
            let mut spans = lanes(depth - 1, |level| {
                let mark = if level + 1 == depth { "├" } else { "│" };
                Span::styled(mark, theme::ink(open[level]))
            });
            spans.push(Span::styled("─", theme::ink(open[depth - 1])));
            spans.push(Span::styled("╮", theme::ink(ink)));
            trail.rows.push(Line::from(spans));
        }
        open.push(ink);
        let mark = if agent.running { "◉" } else { "●" };
        let mut spans = lanes(depth, |level| {
            let mark = if level == depth { mark } else { "│" };
            Span::styled(mark, theme::ink(open[level]))
        });
        let used = LANE + depth * 2 + 1;
        spans.push(Span::raw(
            " ".repeat(trail.text.saturating_sub(used).max(1)),
        ));
        let start = trail.text.max(used + 1);
        spans.extend(agent_text(agent, trail.width.saturating_sub(start)));
        trail.rows.push(Line::from(spans));
    }
    if agents.iter().all(|agent| !agent.running) {
        let row = close_row(&open, 0);
        trail.rows.push(row);
    }
}

/// Leads every lane deeper than `target` back to it: `├─┴─╯`.
fn close_row(open: &[Ink], target: usize) -> Line<'static> {
    let deepest = open.len() - 1;
    let mut spans = vec![Span::raw(" ".repeat(LANE))];
    for (level, ink) in open.iter().enumerate() {
        if level > 0 {
            let joined = level > target;
            spans.push(Span::styled(
                if joined { "─" } else { " " },
                theme::ink(*ink),
            ));
        }
        let mark = match level {
            _ if level < target => "│",
            _ if level == target => "├",
            _ if level == deepest => "╯",
            _ => "┴",
        };
        spans.push(Span::styled(mark, theme::ink(*ink)));
    }
    Line::from(spans)
}

/// `Atlas    Keep a message until the server confirms it        done, 1 min`.
pub(crate) fn agent_text(agent: &AgentLine, width: usize) -> Vec<Span<'static>> {
    let name = truncate(&agent.name, 14);
    let name_width = UnicodeWidthStr::width(name.as_str()).max(8) + 1;
    let note_width = UnicodeWidthStr::width(agent.note.as_str());
    let task = truncate(
        &agent.task,
        width.saturating_sub(name_width + note_width + 2),
    );
    let used = name_width + UnicodeWidthStr::width(task.as_str()) + note_width;
    let name_pad = name_width - UnicodeWidthStr::width(name.as_str());
    vec![
        Span::styled(name, theme::bold(theme::role_ink(&agent.role))),
        Span::raw(" ".repeat(name_pad)),
        Span::styled(task, theme::ink(Ink::Soft)),
        Span::raw(" ".repeat(width.saturating_sub(used))),
        Span::styled(agent.note.clone(), theme::ink(agent.tone)),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(depth: usize, name: &str, role: &str, running: bool) -> AgentLine {
        AgentLine {
            run_id: name.to_lowercase(),
            depth,
            name: name.to_owned(),
            role: role.to_owned(),
            task: "Do a part".to_owned(),
            note: if running { "working" } else { "done" }.to_owned(),
            tone: Ink::Good,
            running,
        }
    }

    fn rows(entries: &[ChatEntry], agents: &[AgentLine], show_steps: bool) -> Vec<String> {
        render_trail(&TrailInput {
            entries,
            agents: &|id| agents.iter().filter(|a| a.run_id == id).cloned().collect(),
            lane: Ink::Accent,
            width: 60,
            show_steps,
        })
        .lines
        .iter()
        .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect())
        .collect()
    }

    fn text(role: &str, text: &str) -> ChatEntry {
        ChatEntry::AgentText {
            role: role.to_owned(),
            text: text.to_owned(),
        }
    }

    fn call(entries: &mut Vec<ChatEntry>, tool: &str, input: serde_json::Value) {
        push_agent_event(
            entries,
            "alpha",
            &AgentEvent::ToolCall {
                name: tool.to_owned(),
                input,
            },
        );
    }

    fn result(entries: &mut Vec<ChatEntry>, name: &str, output: &str, is_error: bool) {
        push_agent_event(
            entries,
            "alpha",
            &AgentEvent::ToolResult {
                name: name.to_owned(),
                output: output.to_owned(),
                is_error,
            },
        );
    }

    #[test]
    fn agents_branch_off_and_come_back() {
        let entries = [
            ChatEntry::User("Fix it".to_owned()),
            text("alpha", "I ask two."),
            ChatEntry::Agent("atlas".to_owned()),
            ChatEntry::Agent("vega".to_owned()),
            ChatEntry::Agent("terra".to_owned()),
            text("alpha", "Done."),
        ];
        let agents = [
            agent(1, "Atlas", "hunter", false),
            agent(2, "Vega", "watchdog", false),
            agent(1, "Terra", "scout", false),
        ];
        let rows = rows(&entries, &agents, false);
        let lanes: Vec<&str> = rows.iter().map(|r| r.get(..).unwrap().trim_end()).collect();
        assert!(lanes[0].starts_with(" ○ You   Fix it"), "{rows:#?}");
        assert!(lanes[2].starts_with(" ● Alpha I ask two."), "{rows:#?}");
        assert_eq!(lanes[3], " ├─╮");
        assert!(lanes[4].starts_with(" │ ●     Atlas"), "{rows:#?}");
        assert_eq!(lanes[5], " │ ├─╮");
        assert!(lanes[6].starts_with(" │ │ ●   Vega"), "{rows:#?}");
        assert_eq!(lanes[7], " │ ├─╯");
        assert!(lanes[8].starts_with(" │ ●     Terra"), "{rows:#?}");
        assert_eq!(lanes[9], " ├─╯");
        assert!(lanes[11].starts_with(" ● Alpha Done."), "{rows:#?}");
    }

    #[test]
    fn what_a_window_adds_for_the_model_is_not_shown() {
        let sent = format!("[SOUL: Calm (calm)]\nBe calm.\n[/SOUL]\n\n{PLAN_DIRECTIVE}Fix it");
        assert_eq!(strip_directives(&sent), ("Fix it".to_owned(), true));
        assert_eq!(strip_directives("  [x] a"), ("  [x] a".to_owned(), false));
    }

    #[test]
    fn a_branch_stays_open_while_an_agent_works() {
        let entries = [ChatEntry::Agent("atlas".to_owned())];
        let rows = rows(&entries, &[agent(1, "Atlas", "hunter", true)], false);
        assert_eq!(rows.len(), 2, "{rows:#?}");
        assert!(!rows.iter().any(|r| r.contains('╯')));
    }

    #[test]
    fn steps_are_counted_and_open_on_request() {
        let mut entries = Vec::new();
        call(
            &mut entries,
            "Read",
            serde_json::json!({"file_path": "/a/src/queue.py"}),
        );
        call(
            &mut entries,
            "Read",
            serde_json::json!({"file_path": "/a/src/queue.py"}),
        );
        call(
            &mut entries,
            "Bash",
            serde_json::json!({"command": "pytest -q"}),
        );
        assert!(rows(&entries, &[], false).is_empty(), "nothing is done yet");
        result(&mut entries, "toolu_1", "ok", false);
        result(&mut entries, "toolu_2", "ok", false);
        result(&mut entries, "toolu_3", "1 failed, 13 passed", true);

        let closed = rows(&entries, &[], false);
        assert_eq!(closed.len(), 1);
        assert!(closed[0].ends_with("1 file read, 1 command run, 1 failed"));

        let mut twice = entries.clone();
        call(
            &mut twice,
            "Bash",
            serde_json::json!({"command": "pytest -q"}),
        );
        result(&mut twice, "Bash", "ok", false);
        let counted = rows(&twice, &[], false);
        assert!(counted[0].contains("2 commands run"), "{counted:?}");

        let open = rows(&entries, &[], true).join("\n");
        assert!(open.contains("✓ Read src/queue.py"), "{open}");
        assert!(open.contains("✕ Ran pytest -q"), "{open}");
        assert!(open.contains("1 failed, 13 passed"), "{open}");
        assert!(
            !open.contains("toolu_"),
            "call ids mean nothing to a person"
        );
    }

    #[test]
    fn a_result_goes_to_the_call_with_its_name() {
        let mut entries = Vec::new();
        call(&mut entries, "read_file", serde_json::json!({"path": "a"}));
        call(
            &mut entries,
            "bash",
            serde_json::json!({"command": "false"}),
        );
        result(&mut entries, "bash", "exit 1", true);
        let states: Vec<StepState> = entries
            .iter()
            .filter_map(|e| match e {
                ChatEntry::Tool(step) => Some(step.state),
                _ => None,
            })
            .collect();
        assert_eq!(states, [StepState::Running, StepState::Failed]);
    }

    #[test]
    fn rows_never_exceed_the_width() {
        let long = "word ".repeat(40) + &"x".repeat(150) + " çğış 日本語のテキスト";
        let entries = [
            ChatEntry::User(long.clone()),
            text(
                "watchdog",
                &format!(
                    "- {long}\n12. {long}\n```\n{long}\n```\n| a | b |\n|---|---|\n| {long} | x |"
                ),
            ),
            ChatEntry::Agent("atlas".to_owned()),
            problem(long.clone()),
        ];
        let mut one = agent(1, "Atlas", "hunter", false);
        one.task = long;
        for width in [40usize, 60, 100, 200] {
            let one = one.clone();
            let lines = render_trail(&TrailInput {
                entries: &entries,
                agents: &|_| vec![one.clone()],
                lane: Ink::Accent,
                width,
                show_steps: true,
            })
            .lines;
            for line in &lines {
                let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
                assert!(
                    UnicodeWidthStr::width(text.as_str()) <= width,
                    "{width}: {text:?}"
                );
            }
        }
    }
}
