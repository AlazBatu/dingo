//! Durable notifications delivered to a parent run when a child subagent finishes.
//!
//! A child run reaching `Completed`, `Failed`, or `Cancelled` appends a visible system
//! event to the parent and enqueues a `Steer` message in the parent's durable
//! [`crate::inbox`] with `wake_on_restart = true`. The daemon wakes an idle parent
//! through a follow-up turn; otherwise the pending notice is delivered on the parent's
//! next turn.

use std::io;
use std::path::Path;

use crate::adapter::AgentEvent;
use crate::engine::RunStatus;
use crate::inbox::{enqueue_message_with_status, DeliveryLane, InboxMessage};
use crate::store::{now_ms, RunRecord, SqliteStore, WorkflowRunSnapshot};

/// Maximum characters of child summary/error copied into a parent notice.
const MAX_DETAIL_CHARS: usize = 1200;

/// Returns the idempotent inbox message id used for a child completion notice.
pub fn child_completion_message_id(child_run_id: &str) -> String {
    format!("child-completed-{child_run_id}")
}

/// Returns `true` when `status` is a terminal child status that must notify its parent.
pub const fn is_child_completion_status(status: RunStatus) -> bool {
    matches!(
        status,
        RunStatus::Completed | RunStatus::ReadyForMerge | RunStatus::Failed | RunStatus::Cancelled
    )
}

/// Formats the human/model-readable notice written to the parent inbox and events.
pub fn format_child_completion_notice(child: &RunRecord) -> String {
    let short_id: String = child.id.chars().take(8).collect();
    let mut lines = vec![
        format!(
            "[subagent notification] {} ({short_id}) finished with status {}.",
            child.display_name(),
            child.status.as_str()
        ),
        format!("Run: {}", child.id),
        format!("Role: {}", crate::role_display_name(&child.role_name)),
    ];
    if let Some(summary) = child
        .summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        lines.push(format!(
            "Summary: {}",
            truncate_chars(summary, MAX_DETAIL_CHARS)
        ));
    }
    if let Some(error) = child
        .error
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        lines.push(format!(
            "Error: {}",
            truncate_chars(error, MAX_DETAIL_CHARS)
        ));
    }
    if let Some(branch) = child
        .branch_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        lines.push(format!("Branch: {branch}"));
    }
    lines.push(
        "Review its result with read_subagent or read_run_logs, then continue the parent task."
            .to_owned(),
    );
    lines.join("\n")
}

/// Notifies `child.parent_run_id` that `child` reached a terminal state.
///
/// Returns `Ok(Some(message))` when a new inbox message was enqueued, `Ok(None)` when
/// the child has no parent, is not terminal, the parent no longer exists, or the same
/// notice is already pending. The parent event append is atomic with the idempotency
/// check, so repeating the call never duplicates notifications.
pub fn notify_parent_of_child_terminal(
    store: &SqliteStore,
    data_dir: &Path,
    child: &RunRecord,
) -> io::Result<Option<InboxMessage>> {
    if !is_child_completion_status(child.status) {
        return Ok(None);
    }
    let Some(parent_id) = child
        .parent_run_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    if parent_id == child.id {
        return Ok(None);
    }
    let parent_exists = store
        .get_run(parent_id)
        .map_err(|err| io::Error::other(format!("load parent run '{parent_id}': {err}")))?
        .is_some();
    // The workflow itself hands the result of a step to the next one. A step that has ended
    // must not go on because of it.
    let is_ended_step = store
        .find_workflow_run_for_session(parent_id)
        .is_ok_and(|workflow| {
            workflow.is_some_and(|workflow| {
                let mut steps = workflow.steps.iter();
                steps.any(|step| step.run_id.as_deref() == Some(parent_id))
            })
        });
    if !parent_exists || is_ended_step {
        return Ok(None);
    }

    let message_id = child_completion_message_id(&child.id);
    let body = format_child_completion_notice(child);
    let (message, inserted) = enqueue_message_with_status(
        data_dir,
        parent_id,
        &message_id,
        DeliveryLane::Steer,
        &body,
        true,
        now_ms(),
    )?;
    if !inserted {
        return Ok(None);
    }

    let seq = store
        .next_event_seq(parent_id)
        .map_err(|err| io::Error::other(format!("next event seq for '{parent_id}': {err}")))?;
    store
        .append_event(
            parent_id,
            seq,
            "system",
            &AgentEvent::TextDelta { text: body },
        )
        .map_err(|err| io::Error::other(format!("append parent event for '{parent_id}': {err}")))?;

    Ok(Some(message))
}

/// How a workflow stands: its steps, and what the last ones said.
pub(crate) fn describe_workflow(store: &SqliteStore, workflow: &WorkflowRunSnapshot) -> String {
    const MAX_RESULT_CHARS: usize = 8000;
    let mut text = format!(
        "Workflow {} ({}): {}.",
        workflow.workflow_name, workflow.id, workflow.status
    );
    for step in &workflow.steps {
        let role = crate::role_display_name(&step.role);
        text.push_str(&format!("\n- {} ({role}): {}", step.step_id, step.status));
        if let Some(run) = &step.run_id {
            text.push_str(&format!(", run {run}"));
        }
        if let Some(error) = step.error.as_deref().map(str::trim) {
            text.push_str(&format!(", {}", truncate_chars(error, MAX_DETAIL_CHARS)));
        }
    }
    let is_last = |id: &String| {
        let mut others = workflow.steps.iter();
        !others.any(|step| step.depends_on.contains(id))
    };
    for step in workflow.steps.iter().filter(|step| is_last(&step.step_id)) {
        let run = step.run_id.as_deref();
        let run = run.and_then(|id| store.get_run(id).ok().flatten());
        if let Some(said) = run.and_then(|run| run.summary) {
            let said = truncate_chars(said.trim(), MAX_RESULT_CHARS);
            text.push_str(&format!("\n\nResult of {}:\n{said}", step.step_id));
        }
    }
    text
}

/// Tells the run that started a workflow how it ended, in one notice instead of one per step.
/// Whoever stopped it knows, so that does not wake the run.
pub(crate) fn notify_parent_of_workflow_end(
    store: &SqliteStore,
    data_dir: &Path,
    workflow: &WorkflowRunSnapshot,
) -> io::Result<()> {
    let Some(parent) = workflow.parent_run_id.as_deref() else {
        return Ok(());
    };
    let steps: Vec<String> = workflow
        .steps
        .iter()
        .filter_map(|step| step.run_id.clone())
        .collect();
    crate::inbox::acknowledge_child_completions(data_dir, parent, &steps)?;
    enqueue_message_with_status(
        data_dir,
        parent,
        &child_completion_message_id(&workflow.id),
        DeliveryLane::Steer,
        &format!(
            "[workflow notification] {}\n\nContinue the task with this result. read_run_logs shows what a step did.",
            describe_workflow(store, workflow)
        ),
        workflow.status != "cancelled",
        now_ms(),
    )
    .map(drop)
}

/// Loads `run_id` from `store` and notifies its parent if it is terminal.
pub fn notify_parent_for_run(
    store: &SqliteStore,
    data_dir: &Path,
    run_id: &str,
) -> io::Result<Option<InboxMessage>> {
    let Some(child) = store
        .get_run(run_id)
        .map_err(|err| io::Error::other(format!("load child run '{run_id}': {err}")))?
    else {
        return Ok(None);
    };
    notify_parent_of_child_terminal(store, data_dir, &child)
}

fn truncate_chars(input: &str, max_chars: usize) -> String {
    if input.chars().count() <= max_chars {
        return input.to_owned();
    }
    let mut out: String = input.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::ProviderId;
    use crate::inbox::load_inbox;
    use crate::workspace::MergePolicy;
    use std::path::PathBuf;
    use uuid::Uuid;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("dingo-parent-notify-{label}-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn run_record(id: &str, parent: Option<&str>, status: RunStatus) -> RunRecord {
        RunRecord {
            routing: None,
            bot_id: None,
            bot_revision_id: None,
            project_id: None,
            trigger: None,
            id: id.to_owned(),
            parent_run_id: parent.map(str::to_owned),
            role_name: "hunter".to_owned(),
            project_root: PathBuf::from("/tmp/project"),
            prompt: "task".to_owned(),
            provider: ProviderId::OPENCODE,
            watchdog: None,
            status,
            merge_policy: MergePolicy::ManualApproval,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            session_id: None,
            compacted_context: None,
            context_used: None,
            end: None,
            waits_until_ms: None,
            created_at_ms: 1,
            updated_at_ms: 1,
            summary: Some("child summary".to_owned()),
            error: None,
            worktree_path: None,
            branch_name: None,
            base_branch: None,
            name: Some(format!("Child-{id}")),
        }
    }

    #[test]
    fn terminal_child_statuses_notify_parent_and_non_terminal_do_not() {
        let dir = TempDir::new("statuses");
        let store = SqliteStore::open_in_memory().expect("store");
        let parent = run_record("parent-run", None, RunStatus::Completed);
        store.insert_run(&parent).expect("insert parent");

        for status in [
            RunStatus::Queued,
            RunStatus::Running,
            RunStatus::Completed,
            RunStatus::ReadyForMerge,
            RunStatus::Failed,
            RunStatus::Cancelled,
        ] {
            let id = format!("child-{}", status.as_str());
            let child = run_record(&id, Some("parent-run"), status);
            store.insert_run(&child).expect("insert child");
            let notified = notify_parent_of_child_terminal(&store, &dir.0, &child)
                .expect("notify")
                .is_some();
            assert_eq!(notified, is_child_completion_status(status), "{id}");
        }

        let inbox = load_inbox(&dir.0, "parent-run").expect("load inbox");
        assert_eq!(inbox.messages.len(), 4);
        assert!(inbox.messages.iter().all(|m| m.lane == DeliveryLane::Steer));
        assert!(inbox.messages.iter().all(|m| m.wake_on_restart));
        assert!(inbox
            .messages
            .iter()
            .any(|m| m.body.contains("status completed")));
        assert!(inbox
            .messages
            .iter()
            .any(|m| m.body.contains("status failed")));
        assert!(inbox
            .messages
            .iter()
            .any(|m| m.body.contains("status cancelled")));
        let events = store.list_events("parent-run").expect("events");
        assert_eq!(events.len(), 4);
        assert!(events.iter().all(|e| e.role == "system"));
    }

    #[test]
    fn parent_notification_is_idempotent_and_ignores_orphans() {
        let dir = TempDir::new("idempotent");
        let store = SqliteStore::open_in_memory().expect("store");
        let parent = run_record("parent-idem", None, RunStatus::Completed);
        store.insert_run(&parent).expect("insert parent");
        let mut child = run_record("child-idem", Some("parent-idem"), RunStatus::Completed);
        child.error = None;
        store.insert_run(&child).expect("insert child");

        assert!(notify_parent_of_child_terminal(&store, &dir.0, &child)
            .expect("first")
            .is_some());
        assert!(notify_parent_of_child_terminal(&store, &dir.0, &child)
            .expect("second")
            .is_none());
        let inbox = load_inbox(&dir.0, "parent-idem").expect("inbox");
        assert_eq!(inbox.messages.len(), 1);
        assert_eq!(inbox.messages[0].id, child_completion_message_id(&child.id));
        assert_eq!(store.list_events("parent-idem").expect("events").len(), 1);
        assert_eq!(inbox.messages[0].enqueued_seq, 1);

        let orphan = run_record("child-orphan", Some("missing-parent"), RunStatus::Failed);
        store.insert_run(&orphan).expect("insert orphan");
        assert!(notify_parent_of_child_terminal(&store, &dir.0, &orphan)
            .expect("orphan")
            .is_none());
    }
}
