//! Pure formatting helpers for the `/tasks`, `/context` and `/usage` slash commands.
//!
//! Everything here is side-effect free so the TUI glue in `exec.rs` / `state.rs`
//! only has to gather data and push the returned lines into the chat buffer.

use dingo_core::engine::RunStatus;
use dingo_core::server::compute_cache_hit_pct;
use dingo_core::store::{RunRecord, TodoItem, TodoStatus, UsageRow, UsageScope};

use dingo_core::transport::LocalStream;

use dingo_core::config::{
    clamp_auto_compact_threshold_pct, load_run_role_instructions, resolve_context_window_for_model,
    resolve_provider_default_model, ProjectConfig,
};
use dingo_core::mcp::{discover_mcp_servers, format_mcp_catalog};
use dingo_core::server::ClientRequest;

use super::super::{
    collect_root_and_descendants, short_id, truncate, AttachState, ChatEntry, InputAction,
    StatusTag,
};

const USAGE_HINT: &str = "usage: /usage [session|project|today]";
const BAR_WIDTH: usize = 24;

/// Parses `/tasks`, `/context` and `/usage [scope]`; returns `None` for other input.
pub(crate) fn parse_view_command(trimmed: &str) -> Option<InputAction> {
    let (cmd, rest) = match trimmed.split_once(char::is_whitespace) {
        Some((cmd, rest)) => (cmd, rest.trim()),
        None => (trimmed, ""),
    };
    match cmd {
        "/tasks" if rest.is_empty() => Some(InputAction::ShowTasks),
        "/tasks" => Some(InputAction::Notice("usage: /tasks".to_owned())),
        "/context" if rest.is_empty() => Some(InputAction::ShowContext),
        "/context" => Some(InputAction::Notice("usage: /context".to_owned())),
        "/usage" => Some(match rest.to_ascii_lowercase().as_str() {
            "" | "session" => InputAction::ShowUsage {
                scope: UsageScope::Session,
            },
            "project" => InputAction::ShowUsage {
                scope: UsageScope::Project,
            },
            "today" => InputAction::ShowUsage {
                scope: UsageScope::Today,
            },
            _ => InputAction::Notice(USAGE_HINT.to_owned()),
        }),
        _ => None,
    }
}

/// Compact human-readable token count (`950`, `12.3k`, `1.2M`).
pub(crate) fn fmt_tokens(n: u64) -> String {
    match n {
        0..=999 => n.to_string(),
        1_000..=999_999 => format!("{:.1}k", n as f64 / 1_000.0),
        _ => format!("{:.1}M", n as f64 / 1_000_000.0),
    }
}

fn bar(pct: u64) -> String {
    let filled = ((pct.min(100) as usize) * BAR_WIDTH).div_ceil(100);
    format!("[{}{}]", "█".repeat(filled), "░".repeat(BAR_WIDTH - filled))
}

fn run_state_label(status: RunStatus) -> &'static str {
    match status {
        RunStatus::Queued => "pending",
        RunStatus::Running | RunStatus::Verifying | RunStatus::Reviewing => "running",
        RunStatus::ReadyForMerge | RunStatus::Completed => "done",
        RunStatus::Failed => "failed",
        RunStatus::Cancelled => "cancelled",
    }
}

fn todo_state_label(status: TodoStatus) -> &'static str {
    match status {
        TodoStatus::Pending => "pending",
        TodoStatus::InProgress => "running",
        TodoStatus::Completed => "done",
        TodoStatus::Cancelled => "cancelled",
    }
}

/// Unified `/tasks` table: subagent runs (with nesting depth) followed by checklist items.
///
/// `todos` is `None` when the checklist has not been loaded yet.
pub(crate) fn format_tasks_lines(
    root: &RunRecord,
    descendants: &[(&RunRecord, usize)],
    todos: Option<&[TodoItem]>,
) -> Vec<String> {
    let mut lines = vec![format!(
        "Tasks for {} ({}):",
        short_id(&root.id),
        run_state_label(root.status)
    )];
    lines.push(format!(
        "  {:<9} {:<8} {:<16} {:<13} {:<9} TASK",
        "KIND", "ID", "ROLE", "BACKEND", "STATUS"
    ));
    let mut rows = 0usize;
    for (run, depth) in descendants {
        rows += 1;
        let indent = "·".repeat(depth.saturating_sub(1));
        lines.push(format!(
            "  {:<9} {:<8} {:<16} {:<13} {:<9} {}",
            "subagent",
            short_id(&run.id),
            truncate(
                &format!("{indent}{}", dingo_core::role_display_name(&run.role_name)),
                16
            ),
            run.worker.to_string(),
            run_state_label(run.status),
            truncate(&run.prompt, 48),
        ));
    }
    match todos {
        Some(items) => {
            for item in items {
                rows += 1;
                lines.push(format!(
                    "  {:<9} {:<8} {:<16} {:<13} {:<9} {}",
                    "todo",
                    truncate(&item.id, 8),
                    "-",
                    "-",
                    todo_state_label(item.status),
                    truncate(&item.content, 60),
                ));
            }
        }
        None => lines.push("  (checklist not loaded yet; run /tasks again)".to_owned()),
    }
    if rows == 0 && todos.is_some() {
        lines.push("  (no subagents or checklist items)".to_owned());
    }
    let running = descendants
        .iter()
        .filter(|(r, _)| run_state_label(r.status) == "running")
        .count();
    let done_todos = todos
        .map(|t| {
            t.iter()
                .filter(|i| i.status == TodoStatus::Completed)
                .count()
        })
        .unwrap_or(0);
    lines.push(format!(
        "  {} subagents ({running} running) · {done_todos}/{} todos done",
        descendants.len(),
        todos.map_or(0, <[TodoItem]>::len),
    ));
    lines
}

fn push_info_lines(state: &mut AttachState, lines: Vec<String>) {
    let Some(run_id) = state.selected_run_id() else {
        return;
    };
    let entries = state.buffers.entry(run_id).or_default();
    for text in lines {
        entries.push(ChatEntry::Status {
            tag: StatusTag::Info,
            text,
        });
    }
    state.auto_scroll = true;
}

/// Renders a `/usage` reply into the selected session's chat buffer.
pub(crate) fn push_usage_lines(state: &mut AttachState, scope: UsageScope, rows: &[UsageRow]) {
    state.banner = Some(format!("Local usage ({}) loaded", scope.as_str()));
    push_info_lines(state, format_usage_lines(scope, rows));
}

/// `/tasks`: renders from cached runs/todos immediately; requests todos when not cached yet.
pub(crate) fn show_tasks(state: &mut AttachState, writer: &mut LocalStream) {
    let Some((root_idx, descendants)) =
        collect_root_and_descendants(&state.runs, state.selected_idx)
    else {
        state.banner = Some("Select a session to view /tasks".to_owned());
        return;
    };
    let root = state.runs[root_idx].clone();
    let todos = state.todos_by_run.get(&root.id).cloned();
    if todos.is_none() {
        state.send_or_warn(
            writer,
            &ClientRequest::GetTodos {
                run_id: root.id.clone(),
            },
        );
    }
    let children: Vec<(&RunRecord, usize)> = descendants
        .iter()
        .map(|&(idx, depth)| (&state.runs[idx], depth))
        .collect();
    let lines = format_tasks_lines(&root, &children, todos.as_deref());
    state.banner = Some(format!("Tasks: {} subagents", children.len()));
    push_info_lines(state, lines);
}

/// `/context`: estimates the selected session's context usage from the loaded transcript.
pub(crate) fn show_context(state: &mut AttachState) {
    let Some(run) = state.selected_run().cloned() else {
        state.banner = Some("Select a session to view /context".to_owned());
        return;
    };
    let inputs = context_inputs(state, &run);
    state.banner = Some("Context estimate printed to chat".to_owned());
    push_info_lines(state, format_context_lines(&inputs));
}

/// Gathers every input to the context estimate for `run`.
///
/// Shared by `/context` and the header `ctx%` so the two numbers can never disagree.
pub(crate) fn context_inputs(state: &AttachState, run: &RunRecord) -> ContextInputs {
    let (message_chars, tool_chars) = state
        .buffers
        .get(&run.id)
        .map_or((0, 0), |entries| transcript_char_totals(entries));
    let model = state
        .role_models
        .get(&run.role_name)
        .and_then(|(_, model)| model.clone())
        .or_else(|| run.routing.as_ref().and_then(|r| r.model.clone()))
        .or_else(|| resolve_provider_default_model(run.worker));
    let window_tokens = match model.as_deref() {
        Some(m) => resolve_context_window_for_model(m, state.context_window_tokens),
        None => state.context_window_tokens,
    };
    let threshold_pct = clamp_auto_compact_threshold_pct(
        ProjectConfig::load_from_dir(&state.project_root)
            .ok()
            .flatten()
            .unwrap_or_default()
            .defaults
            .auto_compact_threshold_pct,
    );
    let skills_chars: usize = state
        .skills
        .iter()
        .map(|s| s.name.chars().count() + s.description.chars().count())
        .sum();
    let mcp_chars = format_mcp_catalog(&discover_mcp_servers(&state.project_root))
        .chars()
        .count();
    ContextInputs {
        model,
        window_tokens,
        threshold_pct,
        system_chars: load_run_role_instructions(&state.project_root, &run.role_name)
            .map_or(0, |t| t.chars().count()),
        message_chars,
        tool_chars,
        skills_mcp_chars: skills_chars + mcp_chars,
        compacted_chars: run
            .compacted_context
            .as_deref()
            .map_or(0, |t| t.chars().count()),
    }
}

/// `(used_tokens, window_tokens)` for `run`; the single source for `/context` and `ctx%`.
pub(crate) fn context_usage(state: &AttachState, run: &RunRecord) -> (u64, u64) {
    let inputs = context_inputs(state, run);
    (inputs.total_tokens(), inputs.window_tokens.max(1))
}

/// `ctx%` label; same integer percentage as the `/context` total line.
pub(crate) fn context_pct(used_tokens: u64, window_tokens: u64) -> String {
    let window = window_tokens.max(1);
    if used_tokens == 0 {
        "-".to_owned()
    } else {
        format!("{}%", used_tokens.saturating_mul(100) / window)
    }
}

/// Header `ctx%`, recomputed only when the run, its role model or the transcript changed.
pub(crate) fn context_pct_label(state: &mut AttachState, run: &RunRecord) -> String {
    let version = state.transcript_version;
    let fresh =
        state
            .context_usage_cache
            .as_ref()
            .is_some_and(|(run_id, role, cached_version, _, _)| {
                run_id == &run.id && role == &run.role_name && *cached_version == version
            });
    if !fresh {
        let (used, window) = context_usage(state, run);
        state.context_usage_cache =
            Some((run.id.clone(), run.role_name.clone(), version, used, window));
    }
    match state.context_usage_cache.as_ref() {
        Some((_, _, _, used, window)) => context_pct(*used, *window),
        None => "-".to_owned(),
    }
}

/// Rough `char/4` token estimate (rounded up).
pub(crate) fn estimate_tokens(chars: usize) -> u64 {
    (chars as u64).div_ceil(4)
}

/// Character totals `(messages, tool_outputs)` taken from the loaded transcript entries.
pub(crate) fn transcript_char_totals(entries: &[ChatEntry]) -> (usize, usize) {
    let mut messages = 0usize;
    let mut tools = 0usize;
    for entry in entries {
        match entry {
            ChatEntry::User(text) => messages += text.chars().count(),
            ChatEntry::AgentText { text, .. } => messages += text.chars().count(),
            ChatEntry::Tool { summary, .. } => tools += summary.chars().count(),
            ChatEntry::Verify { command, .. } => tools += command.chars().count(),
            ChatEntry::Status { .. } => {}
        }
    }
    (messages, tools)
}

/// Inputs for [`format_context_lines`]; all `*_chars` are raw character counts.
pub(crate) struct ContextInputs {
    pub(crate) model: Option<String>,
    pub(crate) window_tokens: u64,
    pub(crate) threshold_pct: u8,
    pub(crate) system_chars: usize,
    pub(crate) message_chars: usize,
    pub(crate) tool_chars: usize,
    pub(crate) skills_mcp_chars: usize,
    pub(crate) compacted_chars: usize,
}

impl ContextInputs {
    /// `(label, estimated tokens)` parts shown by `/context`.
    pub(crate) fn parts(&self) -> [(&'static str, u64); 5] {
        [
            ("System prompt", estimate_tokens(self.system_chars)),
            ("Compacted summary", estimate_tokens(self.compacted_chars)),
            ("User/agent messages", estimate_tokens(self.message_chars)),
            ("Tool outputs", estimate_tokens(self.tool_chars)),
            ("Skills/MCP", estimate_tokens(self.skills_mcp_chars)),
        ]
    }

    /// Sum of every part; this is the number the header `ctx%` reports.
    pub(crate) fn total_tokens(&self) -> u64 {
        self.parts().iter().map(|(_, tokens)| *tokens).sum()
    }
}

/// `/context` breakdown with percentages of the window and a simple fill bar.
pub(crate) fn format_context_lines(input: &ContextInputs) -> Vec<String> {
    let window = input.window_tokens.max(1);
    let parts = input.parts();
    let total = input.total_tokens();
    let pct_of = |t: u64| t.saturating_mul(100) / window;
    let total_pct = pct_of(total);
    let threshold_tokens = window.saturating_mul(u64::from(input.threshold_pct)) / 100;
    let mut lines = vec![format!(
        "Context window (estimate, ~chars/4){}:",
        input
            .model
            .as_deref()
            .map(|m| format!(" model {m}"))
            .unwrap_or_default()
    )];
    lines.push(format!(
        "  {} {total_pct}%  ~{} / {} tokens",
        bar(total_pct),
        fmt_tokens(total),
        fmt_tokens(window)
    ));
    for (label, tokens) in parts {
        if tokens == 0 && label == "Compacted summary" {
            continue;
        }
        lines.push(format!(
            "  {:<20} ~{:>7} tokens  {:>3}%",
            label,
            fmt_tokens(tokens),
            pct_of(tokens)
        ));
    }
    let status = if total >= threshold_tokens {
        "at/over threshold: auto-compact due"
    } else {
        "below threshold"
    };
    lines.push(format!(
        "  Auto-compact at {}% (~{} tokens): {status}",
        input.threshold_pct,
        fmt_tokens(threshold_tokens)
    ));
    lines
}

/// `/usage` rollup: per-backend table plus a totals line.
pub(crate) fn format_usage_lines(scope: UsageScope, rows: &[UsageRow]) -> Vec<String> {
    let title = match scope {
        UsageScope::Session => "this session (root run + subagents)",
        UsageScope::Project => "this project (all runs)",
        UsageScope::Today => "today, UTC (all projects)",
    };
    let mut lines = vec![format!("Local usage - {title}:")];
    if rows.is_empty() {
        lines.push("  (no runs recorded)".to_owned());
        return lines;
    }
    lines.push(format!(
        "  {:<14} {:>5} {:>9} {:>9} {:>7} {:>6}",
        "BACKEND", "RUNS", "INPUT", "OUTPUT", "CACHE", "TOOLS"
    ));
    let cache = |r: &UsageRow| {
        compute_cache_hit_pct(r.input_tokens, r.cache_read_tokens, r.cache_write_tokens)
            .map_or_else(|| "-".to_owned(), |p| format!("{p}%"))
    };
    let mut total = UsageRow {
        worker: rows[0].worker,
        runs: 0,
        input_tokens: 0,
        output_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        tool_calls: 0,
    };
    for r in rows {
        lines.push(format!(
            "  {:<14} {:>5} {:>9} {:>9} {:>7} {:>6}",
            r.worker.to_string(),
            r.runs,
            fmt_tokens(r.input_tokens),
            fmt_tokens(r.output_tokens),
            cache(r),
            r.tool_calls
        ));
        total.runs += r.runs;
        total.input_tokens += r.input_tokens;
        total.output_tokens += r.output_tokens;
        total.cache_read_tokens += r.cache_read_tokens;
        total.cache_write_tokens += r.cache_write_tokens;
        total.tool_calls += r.tool_calls;
    }
    lines.push(format!(
        "  {:<14} {:>5} {:>9} {:>9} {:>7} {:>6}",
        "TOTAL",
        total.runs,
        fmt_tokens(total.input_tokens),
        fmt_tokens(total.output_tokens),
        cache(&total),
        total.tool_calls
    ));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use dingo_core::adapter::CliKind;
    use dingo_core::workspace::MergePolicy;
    use std::path::PathBuf;

    fn run(id: &str, parent: Option<&str>, status: RunStatus) -> RunRecord {
        RunRecord {
            routing: None,
            bot_id: None,
            bot_revision_id: None,
            project_id: None,
            trigger: None,
            id: id.to_owned(),
            parent_run_id: parent.map(ToOwned::to_owned),
            role_name: "worker".to_owned(),
            project_root: PathBuf::from("/tmp/p"),
            prompt: format!("do {id}"),
            worker: CliKind::Claude,
            reviewer: None,
            status,
            merge_policy: MergePolicy::ManualApproval,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            session_id: None,
            compacted_context: None,
            context_used: None,
            created_at_ms: 0,
            updated_at_ms: 0,
            summary: None,
            error: None,
            worktree_path: None,
            branch_name: None,
            base_branch: None,
            name: None,
        }
    }

    #[test]
    fn parses_view_commands_and_arguments() {
        assert_eq!(parse_view_command("/tasks"), Some(InputAction::ShowTasks));
        assert_eq!(
            parse_view_command("/context"),
            Some(InputAction::ShowContext)
        );
        assert_eq!(
            parse_view_command("/usage"),
            Some(InputAction::ShowUsage {
                scope: UsageScope::Session
            })
        );
        assert_eq!(
            parse_view_command("/usage TODAY"),
            Some(InputAction::ShowUsage {
                scope: UsageScope::Today
            })
        );
        assert_eq!(
            parse_view_command("/usage project"),
            Some(InputAction::ShowUsage {
                scope: UsageScope::Project
            })
        );
        assert_eq!(
            parse_view_command("/usage week"),
            Some(InputAction::Notice(USAGE_HINT.to_owned()))
        );
        assert!(matches!(
            parse_view_command("/tasks now"),
            Some(InputAction::Notice(_))
        ));
        assert!(matches!(
            parse_view_command("/context x"),
            Some(InputAction::Notice(_))
        ));
        assert_eq!(parse_view_command("/taskset"), None);
        assert_eq!(parse_view_command("/todos"), None);
    }

    #[test]
    fn tasks_table_merges_subagents_and_todos() {
        let root = run("root0001", None, RunStatus::Running);
        let c1 = run("child001", Some("root0001"), RunStatus::Running);
        let c2 = run("child002", Some("root0001"), RunStatus::Failed);
        let todos = vec![
            TodoItem {
                id: "1".to_owned(),
                content: "write tests".to_owned(),
                status: TodoStatus::Completed,
            },
            TodoItem {
                id: "2".to_owned(),
                content: "ship".to_owned(),
                status: TodoStatus::Pending,
            },
        ];
        let lines = format_tasks_lines(&root, &[(&c1, 1), (&c2, 1)], Some(&todos));
        let text = lines.join("\n");
        assert!(text.contains("child001"));
        assert!(text.contains("running"));
        assert!(text.contains("failed"));
        assert!(text.contains("write tests"));
        assert!(text.contains("2 subagents (1 running) · 1/2 todos done"));

        let unloaded = format_tasks_lines(&root, &[], None).join("\n");
        assert!(unloaded.contains("not loaded yet"));
        let empty = format_tasks_lines(&root, &[], Some(&[])).join("\n");
        assert!(empty.contains("no subagents or checklist items"));
    }

    #[test]
    fn context_breakdown_reports_percentages_and_threshold() {
        let input = ContextInputs {
            model: Some("claude-sonnet-5-5".to_owned()),
            window_tokens: 1_000,
            threshold_pct: 80,
            system_chars: 400,
            message_chars: 2_000,
            tool_chars: 400,
            skills_mcp_chars: 0,
            compacted_chars: 0,
        };
        let text = format_context_lines(&input).join("\n");
        assert!(text.contains("estimate"));
        assert!(
            text.contains("~700 / 1.0k tokens") || text.contains("~700 / 1000"),
            "{text}"
        );
        assert!(text.contains("70%"));
        assert!(text.contains("below threshold"));
        assert!(!text.contains("Compacted summary"));

        let over = ContextInputs {
            message_chars: 3_200,
            ..input
        };
        let text = format_context_lines(&over).join("\n");
        assert!(text.contains("auto-compact due"));
        assert!(text.contains("Auto-compact at 80% (~800 tokens)"));
    }

    #[test]
    fn transcript_totals_split_messages_and_tools() {
        let entries = vec![
            ChatEntry::User("abcd".to_owned()),
            ChatEntry::AgentText {
                role: "worker".to_owned(),
                text: "efgh".to_owned(),
            },
            ChatEntry::Tool {
                role: "worker".to_owned(),
                summary: "xyz".to_owned(),
                is_error: false,
            },
        ];
        assert_eq!(transcript_char_totals(&entries), (8, 3));
        assert_eq!(estimate_tokens(5), 2);
    }

    #[test]
    fn usage_table_shows_backends_totals_and_cache_ratio() {
        let rows = vec![
            UsageRow {
                worker: CliKind::Claude,
                runs: 2,
                input_tokens: 1_000,
                output_tokens: 200,
                cache_read_tokens: 3_000,
                cache_write_tokens: 0,
                tool_calls: 12,
            },
            UsageRow {
                worker: CliKind::OpenCode,
                runs: 1,
                input_tokens: 500,
                output_tokens: 50,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                tool_calls: 3,
            },
        ];
        let text = format_usage_lines(UsageScope::Project, &rows).join("\n");
        assert!(text.contains("this project"));
        assert!(text.contains("75%"), "{text}");
        assert!(text.contains("TOTAL"));
        assert!(text.contains("1.5k"));
        assert!(text.contains("15"));
        let empty = format_usage_lines(UsageScope::Today, &[]).join("\n");
        assert!(empty.contains("no runs recorded"));
    }
}
