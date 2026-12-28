//! Automatic retrospective analysis for finished orchestration runs.
//!
//! Inspects a [`RunRecord`] and its [`StoredEvent`] stream to extract errors,
//! failed tool results, repeated/retried tool calls, and recovery paths, then
//! distills them into a [`RetrospectiveProposal`] and memory-ready markdown.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::adapter::AgentEvent;
use crate::engine::RunStatus;
use crate::store::{RunRecord, StoredEvent};

const MAX_TITLE_CHARS: usize = 96;
const MAX_DETAIL_CHARS: usize = 240;
const MAX_HINT_CHARS: usize = 72;
const MAX_SUMMARY_CHARS: usize = 320;
const CONSECUTIVE_REPEAT_THRESHOLD: usize = 2;
const TOTAL_REPEAT_THRESHOLD: usize = 3;

/// A single error, tool failure, or retry loop observed during a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetrospectiveIssue {
    pub kind: String,
    pub detail: String,
    pub tool_name: Option<String>,
    pub seq: i64,
}

/// Structured post-run analysis and memory candidate for a finished run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetrospectiveProposal {
    pub run_id: String,
    pub display_name: String,
    pub status: String,
    pub title: String,
    pub summary: String,
    pub issues: Vec<RetrospectiveIssue>,
    pub resolution: String,
    pub lessons: Vec<String>,
    pub suggested_tags: Vec<String>,
    pub worth_saving: bool,
}

#[derive(Debug, Clone)]
struct ToolCallObs {
    seq: i64,
    name: String,
    canonical_input: String,
    hint: Option<String>,
}

#[derive(Debug, Clone)]
struct ToolResultObs {
    seq: i64,
    name: String,
    output: String,
    is_error: bool,
}

#[derive(Debug, Clone)]
struct RepeatStreak {
    name: String,
    canonical_input: String,
    hint: Option<String>,
    first_repeat_seq: i64,
    count: usize,
}

/// Analyzes a finished [`RunRecord`] and its event history to produce a [`RetrospectiveProposal`].
///
/// Cleanly completed runs with no errors, tool failures, or repeated identical tool calls
/// produce `worth_saving = false` with a concise summary. Failed runs and succeeded runs that
/// recovered from intermediate failures produce `worth_saving = true` with extracted issues,
/// resolution context, lessons, and suggested memory tags.
pub fn generate_retrospective(run: &RunRecord, events: &[StoredEvent]) -> RetrospectiveProposal {
    let display_name = run.display_name();
    let status = run.status.as_str().to_owned();

    let mut ordered: Vec<&StoredEvent> = events.iter().collect();
    ordered.sort_by_key(|ev| (ev.seq, ev.created_at_ms));

    let mut tool_calls: Vec<ToolCallObs> = Vec::new();
    let mut tool_results: Vec<ToolResultObs> = Vec::new();
    let mut failed_events: Vec<(i64, String)> = Vec::new();
    let mut completed_summaries: Vec<String> = Vec::new();
    let mut text_segments: Vec<(i64, String)> = Vec::new();
    let mut active_text_seq: Option<i64> = None;
    let mut active_text = String::new();

    for ev in &ordered {
        if !matches!(ev.event, AgentEvent::TextDelta { .. }) {
            flush_text_segment(&mut active_text_seq, &mut active_text, &mut text_segments);
        }

        match &ev.event {
            AgentEvent::TextDelta { text } => {
                if active_text_seq.is_none() {
                    active_text_seq = Some(ev.seq);
                }
                active_text.push_str(text);
            }
            AgentEvent::ToolCall { name, input } => {
                tool_calls.push(ToolCallObs {
                    seq: ev.seq,
                    name: name.clone(),
                    canonical_input: serde_json::to_string(input).unwrap_or_default(),
                    hint: summarize_tool_input(input),
                });
            }
            AgentEvent::ToolResult {
                name,
                output,
                is_error,
            } => {
                tool_results.push(ToolResultObs {
                    seq: ev.seq,
                    name: name.clone(),
                    output: output.clone(),
                    is_error: *is_error,
                });
            }
            AgentEvent::Completed { summary } => {
                if let Some(text) = summary.as_deref().map(collapse_whitespace) {
                    if !text.is_empty() {
                        completed_summaries.push(text);
                    }
                }
            }
            AgentEvent::Failed { message } => {
                let clean = collapse_whitespace(message);
                let detail = if clean.is_empty() {
                    "Agent emitted a failed event without a message".to_owned()
                } else {
                    clean
                };
                failed_events.push((ev.seq, detail));
            }
            AgentEvent::Started { .. }
            | AgentEvent::Thinking { .. }
            | AgentEvent::Usage { .. }
            | AgentEvent::Notice { .. }
            | AgentEvent::Unknown => {}
        }
    }
    flush_text_segment(&mut active_text_seq, &mut active_text, &mut text_segments);

    let mut issues: Vec<RetrospectiveIssue> = Vec::new();

    for res in &tool_results {
        if res.is_error {
            let clean = collapse_whitespace(&res.output);
            let detail = if clean.is_empty() {
                format!("Tool '{}' returned an error with empty output", res.name)
            } else {
                clip_text(&clean, MAX_DETAIL_CHARS)
            };
            issues.push(RetrospectiveIssue {
                kind: "tool_failure".to_owned(),
                detail,
                tool_name: Some(res.name.clone()),
                seq: res.seq,
            });
        }
    }

    collect_repeated_tool_issues(&tool_calls, &mut issues);

    let mut recorded_failure_texts: HashSet<String> = HashSet::new();
    for (seq, msg) in &failed_events {
        recorded_failure_texts.insert(msg.clone());
        issues.push(RetrospectiveIssue {
            kind: "agent_failed".to_owned(),
            detail: clip_text(msg, MAX_DETAIL_CHARS),
            tool_name: None,
            seq: *seq,
        });
    }

    let last_seq = ordered.last().map_or(0, |ev| ev.seq);
    if let Some(raw_err) = run.error.as_deref() {
        let clean_err = collapse_whitespace(raw_err);
        let is_user_cancel = run.status == RunStatus::Cancelled
            && clean_err.to_ascii_lowercase().contains("cancelled by user");
        if !clean_err.is_empty() && !is_user_cancel && !recorded_failure_texts.contains(&clean_err)
        {
            issues.push(RetrospectiveIssue {
                kind: "run_error".to_owned(),
                detail: clip_text(&clean_err, MAX_DETAIL_CHARS),
                tool_name: None,
                seq: last_seq,
            });
        }
    }

    if run.status == RunStatus::Failed && issues.is_empty() {
        issues.push(RetrospectiveIssue {
            kind: "run_error".to_owned(),
            detail: "Run ended with status 'failed' without an explicit error message".to_owned(),
            tool_name: None,
            seq: last_seq,
        });
    }

    issues.sort_by(|a, b| a.seq.cmp(&b.seq).then_with(|| a.kind.cmp(&b.kind)));

    let is_succeeded = matches!(run.status, RunStatus::Completed | RunStatus::ReadyForMerge);
    let worth_saving = !issues.is_empty();

    let best_run_summary = run
        .summary
        .as_deref()
        .map(collapse_whitespace)
        .filter(|s| !s.is_empty())
        .or_else(|| completed_summaries.last().cloned())
        .or_else(|| text_segments.last().map(|(_, t)| t.clone()));

    let title = build_title(run, &display_name, &issues, is_succeeded);
    let summary = build_summary(
        run,
        &display_name,
        &issues,
        is_succeeded,
        best_run_summary.as_deref(),
    );
    let resolution = build_resolution(
        run,
        &issues,
        &tool_calls,
        &tool_results,
        is_succeeded,
        best_run_summary.as_deref(),
    );
    let lessons = build_lessons(&issues, &tool_calls, &tool_results, is_succeeded);
    let suggested_tags = build_suggested_tags(run, &issues, is_succeeded);

    RetrospectiveProposal {
        run_id: run.id.clone(),
        display_name,
        status,
        title,
        summary,
        issues,
        resolution,
        lessons,
        suggested_tags,
        worth_saving,
    }
}

/// Formats a [`RetrospectiveProposal`] as clean Markdown suitable for Dingo project memory.
pub fn format_retrospective_memory(proposal: &RetrospectiveProposal) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# {}", proposal.title.trim());
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "- **Run:** {} (`{}`)",
        proposal.display_name, proposal.run_id
    );
    let _ = writeln!(out, "- **Status:** {}", proposal.status);
    let _ = writeln!(
        out,
        "- **Worth Saving:** {}",
        if proposal.worth_saving { "yes" } else { "no" }
    );
    let tags_line = if proposal.suggested_tags.is_empty() {
        "none".to_owned()
    } else {
        crate::role_names::display_tags(&proposal.suggested_tags)
    };
    let _ = writeln!(out, "- **Tags:** {tags_line}");

    let _ = writeln!(out);
    let _ = writeln!(out, "## Summary");
    let _ = writeln!(out, "{}", proposal.summary.trim());

    let _ = writeln!(out);
    let _ = writeln!(out, "## Issues Observed");
    if proposal.issues.is_empty() {
        let _ = writeln!(out, "- None.");
    } else {
        for issue in &proposal.issues {
            match issue.tool_name.as_deref() {
                Some(tool) if !tool.trim().is_empty() => {
                    let _ = writeln!(
                        out,
                        "- **[{}]** (`{}` @ seq {}): {}",
                        issue.kind,
                        tool,
                        issue.seq,
                        collapse_whitespace(&issue.detail)
                    );
                }
                _ => {
                    let _ = writeln!(
                        out,
                        "- **[{}]** (seq {}): {}",
                        issue.kind,
                        issue.seq,
                        collapse_whitespace(&issue.detail)
                    );
                }
            }
        }
    }

    let _ = writeln!(out);
    let _ = writeln!(out, "## Resolution");
    let _ = writeln!(out, "{}", proposal.resolution.trim());

    let _ = writeln!(out);
    let _ = writeln!(out, "## Lessons Learned");
    if proposal.lessons.is_empty() {
        let _ = writeln!(out, "- None.");
    } else {
        for lesson in &proposal.lessons {
            let _ = writeln!(out, "- {}", collapse_whitespace(lesson));
        }
    }

    out
}

fn flush_text_segment(
    active_seq: &mut Option<i64>,
    active_text: &mut String,
    segments: &mut Vec<(i64, String)>,
) {
    if let Some(seq) = active_seq.take() {
        let clean = collapse_whitespace(active_text);
        if !clean.is_empty() {
            segments.push((seq, clean));
        }
        active_text.clear();
    }
}

fn collect_repeated_tool_issues(tool_calls: &[ToolCallObs], issues: &mut Vec<RetrospectiveIssue>) {
    let mut consecutive_keys: HashSet<(String, String)> = HashSet::new();
    let mut current_streak: Option<RepeatStreak> = None;

    let finalize_streak = |streak: Option<RepeatStreak>,
                           consecutive_keys: &mut HashSet<(String, String)>,
                           issues: &mut Vec<RetrospectiveIssue>| {
        if let Some(s) = streak {
            if s.count >= CONSECUTIVE_REPEAT_THRESHOLD {
                consecutive_keys.insert((s.name.clone(), s.canonical_input));
                let hint_part = s
                    .hint
                    .as_deref()
                    .map(|h| format!(" ({h})"))
                    .unwrap_or_default();
                issues.push(RetrospectiveIssue {
                    kind: "repeated_tool_call".to_owned(),
                    detail: format!(
                        "Tool '{}'{} was called {} times consecutively with identical input",
                        s.name, hint_part, s.count
                    ),
                    tool_name: Some(s.name),
                    seq: s.first_repeat_seq,
                });
            }
        }
    };

    for call in tool_calls {
        let same_as_current = current_streak
            .as_ref()
            .is_some_and(|s| s.name == call.name && s.canonical_input == call.canonical_input);

        if same_as_current {
            if let Some(ref mut s) = current_streak {
                if s.count == 1 {
                    s.first_repeat_seq = call.seq;
                }
                s.count += 1;
            }
        } else {
            finalize_streak(current_streak.take(), &mut consecutive_keys, issues);
            current_streak = Some(RepeatStreak {
                name: call.name.clone(),
                canonical_input: call.canonical_input.clone(),
                hint: call.hint.clone(),
                first_repeat_seq: call.seq,
                count: 1,
            });
        }
    }
    finalize_streak(current_streak.take(), &mut consecutive_keys, issues);

    // Also catch non-consecutive identical calls repeated excessively across the run.
    let mut totals: BTreeMap<(String, String), (usize, i64, Option<String>)> = BTreeMap::new();
    for call in tool_calls {
        let key = (call.name.clone(), call.canonical_input.clone());
        if consecutive_keys.contains(&key) {
            continue;
        }
        let entry = totals
            .entry(key)
            .or_insert_with(|| (0, call.seq, call.hint.clone()));
        entry.0 += 1;
        if entry.0 == TOTAL_REPEAT_THRESHOLD {
            entry.1 = call.seq;
        }
    }

    for ((name, _), (count, seq, hint)) in totals {
        if count >= TOTAL_REPEAT_THRESHOLD {
            let hint_part = hint
                .as_deref()
                .map(|h| format!(" ({h})"))
                .unwrap_or_default();
            issues.push(RetrospectiveIssue {
                kind: "repeated_tool_call".to_owned(),
                detail: format!(
                    "Tool '{name}'{hint_part} was repeated {count} times with identical input"
                ),
                tool_name: Some(name),
                seq,
            });
        }
    }
}

fn build_title(
    run: &RunRecord,
    display_name: &str,
    issues: &[RetrospectiveIssue],
    is_succeeded: bool,
) -> String {
    let raw = if is_succeeded && issues.is_empty() {
        format!("Retrospective: {display_name} completed cleanly")
    } else if is_succeeded {
        let tools: BTreeSet<&str> = issues
            .iter()
            .filter_map(|i| i.tool_name.as_deref())
            .collect();
        if tools.is_empty() {
            format!(
                "Retrospective: {display_name} recovered from {} issue(s)",
                issues.len()
            )
        } else {
            let joined: Vec<&str> = tools.into_iter().take(3).collect();
            format!(
                "Retrospective: {display_name} recovered ({})",
                joined.join(", ")
            )
        }
    } else if run.status == RunStatus::Failed {
        let cause =
            primary_failure_cause(run, issues).unwrap_or_else(|| collapse_whitespace(&run.prompt));
        format!("Retrospective: {display_name} failed — {cause}")
    } else {
        format!("Retrospective: {display_name} ({})", run.status.as_str())
    };
    clip_text(&raw, MAX_TITLE_CHARS)
}

fn build_summary(
    run: &RunRecord,
    display_name: &str,
    issues: &[RetrospectiveIssue],
    is_succeeded: bool,
    best_summary: Option<&str>,
) -> String {
    let role = crate::role_display_name(&run.role_name);
    if is_succeeded && issues.is_empty() {
        let base = format!(
            "Run {display_name} ({}, {}) completed cleanly with zero errors or repeated tool calls.",
            role, run.provider
        );
        return match best_summary {
            Some(s) => clip_text(&format!("{base} Outcome: {s}"), MAX_SUMMARY_CHARS),
            None => base,
        };
    }

    if is_succeeded {
        let failure_count = issues.iter().filter(|i| i.kind == "tool_failure").count();
        let retry_count = issues
            .iter()
            .filter(|i| i.kind == "repeated_tool_call")
            .count();
        let raw = format!(
            "Run {display_name} ({}, {}) succeeded after resolving {} issue(s) ({} tool failure(s), {} retry loop(s)).",
            role,
            run.provider,
            issues.len(),
            failure_count,
            retry_count
        );
        return clip_text(&raw, MAX_SUMMARY_CHARS);
    }

    let cause =
        primary_failure_cause(run, issues).unwrap_or_else(|| "unspecified error".to_owned());
    let raw = format!(
        "Run {display_name} ({}, {}) ended with status '{}' and {} issue(s). Root cause: {cause}",
        role,
        run.provider,
        run.status.as_str(),
        issues.len()
    );
    clip_text(&raw, MAX_SUMMARY_CHARS)
}

fn build_resolution(
    run: &RunRecord,
    issues: &[RetrospectiveIssue],
    tool_calls: &[ToolCallObs],
    tool_results: &[ToolResultObs],
    is_succeeded: bool,
    best_summary: Option<&str>,
) -> String {
    if is_succeeded && issues.is_empty() {
        return best_summary
            .map(|s| clip_text(s, MAX_SUMMARY_CHARS))
            .unwrap_or_else(|| "Completed cleanly with no issues to resolve.".to_owned());
    }

    if is_succeeded {
        let first_issue_seq = issues.iter().map(|i| i.seq).min().unwrap_or(0);
        let failed_tools: BTreeSet<&str> = issues
            .iter()
            .filter(|i| i.kind == "tool_failure")
            .filter_map(|i| i.tool_name.as_deref())
            .collect();

        let recovered_tools: Vec<String> = failed_tools
            .iter()
            .filter_map(|tool| {
                tool_results
                    .iter()
                    .find(|r| r.seq > first_issue_seq && !r.is_error && r.name == *tool)
                    .map(|r| format!("{} succeeded at seq {}", r.name, r.seq))
            })
            .collect();

        let succeeding_actions: Vec<String> = tool_calls
            .iter()
            .filter(|c| c.seq > first_issue_seq)
            .filter(|c| {
                tool_results
                    .iter()
                    .any(|r| r.seq >= c.seq && !r.is_error && r.name == c.name)
            })
            .take(4)
            .map(|c| match c.hint.as_deref() {
                Some(h) => format!("{} ({h})", c.name),
                None => c.name.clone(),
            })
            .collect();

        let mut parts: Vec<String> = Vec::new();
        if !recovered_tools.is_empty() {
            parts.push(format!("Recovered after {}", recovered_tools.join("; ")));
        }
        if !succeeding_actions.is_empty() {
            parts.push(format!(
                "Subsequent successful actions: {}",
                succeeding_actions.join(" -> ")
            ));
        }
        if let Some(s) = best_summary {
            parts.push(format!("Final summary: {s}"));
        }
        if parts.is_empty() {
            parts.push("Run recovered and finished successfully.".to_owned());
        }
        return clip_text(&parts.join(". "), MAX_SUMMARY_CHARS);
    }

    let cause = primary_failure_cause(run, issues)
        .unwrap_or_else(|| format!("ended in status '{}'", run.status.as_str()));
    let mut base = if run.status == RunStatus::Failed {
        format!("Unresolved — run failed: {cause}")
    } else {
        format!("Run ended in status '{}': {cause}", run.status.as_str())
    };
    if let Some(s) = best_summary {
        if !cause.contains(s) {
            base.push_str(&format!(". Last note: {s}"));
        }
    }
    clip_text(&base, MAX_SUMMARY_CHARS)
}

fn build_lessons(
    issues: &[RetrospectiveIssue],
    tool_calls: &[ToolCallObs],
    tool_results: &[ToolResultObs],
    is_succeeded: bool,
) -> Vec<String> {
    if issues.is_empty() {
        return Vec::new();
    }

    let mut lessons: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut push_lesson = |lesson: String| {
        let clean = collapse_whitespace(&lesson);
        if !clean.is_empty() && seen.insert(clean.clone()) {
            lessons.push(clean);
        }
    };

    for issue in issues {
        match issue.kind.as_str() {
            "tool_failure" => {
                let tool = issue.tool_name.as_deref().unwrap_or("tool");
                let snippet = clip_text(&issue.detail, 110);
                if is_succeeded {
                    let later_edit = tool_calls
                        .iter()
                        .find(|c| {
                            c.seq > issue.seq
                                && matches!(c.name.as_str(), "edit" | "write" | "patch")
                        })
                        .and_then(|c| c.hint.clone());
                    let later_ok = tool_results
                        .iter()
                        .any(|r| r.seq > issue.seq && !r.is_error && r.name == tool);
                    match (later_edit, later_ok) {
                        (Some(target), true) => push_lesson(format!(
                            "When '{tool}' fails ({snippet}), updating {target} allowed '{tool}' to succeed on re-run."
                        )),
                        (_, true) => push_lesson(format!(
                            "'{tool}' failed ({snippet}) before succeeding on a subsequent attempt; verify preconditions first."
                        )),
                        _ => push_lesson(format!(
                            "Handle '{tool}' failure early: {snippet}."
                        )),
                    }
                } else {
                    push_lesson(format!(
                        "Address '{tool}' failure before retrying: {snippet}."
                    ));
                }
            }
            "repeated_tool_call" => {
                let tool = issue.tool_name.as_deref().unwrap_or("tool");
                push_lesson(format!(
                    "Avoid repeating identical '{tool}' calls; inspect output or adjust inputs after the first failure."
                ));
            }
            "agent_failed" | "run_error" => {
                let snippet = clip_text(&issue.detail, 120);
                push_lesson(format!("Prevent run failure cause: {snippet}."));
            }
            _ => {
                push_lesson(clip_text(&issue.detail, 120));
            }
        }
    }

    lessons
}

fn build_suggested_tags(
    run: &RunRecord,
    issues: &[RetrospectiveIssue],
    is_succeeded: bool,
) -> Vec<String> {
    let mut tags: BTreeSet<String> = BTreeSet::new();
    tags.insert("retrospective".to_owned());
    tags.insert(format!("status:{}", run.status.as_str()));

    let role = run.role_name.trim().to_ascii_lowercase();
    if !role.is_empty() {
        tags.insert(format!("role:{role}"));
    }
    tags.insert(format!("provider:{}", run.provider.name()));

    if is_succeeded && !issues.is_empty() {
        tags.insert("recovered".to_owned());
    }

    for issue in issues {
        if let Some(ref tool) = issue.tool_name {
            let clean = tool.trim().to_ascii_lowercase();
            if !clean.is_empty() {
                tags.insert(format!("tool:{clean}"));
            }
        }
        if issue.kind == "repeated_tool_call" {
            tags.insert("retry-loop".to_owned());
        }
    }

    tags.into_iter().collect()
}

fn primary_failure_cause(run: &RunRecord, issues: &[RetrospectiveIssue]) -> Option<String> {
    if let Some(err) = run
        .error
        .as_deref()
        .map(collapse_whitespace)
        .filter(|s| !s.is_empty())
    {
        return Some(clip_text(&err, 160));
    }
    issues
        .iter()
        .find(|i| matches!(i.kind.as_str(), "run_error" | "agent_failed"))
        .or_else(|| issues.iter().find(|i| i.kind == "tool_failure"))
        .or_else(|| issues.first())
        .map(|i| clip_text(&i.detail, 160))
}

fn summarize_tool_input(input: &Value) -> Option<String> {
    const PRIORITY_KEYS: &[&str] = &[
        "file_path",
        "path",
        "command",
        "cmd",
        "query",
        "pattern",
        "url",
        "target",
    ];
    if let Some(obj) = input.as_object() {
        for key in PRIORITY_KEYS {
            if let Some(val) = obj.get(*key).and_then(Value::as_str) {
                let clean = collapse_whitespace(val);
                if !clean.is_empty() {
                    return Some(clip_text(&clean, MAX_HINT_CHARS));
                }
            }
        }
        if obj.is_empty() {
            return None;
        }
        let serialized = input.to_string();
        return Some(clip_text(&serialized, MAX_HINT_CHARS));
    }
    if let Some(s) = input.as_str() {
        let clean = collapse_whitespace(s);
        if !clean.is_empty() {
            return Some(clip_text(&clean, MAX_HINT_CHARS));
        }
    }
    None
}

fn collapse_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clip_text(s: &str, max_chars: usize) -> String {
    let clean = collapse_whitespace(s);
    if max_chars == 0 {
        return String::new();
    }
    if clean.chars().count() <= max_chars {
        return clean;
    }
    let truncated = crate::output_spill::first_chars(&clean, max_chars - 1);
    format!("{truncated}…")
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use serde_json::json;

    use super::*;
    use crate::adapter::ProviderId;
    use crate::workspace::MergePolicy;

    fn sample_run(
        id: &str,
        status: RunStatus,
        summary: Option<&str>,
        error: Option<&str>,
    ) -> RunRecord {
        RunRecord {
            routing: None,
            bot_id: None,
            bot_revision_id: None,
            project_id: None,
            trigger: None,
            id: id.to_owned(),
            parent_run_id: None,
            role_name: "hunter".to_owned(),
            project_root: PathBuf::from("/tmp/dingo-repo"),
            prompt: "Implement retrospective analyzer".to_owned(),
            provider: ProviderId::CLAUDE,
            watchdog: None,
            status,
            merge_policy: MergePolicy::ManualApproval,
            input_tokens: 1200,
            output_tokens: 340,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            session_id: None,
            compacted_context: None,
            context_used: None,
            end: None,
            waits_until_ms: None,
            created_at_ms: 1_000,
            updated_at_ms: 5_000,
            summary: summary.map(str::to_owned),
            error: error.map(str::to_owned),
            worktree_path: None,
            branch_name: Some("dingo/retro".to_owned()),
            base_branch: Some("main".to_owned()),
            name: Some("Orion".to_owned()),
        }
    }

    fn ev(seq: i64, event: AgentEvent) -> StoredEvent {
        StoredEvent {
            seq,
            role: "hunter".to_owned(),
            event,
            created_at_ms: 1_000 + seq * 100,
        }
    }

    #[test]
    fn clean_succeeded_run_marks_not_worth_saving() {
        let run = sample_run(
            "run-clean-1",
            RunStatus::Completed,
            Some("Added module and all unit tests passed."),
            None,
        );
        let events = vec![
            ev(
                1,
                AgentEvent::ToolCall {
                    name: "read".to_owned(),
                    input: json!({"file_path": "src/lib.rs"}),
                },
            ),
            ev(
                2,
                AgentEvent::ToolResult {
                    name: "read".to_owned(),
                    output: "pub mod store;".to_owned(),
                    is_error: false,
                },
            ),
            ev(
                3,
                AgentEvent::ToolCall {
                    name: "bash".to_owned(),
                    input: json!({"command": "cargo test"}),
                },
            ),
            ev(
                4,
                AgentEvent::ToolResult {
                    name: "bash".to_owned(),
                    output: "test result: ok. 12 passed".to_owned(),
                    is_error: false,
                },
            ),
            ev(
                5,
                AgentEvent::Completed {
                    summary: Some("Added module and all unit tests passed.".to_owned()),
                },
            ),
        ];

        let proposal = generate_retrospective(&run, &events);
        assert_eq!(proposal.run_id, "run-clean-1");
        assert_eq!(proposal.display_name, "Orion");
        assert_eq!(proposal.status, "completed");
        assert!(!proposal.worth_saving);
        assert!(proposal.issues.is_empty());
        assert!(proposal.lessons.is_empty());
        assert!(proposal.summary.contains("completed cleanly"));
        assert!(proposal
            .resolution
            .contains("Added module and all unit tests passed."));
        assert!(proposal
            .suggested_tags
            .contains(&"retrospective".to_owned()));
        assert!(!proposal.suggested_tags.contains(&"recovered".to_owned()));
    }

    #[test]
    fn failed_run_extracts_root_cause_and_tool_failures() {
        let run = sample_run(
            "run-fail-99",
            RunStatus::Failed,
            None,
            Some("cargo test exited with code 101"),
        );
        let events = vec![
            ev(
                1,
                AgentEvent::ToolCall {
                    name: "bash".to_owned(),
                    input: json!({"command": "cargo test"}),
                },
            ),
            ev(
                2,
                AgentEvent::ToolResult {
                    name: "bash".to_owned(),
                    output: "error[E0425]: cannot find value `missing_var`".to_owned(),
                    is_error: true,
                },
            ),
            ev(
                3,
                AgentEvent::Failed {
                    message: "Aborted after unrecoverable compile error".to_owned(),
                },
            ),
        ];

        let proposal = generate_retrospective(&run, &events);
        assert!(proposal.worth_saving);
        assert_eq!(proposal.status, "failed");
        assert_eq!(proposal.issues.len(), 3);

        assert_eq!(proposal.issues[0].kind, "tool_failure");
        assert_eq!(proposal.issues[0].tool_name.as_deref(), Some("bash"));
        assert_eq!(proposal.issues[0].seq, 2);
        assert!(proposal.issues[0].detail.contains("cannot find value"));

        assert_eq!(proposal.issues[1].kind, "agent_failed");
        assert_eq!(proposal.issues[1].seq, 3);

        assert_eq!(proposal.issues[2].kind, "run_error");
        assert!(proposal.issues[2]
            .detail
            .contains("cargo test exited with code 101"));

        assert!(proposal.resolution.contains("Unresolved"));
        assert!(proposal
            .resolution
            .contains("cargo test exited with code 101"));
        assert!(!proposal.lessons.is_empty());
        assert!(proposal
            .suggested_tags
            .contains(&"status:failed".to_owned()));
        assert!(proposal.suggested_tags.contains(&"tool:bash".to_owned()));
    }

    #[test]
    fn recovered_run_captures_tool_error_and_resolution_path() {
        let run = sample_run(
            "run-rec-42",
            RunStatus::Completed,
            Some("Fixed missing import and tests passed."),
            None,
        );
        let events = vec![
            ev(
                1,
                AgentEvent::ToolCall {
                    name: "bash".to_owned(),
                    input: json!({"command": "cargo test"}),
                },
            ),
            ev(
                2,
                AgentEvent::ToolResult {
                    name: "bash".to_owned(),
                    output: "error[E0432]: unresolved import `crate::store::RunStatus`".to_owned(),
                    is_error: true,
                },
            ),
            ev(
                3,
                AgentEvent::ToolCall {
                    name: "edit".to_owned(),
                    input: json!({"file_path": "crates/dingo-core/src/retrospective.rs"}),
                },
            ),
            ev(
                4,
                AgentEvent::ToolResult {
                    name: "edit".to_owned(),
                    output: "updated file".to_owned(),
                    is_error: false,
                },
            ),
            ev(
                5,
                AgentEvent::ToolCall {
                    name: "bash".to_owned(),
                    input: json!({"command": "cargo test"}),
                },
            ),
            ev(
                6,
                AgentEvent::ToolResult {
                    name: "bash".to_owned(),
                    output: "test result: ok. 4 passed".to_owned(),
                    is_error: false,
                },
            ),
        ];

        let proposal = generate_retrospective(&run, &events);
        assert!(proposal.worth_saving);
        assert_eq!(proposal.issues.len(), 1);
        assert_eq!(proposal.issues[0].kind, "tool_failure");
        assert_eq!(proposal.issues[0].tool_name.as_deref(), Some("bash"));
        assert!(proposal.resolution.contains("bash succeeded at seq 6"));
        assert!(proposal
            .resolution
            .contains("Fixed missing import and tests passed."));
        assert!(proposal
            .lessons
            .iter()
            .any(|l| l.contains("crates/dingo-core/src/retrospective.rs") && l.contains("bash")));
        assert!(proposal.suggested_tags.contains(&"recovered".to_owned()));
        assert!(proposal.suggested_tags.contains(&"tool:bash".to_owned()));
    }

    #[test]
    fn detects_repeated_identical_tool_calls() {
        let run = sample_run(
            "run-retry-7",
            RunStatus::Completed,
            Some("Eventually fetched endpoint."),
            None,
        );
        let events = vec![
            ev(
                1,
                AgentEvent::ToolCall {
                    name: "fetch".to_owned(),
                    input: json!({"url": "https://example.test/api"}),
                },
            ),
            ev(
                2,
                AgentEvent::ToolCall {
                    name: "fetch".to_owned(),
                    input: json!({"url": "https://example.test/api"}),
                },
            ),
            ev(
                3,
                AgentEvent::ToolCall {
                    name: "fetch".to_owned(),
                    input: json!({"url": "https://example.test/api"}),
                },
            ),
            ev(
                4,
                AgentEvent::ToolResult {
                    name: "fetch".to_owned(),
                    output: "200 OK".to_owned(),
                    is_error: false,
                },
            ),
        ];

        let proposal = generate_retrospective(&run, &events);
        assert!(proposal.worth_saving);
        assert_eq!(proposal.issues.len(), 1);
        assert_eq!(proposal.issues[0].kind, "repeated_tool_call");
        assert_eq!(proposal.issues[0].tool_name.as_deref(), Some("fetch"));
        assert_eq!(proposal.issues[0].seq, 2);
        assert!(proposal.issues[0].detail.contains("3 times consecutively"));
        assert!(proposal.suggested_tags.contains(&"retry-loop".to_owned()));
    }

    #[test]
    fn formats_proposal_as_clean_project_memory_markdown() {
        let run = sample_run(
            "run-md-12345678",
            RunStatus::Failed,
            None,
            Some("Timeout waiting for subprocess"),
        );
        let events = vec![
            ev(
                1,
                AgentEvent::ToolCall {
                    name: "bash".to_owned(),
                    input: json!({"command": "cargo test --all"}),
                },
            ),
            ev(
                2,
                AgentEvent::ToolResult {
                    name: "bash".to_owned(),
                    output: "timed out after 60s\npartial output".to_owned(),
                    is_error: true,
                },
            ),
        ];

        let proposal = generate_retrospective(&run, &events);
        let md = format_retrospective_memory(&proposal);

        assert!(md.starts_with("# Retrospective: Orion failed"));
        assert!(md.contains("- **Run:** Orion (`run-md-12345678`)"));
        assert!(md.contains("- **Status:** failed"));
        assert!(md.contains("- **Worth Saving:** yes"));
        assert!(md.contains("## Summary"));
        assert!(md.contains("## Issues Observed"));
        assert!(
            md.contains("**[tool_failure]** (`bash` @ seq 2): timed out after 60s partial output")
        );
        assert!(md.contains("**[run_error]** (seq 2): Timeout waiting for subprocess"));
        assert!(md.contains("## Resolution"));
        assert!(md.contains("## Lessons Learned"));
    }

    #[test]
    fn handles_failed_run_without_error_field_or_events_and_utf8_clipping() {
        let mut run = sample_run("abcdef123456", RunStatus::Failed, None, None);
        run.name = None;
        run.prompt = "Çok uzun bir Türkçe görev açıklaması ".repeat(10);

        let proposal = generate_retrospective(&run, &[]);
        assert_eq!(proposal.display_name, "abcdef12");
        assert!(proposal.worth_saving);
        assert_eq!(proposal.issues.len(), 1);
        assert_eq!(proposal.issues[0].kind, "run_error");
        assert!(proposal.title.chars().count() <= MAX_TITLE_CHARS);
        assert!(proposal.summary.chars().count() <= MAX_SUMMARY_CHARS);
    }

    #[test]
    fn deduplicates_identical_run_error_and_failed_event_and_handles_unsorted_events() {
        let run = sample_run(
            "run-dedup-1",
            RunStatus::Failed,
            None,
            Some("Connection reset by peer"),
        );
        let events = vec![
            ev(
                4,
                AgentEvent::Failed {
                    message: "  Connection   reset by peer ".to_owned(),
                },
            ),
            ev(
                2,
                AgentEvent::ToolResult {
                    name: "fetch".to_owned(),
                    output: String::new(),
                    is_error: true,
                },
            ),
            ev(
                1,
                AgentEvent::ToolCall {
                    name: "fetch".to_owned(),
                    input: json!({"url": "https://example.test"}),
                },
            ),
        ];

        let proposal = generate_retrospective(&run, &events);
        assert!(proposal.worth_saving);
        assert_eq!(proposal.issues.len(), 2);
        assert_eq!(proposal.issues[0].seq, 2);
        assert_eq!(proposal.issues[0].kind, "tool_failure");
        assert!(proposal.issues[0].detail.contains("empty output"));
        assert_eq!(proposal.issues[1].seq, 4);
        assert_eq!(proposal.issues[1].kind, "agent_failed");
    }

    #[test]
    fn detects_non_consecutive_repeated_tool_calls_and_clean_markdown() {
        let run = sample_run(
            "run-interleaved-3",
            RunStatus::Completed,
            Some("Done"),
            None,
        );
        let events = vec![
            ev(
                1,
                AgentEvent::ToolCall {
                    name: "read".to_owned(),
                    input: json!({"file_path": "src/a.rs"}),
                },
            ),
            ev(
                2,
                AgentEvent::ToolCall {
                    name: "bash".to_owned(),
                    input: json!({"command": "cargo check"}),
                },
            ),
            ev(
                3,
                AgentEvent::ToolCall {
                    name: "read".to_owned(),
                    input: json!({"file_path": "src/a.rs"}),
                },
            ),
            ev(
                4,
                AgentEvent::ToolCall {
                    name: "bash".to_owned(),
                    input: json!({"command": "cargo test"}),
                },
            ),
            ev(
                5,
                AgentEvent::ToolCall {
                    name: "read".to_owned(),
                    input: json!({"file_path": "src/a.rs"}),
                },
            ),
        ];

        let proposal = generate_retrospective(&run, &events);
        assert!(proposal.worth_saving);
        assert_eq!(proposal.issues.len(), 1);
        assert_eq!(proposal.issues[0].kind, "repeated_tool_call");
        assert_eq!(proposal.issues[0].seq, 5);
        assert!(proposal.issues[0].detail.contains("repeated 3 times"));

        let clean_run = sample_run(
            "run-clean-md",
            RunStatus::Completed,
            Some("All green"),
            None,
        );
        let clean_proposal = generate_retrospective(&clean_run, &[]);
        let md = format_retrospective_memory(&clean_proposal);
        assert!(md.contains("- **Worth Saving:** no"));
        assert!(md.contains("## Issues Observed\n- None."));
        assert!(md.contains("## Lessons Learned\n- None."));
    }

    #[test]
    fn user_cancellation_is_not_saved_as_auto_lesson() {
        let run = sample_run(
            "run-user-cancel",
            RunStatus::Cancelled,
            None,
            Some("cancelled by user"),
        );
        let proposal = generate_retrospective(&run, &[]);
        assert!(!proposal.worth_saving);
        assert!(proposal.issues.is_empty());
        assert!(proposal.lessons.is_empty());
    }

    #[test]
    fn retrospective_never_quotes_thinking() {
        let run = sample_run("run-think", RunStatus::Failed, None, Some("exit 101"));
        let thinking = AgentEvent::Thinking {
            text: "private reasoning".to_owned(),
        };
        let proposal = generate_retrospective(&run, &[ev(1, thinking)]);
        assert!(proposal.worth_saving);
        let markdown = format_retrospective_memory(&proposal);
        assert!(!markdown.contains("private reasoning"), "{markdown}");
    }

    /// The page turns pseudonyms back after this, and `Kişi_01` is somebody else.
    #[test]
    fn a_shortened_text_has_no_part_of_a_pseudonym() {
        for before in 100..340 {
            let error = format!("{} Kişi_0147 {}", "x".repeat(before), "y ".repeat(300));
            let run = sample_run("run-cut", RunStatus::Failed, None, Some(&error));
            let markdown = format_retrospective_memory(&generate_retrospective(&run, &[]));
            for (at, _) in markdown.match_indices("Kişi_") {
                let number = &markdown[at + "Kişi_".len()..];
                let is_whole = number.starts_with("0147");
                assert!(is_whole || number.starts_with('…'), "{before}: {markdown}");
            }
        }
    }
}
