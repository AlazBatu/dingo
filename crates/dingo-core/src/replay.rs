//! Session replay and timeline export (Markdown & JSON) from persisted SQLite runs.

use std::fmt::Write as _;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::adapter::AgentEvent;
use crate::permissions::summarize_tool_call;
use crate::private_view::{Shown, View};
use crate::private_workspace::PrivateWorkspaces;
use crate::store::{RunRecord, SqliteStore, StoredEvent};
use crate::workspace::VerificationResult;

/// One timestamped step in a replayed run timeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayEntry {
    pub seq: i64,
    pub timestamp_ms: i64,
    pub elapsed_ms: i64,
    pub role: String,
    pub event_type: String,
    pub summary: String,
}

/// Complete replay timeline for a single persisted run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayTimeline {
    pub run_id: String,
    pub callsign: String,
    pub role_name: String,
    pub provider: String,
    pub status: String,
    pub project_root: String,
    pub prompt: String,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub duration_ms: i64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub entries: Vec<ReplayEntry>,
    pub verifications: Vec<VerificationResult>,
    pub summary: Option<String>,
    pub error: Option<String>,
}

fn clip_one_line(text: &str, max_chars: usize) -> String {
    let single: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if single.chars().count() <= max_chars {
        single
    } else {
        let head = crate::output_spill::first_chars(&single, max_chars.saturating_sub(1));
        format!("{head}…")
    }
}

fn summarize_event(event: &AgentEvent) -> String {
    match event {
        AgentEvent::Started {
            cli,
            model,
            session_id,
        } => {
            let m = model.as_deref().unwrap_or("default");
            let sid = session_id.as_deref().unwrap_or("-");
            format!("started cli={cli} model={m} session={sid}")
        }
        AgentEvent::TextDelta { text } | AgentEvent::Thinking { text } => clip_one_line(text, 160),
        AgentEvent::ToolCall { name, input } => {
            format!("call {}", summarize_tool_call(name, input))
        }
        AgentEvent::ToolResult {
            name,
            output,
            is_error,
        } => {
            let tag = if *is_error { "error" } else { "ok" };
            let snippet = clip_one_line(output, 120);
            if snippet.is_empty() {
                format!("result {name} [{tag}]")
            } else {
                format!("result {name} [{tag}]: {snippet}")
            }
        }
        AgentEvent::Usage {
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens,
            ..
        } => format!(
            "usage in={input_tokens} out={output_tokens} cache_r={cache_read_tokens} cache_w={cache_write_tokens}"
        ),
        AgentEvent::Completed { summary } => summary
            .as_deref()
            .map(|s| format!("completed: {}", clip_one_line(s, 140)))
            .unwrap_or_else(|| "completed".to_owned()),
        AgentEvent::Failed { message } => format!("failed: {}", clip_one_line(message, 160)),
        AgentEvent::Notice { text, .. } => format!("notice: {}", clip_one_line(text, 160)),
        AgentEvent::Unknown => "unknown event (newer schema)".to_owned(),
    }
}

/// Builds a [`ReplayTimeline`] for `run_id_or_prefix` (coalescing consecutive `TextDelta` chunks).
/// It is the one to export: a private session keeps its pseudonyms.
pub fn build_replay_timeline(
    store: &SqliteStore,
    run_id_or_prefix: &str,
) -> Result<ReplayTimeline, String> {
    let (run, events, verifications) = read_run(store, run_id_or_prefix)?;
    Ok(timeline_of(run, events, verifications))
}

/// The same for the eyes of the user, with the real names of a private session.
pub fn replay_on_screen(
    store: &SqliteStore,
    data_dir: &Path,
    run_id_or_prefix: &str,
) -> Result<Shown<ReplayTimeline>, String> {
    let recorded = read_run(store, run_id_or_prefix)?;
    let view = View::of(data_dir, &recorded.0.project_root);
    Ok(shown_timeline(&view, recorded))
}

/// The timeline to export when the user has asked for the real names in the file. An error when
/// the names of a private session cannot be shown, and always for an agent.
pub fn replay_with_real_names(
    store: &SqliteStore,
    data_dir: &Path,
    run_id_or_prefix: &str,
) -> Result<Shown<ReplayTimeline>, String> {
    let recorded = read_run(store, run_id_or_prefix)?;
    let view = view_with_names(data_dir, &recorded.0)?;
    Ok(shown_timeline(&view, recorded))
}

/// A screen shows the pseudonyms when it cannot have the names. Whoever asks for a file with the
/// names must hear of that instead.
fn view_with_names(data_dir: &Path, run: &RunRecord) -> Result<View, String> {
    let failed =
        |why: &str| format!("Nothing was exported, since the real names stay hidden. {why}");
    // A view takes a folder that it cannot place for an ordinary one.
    let session = PrivateWorkspaces::new(data_dir).session_at(&run.project_root);
    session.map_err(|err| failed(&err.to_string()))?;
    let view = View::of(data_dir, &run.project_root);
    match view.names_are_hidden() {
        Some(why) => Err(failed(why)),
        None => Ok(view),
    }
}

type Recorded = (RunRecord, Vec<StoredEvent>, Vec<VerificationResult>);

fn shown_timeline(view: &View, (run, events, verifications): Recorded) -> Shown<ReplayTimeline> {
    // Before the timeline shortens a text, since half a pseudonym can be another one.
    let events = view.events(events, false, |_| true).into_iter();
    Shown::from_parts(view.all(run), events, view.all(verifications), timeline_of)
}

fn read_run(store: &SqliteStore, run_id_or_prefix: &str) -> Result<Recorded, String> {
    let run = store
        .find_run_by_prefix(run_id_or_prefix)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("run '{run_id_or_prefix}' not found"))?;
    let events = store.list_events(&run.id).map_err(|e| e.to_string())?;
    let verifications = store
        .list_verifications(&run.id)
        .map_err(|e| e.to_string())?;
    Ok((run, events, verifications))
}

fn timeline_of(
    run: RunRecord,
    events: Vec<StoredEvent>,
    verifications: Vec<VerificationResult>,
) -> ReplayTimeline {
    let mut entries: Vec<ReplayEntry> = Vec::new();
    let mut pending_text: Option<(i64, i64, String, String)> = None;

    let flush_text = |pending: &mut Option<(i64, i64, String, String)>,
                      out: &mut Vec<ReplayEntry>,
                      start_ms: i64| {
        if let Some((seq, ts, role, text)) = pending.take() {
            let summary = clip_one_line(&text, 220);
            if !summary.is_empty() {
                out.push(ReplayEntry {
                    seq,
                    timestamp_ms: ts,
                    elapsed_ms: ts.saturating_sub(start_ms),
                    role,
                    event_type: "text".to_owned(),
                    summary,
                });
            }
        }
    };

    for stored in &events {
        if let AgentEvent::TextDelta { ref text } = stored.event {
            match pending_text {
                Some((_, _, ref prev_role, ref mut buf)) if prev_role == &stored.role => {
                    buf.push_str(text);
                }
                _ => {
                    flush_text(&mut pending_text, &mut entries, run.created_at_ms);
                    pending_text = Some((
                        stored.seq,
                        stored.created_at_ms,
                        stored.role.clone(),
                        text.clone(),
                    ));
                }
            }
            continue;
        }
        flush_text(&mut pending_text, &mut entries, run.created_at_ms);
        entries.push(ReplayEntry {
            seq: stored.seq,
            timestamp_ms: stored.created_at_ms,
            elapsed_ms: stored.created_at_ms.saturating_sub(run.created_at_ms),
            role: stored.role.clone(),
            event_type: stored.event.event_type().to_owned(),
            summary: summarize_event(&stored.event),
        });
    }
    flush_text(&mut pending_text, &mut entries, run.created_at_ms);

    ReplayTimeline {
        callsign: run.display_name(),
        run_id: run.id,
        role_name: run.role_name,
        provider: run.provider.to_string(),
        status: run.status.as_str().to_owned(),
        project_root: run.project_root.display().to_string(),
        prompt: run.prompt,
        duration_ms: run.updated_at_ms.saturating_sub(run.created_at_ms),
        created_at_ms: run.created_at_ms,
        updated_at_ms: run.updated_at_ms,
        input_tokens: run.input_tokens,
        output_tokens: run.output_tokens,
        cache_read_tokens: run.cache_read_tokens,
        cache_write_tokens: run.cache_write_tokens,
        entries,
        verifications,
        summary: run.summary,
        error: run.error,
    }
}

fn format_elapsed(ms: i64) -> String {
    let secs = (ms.max(0)) as f64 / 1000.0;
    format!("+{secs:>6.1}s")
}

/// Formats a [`ReplayTimeline`] as a human-readable terminal transcript.
pub fn format_replay_terminal(t: &ReplayTimeline) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Replay: {} ({}) [{} · {} · {}]",
        t.callsign,
        &t.run_id[..t.run_id.len().min(8)],
        crate::role_display_name(&t.role_name),
        t.provider,
        t.status
    );
    let _ = writeln!(
        out,
        "Duration: {:.1}s | Tokens: in={} out={} cache_r={} cache_w={}",
        (t.duration_ms.max(0)) as f64 / 1000.0,
        t.input_tokens,
        t.output_tokens,
        t.cache_read_tokens,
        t.cache_write_tokens
    );
    let _ = writeln!(out, "Prompt: {}\n", clip_one_line(&t.prompt, 140));
    for e in &t.entries {
        let _ = writeln!(
            out,
            "{} {:<12} {:<11} {}",
            format_elapsed(e.elapsed_ms),
            crate::role_display_name(&e.role),
            e.event_type,
            e.summary
        );
    }
    if !t.verifications.is_empty() {
        let _ = writeln!(out, "\nVerifications:");
        for v in &t.verifications {
            let _ = writeln!(out, "  [{}] {} ({})", v.label(), v.command, v.detail());
        }
    }
    if let Some(ref err) = t.error {
        let _ = writeln!(out, "\nError: {err}");
    }
    out
}

/// Formats a [`ReplayTimeline`] as a standalone Markdown report suitable for export.
pub fn format_replay_markdown(t: &ReplayTimeline) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# Session Replay: {} (`{}`)\n", t.callsign, t.run_id);
    let _ = writeln!(
        out,
        "- **Role / Backend:** `{}` / `{}`",
        crate::role_display_name(&t.role_name),
        t.provider
    );
    let _ = writeln!(out, "- **Status:** `{}`", t.status);
    let _ = writeln!(out, "- **Project:** `{}`", t.project_root);
    let _ = writeln!(
        out,
        "- **Duration:** {:.1}s",
        (t.duration_ms.max(0)) as f64 / 1000.0
    );
    let _ = writeln!(
        out,
        "- **Tokens:** in=`{}` out=`{}` cache_read=`{}` cache_write=`{}`\n",
        t.input_tokens, t.output_tokens, t.cache_read_tokens, t.cache_write_tokens
    );
    let _ = writeln!(out, "## Prompt\n\n{}\n", t.prompt);
    let _ = writeln!(out, "## Timeline\n");
    let _ = writeln!(out, "| Elapsed | Role | Event | Summary |");
    let _ = writeln!(out, "|---|---|---|---|");
    for e in &t.entries {
        let escaped = e.summary.replace('|', "\\|");
        let _ = writeln!(
            out,
            "| `{}` | `{}` | `{}` | {} |",
            format_elapsed(e.elapsed_ms).trim(),
            crate::role_display_name(&e.role),
            e.event_type,
            escaped
        );
    }
    if !t.verifications.is_empty() {
        let _ = writeln!(out, "\n## Verifications\n");
        for v in &t.verifications {
            let mark = if v.passed { "x" } else { " " };
            let _ = writeln!(out, "- [{mark}] `{}` ({})", v.command, v.detail());
        }
    }
    if let Some(ref summary) = t.summary {
        let _ = writeln!(out, "\n## Summary\n\n{summary}");
    }
    if let Some(ref err) = t.error {
        let _ = writeln!(out, "\n## Error\n\n{err}");
    }
    out
}

/// Single turn in a ShareGPT-format fine-tuning / eval trajectory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareGptTurn {
    pub from: String,
    pub value: String,
}

/// ShareGPT-compatible trajectory exported from a persisted Dingo run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareGptTrajectory {
    pub id: String,
    pub callsign: String,
    pub role: String,
    pub provider: String,
    pub status: String,
    pub conversations: Vec<ShareGptTurn>,
}

/// Builds a ShareGPT trajectory (`human`, `gpt`, `function_call`, `observation`) from a persisted run.
/// A private session keeps its pseudonyms.
pub fn build_sharegpt_trajectory(
    store: &SqliteStore,
    run_id_or_prefix: &str,
) -> Result<ShareGptTrajectory, String> {
    let (run, events, _) = read_run(store, run_id_or_prefix)?;
    Ok(trajectory_of(run, events))
}

/// The same with the real names, under the conditions of [`replay_with_real_names`].
pub fn sharegpt_with_real_names(
    store: &SqliteStore,
    data_dir: &Path,
    run_id_or_prefix: &str,
) -> Result<Shown<ShareGptTrajectory>, String> {
    let (run, events, _) = read_run(store, run_id_or_prefix)?;
    let view = view_with_names(data_dir, &run)?;
    let events = view.events(events, false, |_| true).into_iter();
    let make = |run, events, ()| trajectory_of(run, events);
    Ok(Shown::from_parts(view.all(run), events, view.all(()), make))
}

fn trajectory_of(run: RunRecord, events: Vec<StoredEvent>) -> ShareGptTrajectory {
    let mut conversations: Vec<ShareGptTurn> = Vec::new();
    let initial_prompt = run.prompt.trim();
    if !initial_prompt.is_empty() {
        conversations.push(ShareGptTurn {
            from: "human".to_owned(),
            value: initial_prompt.to_owned(),
        });
    }

    let mut pending_gpt = String::new();
    let flush_gpt = |buf: &mut String, out: &mut Vec<ShareGptTurn>| {
        let trimmed = buf.trim();
        if !trimmed.is_empty() {
            out.push(ShareGptTurn {
                from: "gpt".to_owned(),
                value: trimmed.to_owned(),
            });
        }
        buf.clear();
    };

    for ev in &events {
        if ev.role == "user" {
            flush_gpt(&mut pending_gpt, &mut conversations);
            if let AgentEvent::TextDelta { text } = &ev.event {
                let t = text.trim();
                if !t.is_empty() {
                    conversations.push(ShareGptTurn {
                        from: "human".to_owned(),
                        value: t.to_owned(),
                    });
                }
            }
            continue;
        }
        match &ev.event {
            AgentEvent::TextDelta { text } => {
                pending_gpt.push_str(text);
            }
            AgentEvent::ToolCall { name, input } => {
                flush_gpt(&mut pending_gpt, &mut conversations);
                let payload = serde_json::json!({
                    "name": name,
                    "arguments": input,
                });
                conversations.push(ShareGptTurn {
                    from: "function_call".to_owned(),
                    value: payload.to_string(),
                });
            }
            AgentEvent::ToolResult {
                name,
                output,
                is_error,
            } => {
                flush_gpt(&mut pending_gpt, &mut conversations);
                let payload = serde_json::json!({
                    "name": name,
                    "is_error": is_error,
                    "output": output,
                });
                conversations.push(ShareGptTurn {
                    from: "observation".to_owned(),
                    value: payload.to_string(),
                });
            }
            AgentEvent::Completed { summary } => {
                flush_gpt(&mut pending_gpt, &mut conversations);
                if let Some(s) = summary.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    let duplicate_last = conversations
                        .last()
                        .is_some_and(|t| t.from == "gpt" && t.value == s);
                    if !duplicate_last {
                        conversations.push(ShareGptTurn {
                            from: "gpt".to_owned(),
                            value: s.to_owned(),
                        });
                    }
                }
            }
            _ => {}
        }
    }
    flush_gpt(&mut pending_gpt, &mut conversations);

    ShareGptTrajectory {
        id: run.id.clone(),
        callsign: run.display_name(),
        role: run.role_name,
        provider: run.provider.to_string(),
        status: run.status.as_str().to_owned(),
        conversations,
    }
}

/// Formats a [`ShareGptTrajectory`] as a single-line JSONL record.
pub fn format_sharegpt_jsonl(trajectory: &ShareGptTrajectory) -> Result<String, String> {
    serde_json::to_string(trajectory).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::ProviderId;
    use crate::engine::RunStatus;
    use crate::store::RunRecord;
    use crate::workspace::MergePolicy;
    use std::path::PathBuf;

    #[test]
    fn builds_and_formats_replay_timeline_markdown_and_terminal() {
        let store = SqliteStore::open_in_memory().unwrap();
        let run = RunRecord {
            routing: None,
            bot_id: None,
            bot_revision_id: None,
            project_id: None,
            trigger: None,
            id: "replay-run-1234".to_owned(),
            parent_run_id: None,
            role_name: "alpha".to_owned(),
            project_root: PathBuf::from("/tmp/repo"),
            prompt: "Add doctor command".to_owned(),
            provider: ProviderId::CLAUDE,
            watchdog: None,
            status: RunStatus::Completed,
            merge_policy: MergePolicy::ManualApproval,
            input_tokens: 1000,
            output_tokens: 250,
            cache_read_tokens: 500,
            cache_write_tokens: 0,
            session_id: None,
            compacted_context: None,
            context_used: None,
            end: None,
            waits_until_ms: None,
            created_at_ms: 10_000,
            updated_at_ms: 14_500,
            summary: Some("Done".to_owned()),
            error: None,
            worktree_path: None,
            branch_name: None,
            base_branch: None,
            name: Some("Orion".to_owned()),
        };
        store.insert_run(&run).unwrap();
        store
            .append_event(
                &run.id,
                0,
                "alpha",
                &AgentEvent::TextDelta {
                    text: "Hello ".to_owned(),
                },
            )
            .unwrap();
        store
            .append_event(
                &run.id,
                1,
                "alpha",
                &AgentEvent::TextDelta {
                    text: "world!".to_owned(),
                },
            )
            .unwrap();
        store
            .append_event(
                &run.id,
                2,
                "alpha",
                &AgentEvent::Completed {
                    summary: Some("Done".to_owned()),
                },
            )
            .unwrap();

        let timeline = build_replay_timeline(&store, "Orion").unwrap();
        assert_eq!(timeline.entries.len(), 2);
        assert_eq!(timeline.entries[0].summary, "Hello world!");
        let md = format_replay_markdown(&timeline);
        assert!(md.contains("# Session Replay: Orion"));
        assert!(md.contains("Hello world!"));
        let term = format_replay_terminal(&timeline);
        assert!(term.contains("Replay: Orion"));
        crate::role_names::assert_alpha_label(&md);
        crate::role_names::assert_alpha_label(&term);
        assert_eq!(timeline.entries[0].role, "alpha");
    }

    #[test]
    fn builds_and_formats_sharegpt_trajectory_with_tools() {
        let store = SqliteStore::open_in_memory().unwrap();
        let run = RunRecord {
            routing: None,
            bot_id: None,
            bot_revision_id: None,
            project_id: None,
            trigger: None,
            id: "sgpt-run-1".to_owned(),
            parent_run_id: None,
            role_name: "hunter".to_owned(),
            project_root: PathBuf::from("/tmp/repo"),
            prompt: "Inspect README".to_owned(),
            provider: ProviderId::CLAUDE,
            watchdog: None,
            status: RunStatus::Completed,
            merge_policy: MergePolicy::ManualApproval,
            input_tokens: 100,
            output_tokens: 50,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            session_id: None,
            compacted_context: None,
            context_used: None,
            end: None,
            waits_until_ms: None,
            created_at_ms: 1_000,
            updated_at_ms: 2_000,
            summary: Some("README looks fine.".to_owned()),
            error: None,
            worktree_path: None,
            branch_name: None,
            base_branch: None,
            name: Some("Lyra".to_owned()),
        };
        store.insert_run(&run).unwrap();
        store
            .append_event(
                &run.id,
                0,
                "hunter",
                &AgentEvent::TextDelta {
                    text: "Reading file.".to_owned(),
                },
            )
            .unwrap();
        store
            .append_event(
                &run.id,
                1,
                "hunter",
                &AgentEvent::ToolCall {
                    name: "read".to_owned(),
                    input: serde_json::json!({"path": "README.md"}),
                },
            )
            .unwrap();
        store
            .append_event(
                &run.id,
                2,
                "hunter",
                &AgentEvent::ToolResult {
                    name: "read".to_owned(),
                    output: "# Hello".to_owned(),
                    is_error: false,
                },
            )
            .unwrap();
        store
            .append_event(
                &run.id,
                3,
                "hunter",
                &AgentEvent::Completed {
                    summary: Some("README looks fine.".to_owned()),
                },
            )
            .unwrap();

        let traj = build_sharegpt_trajectory(&store, "Lyra").unwrap();
        assert_eq!(traj.conversations.len(), 5);
        assert_eq!(traj.conversations[0].from, "human");
        assert_eq!(traj.conversations[1].from, "gpt");
        assert_eq!(traj.conversations[2].from, "function_call");
        assert_eq!(traj.conversations[3].from, "observation");
        assert_eq!(traj.conversations[4].from, "gpt");
        assert_eq!(traj.conversations[4].value, "README looks fine.");

        let jsonl = format_sharegpt_jsonl(&traj).unwrap();
        assert!(!jsonl.contains('\n'));
        assert!(jsonl.contains("\"conversations\""));
        assert!(jsonl.contains("\"function_call\""));
    }
}
