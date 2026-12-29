//! Steering and queued message delivery for Dingo sessions.
//!
//! A running session can receive messages in two lanes:
//!
//! * [`DeliveryLane::Steer`] — injected into the live loop as soon as it is safe to do so. All
//!   pending steer messages are drained together by [`drain_steer_messages`].
//! * [`DeliveryLane::Queue`] — held back and handed out one at a time, in arrival order, by
//!   [`pop_next_queue_message`].
//!
//! State lives in `<data_dir>/inbox/<run_id>.json`, one file per run, written atomically (sibling
//! temp file, `sync_all`, `rename`, `0600` on Unix) so a crash cannot leave a half-written inbox.
//! Every accepted message carries a monotonic [`InboxMessage::enqueued_seq`] that survives across
//! both lanes, which gives the callers a single total order to reason about.
//!
//! `run_id` is validated strictly: only ASCII `[A-Za-z0-9_-]` is accepted, so a crafted id such as
//! `../../etc/passwd` is rejected with [`io::ErrorKind::InvalidInput`] instead of escaping the
//! inbox directory.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::private_chat::{UserText, NOT_SENT};

/// Directory under the data dir that holds per-run inbox files.
pub const INBOX_DIR: &str = "inbox";

/// Longest accepted `run_id`, in bytes.
const MAX_RUN_ID_LEN: usize = 128;

/// Which delivery discipline a message follows.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryLane {
    /// Delivered to the live loop as soon as possible, all pending messages at once.
    Steer,
    /// Delivered one message at a time, oldest first.
    Queue,
}

/// One pending message addressed to a run.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct InboxMessage {
    /// Caller-supplied identity; re-enqueueing the same id is a no-op.
    pub id: String,
    /// Run this message is addressed to.
    pub run_id: String,
    /// Lane the message travels on.
    pub lane: DeliveryLane,
    /// Monotonic arrival order, shared across both lanes and starting at 1.
    pub enqueued_seq: u64,
    /// Message text handed to the model.
    pub body: String,
    /// Whether an interrupted run should be resumed to deliver this message.
    pub wake_on_restart: bool,
    /// Wall-clock enqueue time, in milliseconds since the Unix epoch.
    pub created_at_ms: i64,
}

/// Persisted inbox for a single run.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct InboxState {
    /// Run this inbox belongs to.
    pub run_id: String,
    /// Sequence number the next accepted message will receive.
    pub next_seq: u64,
    /// Pending messages, in no guaranteed order; consumers sort by `enqueued_seq`.
    pub messages: Vec<InboxMessage>,
    /// Delivery receipts survive drain and daemon restart. No message bodies retained.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    delivered_children: std::collections::BTreeMap<String, u64>,
}

/// Returns `<data_dir>/inbox/<run_id>.json` without touching the filesystem.
///
/// `run_id` must be a bare `[A-Za-z0-9_-]` identifier; anything else is rejected with
/// [`io::ErrorKind::InvalidInput`], which keeps `..` and path separators out of the path.
pub fn inbox_path(data_dir: &Path, run_id: &str) -> io::Result<PathBuf> {
    let safe_run_id = validate_run_id(run_id)?;
    Ok(data_dir.join(INBOX_DIR).join(format!("{safe_run_id}.json")))
}

/// Loads a run's inbox, returning an empty state (`next_seq = 1`) when no file exists yet.
pub fn load_inbox(data_dir: &Path, run_id: &str) -> io::Result<InboxState> {
    let path = inbox_path(data_dir, run_id)?;
    let contents = match fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(InboxState {
                run_id: run_id.to_string(),
                next_seq: 1,
                messages: Vec::new(),
                delivered_children: Default::default(),
            });
        }
        Err(err) => {
            return Err(io::Error::new(
                err.kind(),
                format!("read inbox '{}': {err}", path.display()),
            ));
        }
    };

    let mut state: InboxState = serde_json::from_str(&contents).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("parse inbox '{}': {err}", path.display()),
        )
    })?;

    // The file name owns the run identity, and `next_seq` must never fall behind a stored
    // message; holding both invariants here keeps every mutator honest.
    state.run_id = run_id.to_string();
    let highest_seq = state
        .messages
        .iter()
        .map(|message| message.enqueued_seq)
        .max()
        .unwrap_or(0);
    state.next_seq = state.next_seq.max(highest_seq.saturating_add(1)).max(1);
    Ok(state)
}

/// Enqueues a message, or returns the already-pending message with the same `id`.
///
/// Re-enqueueing a known id never appends a second copy and never consumes a sequence number, so
/// callers can retry safely. A fresh message receives the state's `next_seq` and advances it.
pub(crate) fn enqueue_message(
    data_dir: &Path,
    run_id: &str,
    id: &str,
    lane: DeliveryLane,
    body: &str,
    wake_on_restart: bool,
    now_ms: i64,
) -> io::Result<InboxMessage> {
    enqueue_message_with_status(data_dir, run_id, id, lane, body, wake_on_restart, now_ms)
        .map(|(message, _)| message)
}

/// Enqueues a message and reports whether this call actually inserted it (`false` when an
/// identical id was already pending). Callers that also emit a side effect (such as a parent
/// event) use the flag to keep retries idempotent under concurrency.
pub(crate) fn enqueue_message_with_status(
    data_dir: &Path,
    run_id: &str,
    id: &str,
    lane: DeliveryLane,
    body: &str,
    wake_on_restart: bool,
    now_ms: i64,
) -> io::Result<(InboxMessage, bool)> {
    let _lock = lock_inbox(data_dir, run_id)?;
    let mut state = load_inbox(data_dir, run_id)?;

    if let Some(existing) = state.messages.iter().find(|message| message.id == id) {
        return Ok((existing.clone(), false));
    }

    if let Some(&enqueued_seq) = state.delivered_children.get(id) {
        return Ok((
            InboxMessage {
                id: id.into(),
                run_id: run_id.into(),
                lane,
                enqueued_seq,
                body: body.into(),
                wake_on_restart,
                created_at_ms: now_ms,
            },
            false,
        ));
    }
    let enqueued_seq = state.next_seq;
    let message = InboxMessage {
        id: id.to_string(),
        run_id: run_id.to_string(),
        lane,
        enqueued_seq,
        body: body.to_string(),
        wake_on_restart,
        created_at_ms: now_ms,
    };
    state.next_seq = enqueued_seq.saturating_add(1);
    state.messages.push(message.clone());
    persist(data_dir, &state)?;
    Ok((message, true))
}

/// Enqueues what the user wrote to a run. This is the way for all text from outside of this crate.
/// In a private session it gives
/// [`Accepted::left`](crate::private_chat::Accepted::left). After an error nothing is stored, and a run
/// that Dingo does not know is one: nobody can say whether its session is private.
pub fn enqueue_from_user(
    data_dir: &Path,
    run_id: &str,
    id: &str,
    text: &UserText,
    wake_on_restart: bool,
    now_ms: i64,
) -> io::Result<(InboxMessage, Option<u64>)> {
    inbox_path(data_dir, run_id)?;
    let state = data_dir.join("state.db");
    let run = match state.is_file() {
        true => crate::store::SqliteStore::open(&state)
            .and_then(|store| store.find_run_by_prefix(run_id))
            .map_err(io::Error::other)?,
        false => None,
    };
    let unknown = || {
        let why = format!("{NOT_SENT} There is no session '{run_id}'.");
        io::Error::new(io::ErrorKind::NotFound, why)
    };
    let run = run.ok_or_else(unknown)?;
    let accepted = text.accept(data_dir, &run.project_root)?;
    let (body, left) = (accepted.text(), accepted.left());
    // Under a part of the ID or a name nobody would read it, and it would stay there for good.
    let run_id = match left {
        Some(_) => &run.id,
        None => run_id,
    };
    let (lane, wake) = (DeliveryLane::Steer, wake_on_restart);
    let message = enqueue_message(data_dir, run_id, id, lane, body, wake, now_ms)?;
    Ok((message, left))
}

/// How the ID of a message begins that the user wrote while the agent was working.
pub const FROM_USER: &str = "steer-";
/// The same for what the lead of a subagent wrote, which takes the same way.
pub(crate) const FROM_LEAD: &str = "steer-lead-";
/// How the text of such a message begins, also in the chat of the subagent.
pub(crate) const LEAD_SAYS: &str = "From the agent that gave you this task:\n";

/// Whether something the user wrote after `since_ms` still waits for the run.
pub(crate) fn holds_word_of_the_user(data_dir: &Path, run_id: &str, since_ms: i64) -> bool {
    let is_later = |message: &InboxMessage| {
        message.id.contains(FROM_USER)
            && !message.id.contains(FROM_LEAD)
            && message.created_at_ms > since_ms
    };
    load_inbox(data_dir, run_id).is_ok_and(|state| state.messages.iter().any(is_later))
}

/// Removes and returns what the user wrote to a working agent, oldest first.
pub(crate) fn take_from_user(data_dir: &Path, run_id: &str) -> Vec<InboxMessage> {
    let exists = inbox_path(data_dir, run_id).is_ok_and(|path| path.exists());
    let wrote = |message: &InboxMessage| message.id.starts_with(FROM_USER);
    if !exists || !load_inbox(data_dir, run_id).is_ok_and(|s| s.messages.iter().any(wrote)) {
        return Vec::new();
    }
    let take = || -> io::Result<Vec<InboxMessage>> {
        let _lock = lock_inbox(data_dir, run_id)?;
        let mut state = load_inbox(data_dir, run_id)?;
        let (mut taken, rest): (Vec<_>, Vec<_>) = state.messages.drain(..).partition(wrote);
        state.messages = rest;
        persist(data_dir, &state)?;
        taken.sort_by_key(|message| message.enqueued_seq);
        Ok(taken)
    };
    take().unwrap_or_default()
}

/// Removes and returns every pending `Steer` message, oldest first.
///
/// `Queue` messages are left untouched. Nothing is written when there is no steer message, so an
/// idle poll does not churn the inbox file.
pub fn drain_steer_messages(data_dir: &Path, run_id: &str) -> io::Result<Vec<InboxMessage>> {
    if !inbox_path(data_dir, run_id)?.exists() {
        return Ok(Vec::new());
    }
    let _lock = lock_inbox(data_dir, run_id)?;
    let mut state = load_inbox(data_dir, run_id)?;

    let (mut drained, remaining): (Vec<InboxMessage>, Vec<InboxMessage>) = state
        .messages
        .drain(..)
        .partition(|message| message.lane == DeliveryLane::Steer);

    if drained.is_empty() {
        return Ok(drained);
    }

    drained.sort_by_key(|message| message.enqueued_seq);
    drained.retain(|m| {
        !m.id.starts_with("child-completed-")
            || state
                .delivered_children
                .insert(m.id.clone(), m.enqueued_seq)
                .is_none()
    });
    state.messages = remaining;
    persist(data_dir, &state)?;
    Ok(drained)
}

/// Removes and returns the oldest pending `Queue` message, or `None` when the queue is empty.
///
/// `Steer` messages and the rest of the queue are left untouched.
pub fn pop_next_queue_message(data_dir: &Path, run_id: &str) -> io::Result<Option<InboxMessage>> {
    if !inbox_path(data_dir, run_id)?.exists() {
        return Ok(None);
    }
    let _lock = lock_inbox(data_dir, run_id)?;
    let mut state = load_inbox(data_dir, run_id)?;

    let next_index = state
        .messages
        .iter()
        .enumerate()
        .filter(|(_, message)| message.lane == DeliveryLane::Queue)
        .min_by_key(|(_, message)| message.enqueued_seq)
        .map(|(index, _)| index);

    let Some(index) = next_index else {
        return Ok(None);
    };

    let popped = state.messages.remove(index);
    persist(data_dir, &state)?;
    Ok(Some(popped))
}

/// Disarms `wake_on_restart` on all pending `Steer` messages for `run_id`.
///
/// Called when a wake-triggered follow-up turn fails before draining its inbox so a
/// permanent error cannot trap the daemon in a self-wake restart storm.
pub fn disarm_wake_on_restart(data_dir: &Path, run_id: &str) -> io::Result<usize> {
    if !inbox_path(data_dir, run_id)?.exists() {
        return Ok(0);
    }
    let _lock = lock_inbox(data_dir, run_id)?;
    let mut state = load_inbox(data_dir, run_id)?;
    let mut disarmed = 0usize;
    for msg in &mut state.messages {
        if msg.lane == DeliveryLane::Steer && msg.wake_on_restart {
            msg.wake_on_restart = false;
            disarmed += 1;
        }
    }
    if disarmed > 0 {
        persist(data_dir, &state)?;
    }
    Ok(disarmed)
}

/// Takes back a message that the run has not read yet.
pub(crate) fn withdraw(data_dir: &Path, run_id: &str, id: &str) -> io::Result<()> {
    if !inbox_path(data_dir, run_id)?.exists() {
        return Ok(());
    }
    let _lock = lock_inbox(data_dir, run_id)?;
    let mut state = load_inbox(data_dir, run_id)?;
    state.messages.retain(|message| message.id != id);
    persist(data_dir, &state)
}

/// Removes pending `child-completed-<id>` steer notices for children already inspected
/// via `read_subagent`, recording delivery receipts so duplicate notices are never re-queued.
pub fn acknowledge_child_completions(
    data_dir: &Path,
    parent_run_id: &str,
    child_ids: &[String],
) -> io::Result<usize> {
    if child_ids.is_empty() || !inbox_path(data_dir, parent_run_id)?.exists() {
        return Ok(0);
    }
    expect_no_notice(data_dir, parent_run_id, child_ids)
}

/// The same for a notice that may come only later, when the parent has the result already.
pub(crate) fn expect_no_notice(
    data_dir: &Path,
    parent_run_id: &str,
    child_ids: &[String],
) -> io::Result<usize> {
    let _lock = lock_inbox(data_dir, parent_run_id)?;
    let mut state = load_inbox(data_dir, parent_run_id)?;
    let mut acked = 0usize;
    let target_ids: std::collections::HashSet<String> = child_ids
        .iter()
        .map(|id| format!("child-completed-{id}"))
        .collect();
    let mut kept = Vec::with_capacity(state.messages.len());
    for msg in state.messages.drain(..) {
        if msg.lane == DeliveryLane::Steer && target_ids.contains(&msg.id) {
            state
                .delivered_children
                .entry(msg.id)
                .or_insert(msg.enqueued_seq);
            acked += 1;
        } else {
            kept.push(msg);
        }
    }
    let mut recorded = false;
    for id in &target_ids {
        if !state.delivered_children.contains_key(id) {
            let seq = state.next_seq;
            state.next_seq = seq.saturating_add(1);
            state.delivered_children.insert(id.clone(), seq);
            recorded = true;
        }
    }
    state.messages = kept;
    if acked > 0 || recorded {
        persist(data_dir, &state)?;
    }
    Ok(acked)
}

/// Makes room for another notice about a child that goes on after its lead heard of its end.
pub(crate) fn expect_child_again(
    data_dir: &Path,
    parent_run_id: &str,
    child_id: &str,
) -> io::Result<()> {
    if !inbox_path(data_dir, parent_run_id)?.exists() {
        return Ok(());
    }
    let _lock = lock_inbox(data_dir, parent_run_id)?;
    let mut state = load_inbox(data_dir, parent_run_id)?;
    let notice = crate::parent_notify::child_completion_message_id(child_id);
    state.messages.retain(|message| message.id != notice);
    state.delivered_children.remove(&notice);
    persist(data_dir, &state)
}

/// Counts pending messages per lane, returned as `(steer_count, queue_count)`.
pub fn pending_lane_counts(data_dir: &Path, run_id: &str) -> io::Result<(usize, usize)> {
    let state = load_inbox(data_dir, run_id)?;
    let steer = state
        .messages
        .iter()
        .filter(|message| message.lane == DeliveryLane::Steer)
        .count();
    let queue = state.messages.len() - steer;
    Ok((steer, queue))
}

/// Lists, sorted, the runs that still hold at least one `wake_on_restart` message.
///
/// The inbox directory not existing yet is not an error; it simply means no run is waiting.
pub fn list_wake_on_restart_runs(data_dir: &Path) -> io::Result<Vec<String>> {
    let dir = data_dir.join(INBOX_DIR);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(io::Error::new(
                err.kind(),
                format!("read inbox directory '{}': {err}", dir.display()),
            ));
        }
    };

    let mut runs = Vec::new();
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if !entry.file_type()?.is_file() {
            continue;
        }
        let Some(run_id) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".json"))
        else {
            continue;
        };
        // A file whose name is not a legal run id cannot have been produced by this module;
        // skipping it keeps unrelated JSON out of the result instead of failing the whole scan.
        if validate_run_id(run_id).is_err() {
            continue;
        }
        let state = load_inbox(data_dir, run_id)?;
        if state.messages.iter().any(|message| message.wake_on_restart) {
            runs.push(run_id.to_string());
        }
    }

    runs.sort();
    runs.dedup();
    Ok(runs)
}

/// Cross-process lock serializing read-modify-write mutations of per-run inbox files.
///
/// Without this, two child subagents finishing at the same time could both read an empty
/// inbox and the later rename would drop the earlier notification.
struct InboxLock {
    #[allow(dead_code)]
    file: fs::File,
}

impl Drop for InboxLock {
    fn drop(&mut self) {
        crate::process::unlock_file(&self.file);
    }
}

fn lock_inbox(data_dir: &Path, run_id: &str) -> io::Result<InboxLock> {
    // Validate the run id before touching the filesystem so rejected ids create nothing.
    let _ = validate_run_id(run_id)?;
    let dir = data_dir.join(INBOX_DIR);
    fs::create_dir_all(&dir)?;
    let lock_path = dir.join(".lock");
    let mut opts = fs::OpenOptions::new();
    opts.create(true).read(true).write(true);
    let file = opts.open(&lock_path)?;
    crate::process::lock_file_exclusive(&file)?;
    Ok(InboxLock { file })
}

/// Writes `state` to its run's inbox file.
fn persist(data_dir: &Path, state: &InboxState) -> io::Result<()> {
    let path = inbox_path(data_dir, &state.run_id)?;
    let contents = serde_json::to_string_pretty(state).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("serialize inbox for run '{}': {err}", state.run_id),
        )
    })?;
    write_atomic(&path, &contents)
}

/// Writes `contents` to `path` via a sibling temp file, `sync_all`, and `rename`.
///
/// The temp file is created `0600` on Unix so message bodies are never briefly world-readable,
/// and it is removed if any step fails.
fn write_atomic(path: &Path, contents: &str) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path '{}' has no parent directory", path.display()),
        )
    })?;
    fs::create_dir_all(parent)?;

    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("inbox");
    let temp = parent.join(format!(".{file_name}.tmp-{}", uuid::Uuid::new_v4()));

    let result = (|| {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut handle = opts.open(&temp)?;
        handle.write_all(contents.as_bytes())?;
        handle.sync_all()?;
        drop(handle);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&temp, fs::Permissions::from_mode(0o600))?;
        }
        fs::rename(&temp, path)?;
        #[cfg(unix)]
        {
            if let Ok(dir) = fs::File::open(parent) {
                let _ = dir.sync_all();
            }
        }
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// Rejects anything that is not a bare `[A-Za-z0-9_-]` identifier.
fn validate_run_id(run_id: &str) -> io::Result<&str> {
    if run_id.is_empty() {
        return Err(invalid_input("run_id must not be empty".to_string()));
    }
    if run_id.len() > MAX_RUN_ID_LEN {
        return Err(invalid_input(format!(
            "run_id is {} bytes, limit is {MAX_RUN_ID_LEN}",
            run_id.len()
        )));
    }
    if !run_id.bytes().all(is_safe_byte) {
        return Err(invalid_input(format!(
            "invalid run_id '{run_id}': only ASCII letters, digits, '-' and '_' are allowed"
        )));
    }
    Ok(run_id)
}

/// `true` for the bytes allowed in a run id.
const fn is_safe_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'
}

fn invalid_input(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("dingo-inbox-{label}-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn enqueue(
        dir: &Path,
        run_id: &str,
        id: &str,
        lane: DeliveryLane,
        body: &str,
        wake: bool,
        now_ms: i64,
    ) -> InboxMessage {
        enqueue_message(dir, run_id, id, lane, body, wake, now_ms).expect("enqueue message")
    }

    fn bodies(messages: &[InboxMessage]) -> Vec<String> {
        messages
            .iter()
            .map(|message| message.body.clone())
            .collect()
    }

    #[test]
    fn missing_inbox_loads_as_empty_state() {
        let temp = TempDir::new("missing");
        let state = load_inbox(temp.path(), "run-1").expect("load missing inbox");
        assert_eq!(state.run_id, "run-1");
        assert_eq!(state.next_seq, 1);
        assert!(state.messages.is_empty());
    }

    #[test]
    fn enqueue_persists_and_round_trips() {
        let temp = TempDir::new("round-trip");
        let original = enqueue(
            temp.path(),
            "run-1",
            "msg-1",
            DeliveryLane::Queue,
            "hello world",
            true,
            1_700_000_000_000,
        );

        let state = load_inbox(temp.path(), "run-1").expect("load inbox");
        assert_eq!(state.run_id, "run-1");
        assert_eq!(state.next_seq, 2);
        assert_eq!(state.messages, vec![original.clone()]);
        assert_eq!(state.messages[0].id, "msg-1");
        assert_eq!(state.messages[0].run_id, "run-1");
        assert_eq!(state.messages[0].lane, DeliveryLane::Queue);
        assert_eq!(state.messages[0].enqueued_seq, 1);
        assert_eq!(state.messages[0].body, "hello world");
        assert!(state.messages[0].wake_on_restart);
        assert_eq!(state.messages[0].created_at_ms, 1_700_000_000_000);
    }

    #[cfg(unix)]
    #[test]
    fn persisted_inbox_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let temp = TempDir::new("mode");
        enqueue(
            temp.path(),
            "run-1",
            "msg-1",
            DeliveryLane::Steer,
            "secret",
            false,
            1,
        );
        let path = inbox_path(temp.path(), "run-1").expect("inbox path");
        let mode = fs::metadata(&path)
            .expect("inbox metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn steer_drain_leaves_queue_untouched() {
        let temp = TempDir::new("drain-steer");
        enqueue(
            temp.path(),
            "run-1",
            "s1",
            DeliveryLane::Steer,
            "steer one",
            false,
            10,
        );
        enqueue(
            temp.path(),
            "run-1",
            "q1",
            DeliveryLane::Queue,
            "queue one",
            false,
            11,
        );
        enqueue(
            temp.path(),
            "run-1",
            "s2",
            DeliveryLane::Steer,
            "steer two",
            false,
            12,
        );

        let drained = drain_steer_messages(temp.path(), "run-1").expect("drain steer");
        assert_eq!(bodies(&drained), vec!["steer one", "steer two"]);
        assert_eq!(
            drained.iter().map(|m| m.enqueued_seq).collect::<Vec<_>>(),
            vec![1, 3]
        );

        let state = load_inbox(temp.path(), "run-1").expect("load inbox");
        assert_eq!(bodies(&state.messages), vec!["queue one"]);
        assert_eq!(state.messages[0].lane, DeliveryLane::Queue);

        let again = drain_steer_messages(temp.path(), "run-1").expect("drain empty steer");
        assert!(again.is_empty());
        assert_eq!(pending_lane_counts(temp.path(), "run-1").unwrap(), (0, 1));
    }

    #[test]
    fn queue_pops_oldest_one_at_a_time() {
        let temp = TempDir::new("pop-queue");
        enqueue(
            temp.path(),
            "run-1",
            "q1",
            DeliveryLane::Queue,
            "first",
            false,
            1,
        );
        enqueue(
            temp.path(),
            "run-1",
            "s1",
            DeliveryLane::Steer,
            "steer",
            false,
            2,
        );
        enqueue(
            temp.path(),
            "run-1",
            "q2",
            DeliveryLane::Queue,
            "second",
            false,
            3,
        );
        enqueue(
            temp.path(),
            "run-1",
            "q3",
            DeliveryLane::Queue,
            "third",
            false,
            4,
        );

        assert_eq!(
            pop_next_queue_message(temp.path(), "run-1")
                .unwrap()
                .unwrap()
                .body,
            "first"
        );
        assert_eq!(pending_lane_counts(temp.path(), "run-1").unwrap(), (1, 2));
        assert_eq!(
            pop_next_queue_message(temp.path(), "run-1")
                .unwrap()
                .unwrap()
                .body,
            "second"
        );
        assert_eq!(
            pop_next_queue_message(temp.path(), "run-1")
                .unwrap()
                .unwrap()
                .body,
            "third"
        );
        assert!(pop_next_queue_message(temp.path(), "run-1")
            .unwrap()
            .is_none());

        // The steer message is still there after every queue pop.
        let state = load_inbox(temp.path(), "run-1").expect("load inbox");
        assert_eq!(bodies(&state.messages), vec!["steer"]);
        assert_eq!(state.messages[0].lane, DeliveryLane::Steer);
    }

    #[test]
    fn enqueued_seq_is_monotonic_across_lanes() {
        let temp = TempDir::new("monotonic");
        let first = enqueue(
            temp.path(),
            "run-1",
            "a",
            DeliveryLane::Steer,
            "a",
            false,
            1,
        );
        let second = enqueue(
            temp.path(),
            "run-1",
            "b",
            DeliveryLane::Queue,
            "b",
            false,
            2,
        );
        let third = enqueue(
            temp.path(),
            "run-1",
            "c",
            DeliveryLane::Steer,
            "c",
            false,
            3,
        );
        assert_eq!(
            (
                first.enqueued_seq,
                second.enqueued_seq,
                third.enqueued_seq,
                load_inbox(temp.path(), "run-1").unwrap().next_seq,
            ),
            (1, 2, 3, 4)
        );

        // Draining and popping do not rewind the sequence counter.
        drain_steer_messages(temp.path(), "run-1").expect("drain steer");
        pop_next_queue_message(temp.path(), "run-1").expect("pop queue");
        let fourth = enqueue(
            temp.path(),
            "run-1",
            "d",
            DeliveryLane::Queue,
            "d",
            false,
            4,
        );
        assert_eq!(fourth.enqueued_seq, 4);
    }

    #[test]
    fn completed_child_does_not_wake_parent_after_delivery() {
        let temp = TempDir::new("child-receipt");
        let send = || {
            enqueue_message_with_status(
                temp.path(),
                "parent",
                "child-completed-1",
                DeliveryLane::Steer,
                "finished",
                true,
                1,
            )
            .unwrap()
            .1
        };
        assert!(send());
        assert_eq!(
            drain_steer_messages(temp.path(), "parent").unwrap().len(),
            1
        );
        assert!(!send());
        assert!(list_wake_on_restart_runs(temp.path()).unwrap().is_empty());
    }
    #[test]
    fn duplicate_message_id_is_idempotent() {
        let temp = TempDir::new("idempotent");
        let first = enqueue(
            temp.path(),
            "run-1",
            "dup",
            DeliveryLane::Steer,
            "original",
            false,
            100,
        );
        let second = enqueue(
            temp.path(),
            "run-1",
            "dup",
            DeliveryLane::Queue,
            "retry with different body",
            true,
            200,
        );

        assert_eq!(first, second);
        let state = load_inbox(temp.path(), "run-1").expect("load inbox");
        assert_eq!(state.messages.len(), 1);
        assert_eq!(state.messages[0].body, "original");
        assert_eq!(state.messages[0].lane, DeliveryLane::Steer);
        assert!(!state.messages[0].wake_on_restart);
        assert_eq!(state.next_seq, 2);
    }

    #[test]
    fn wake_on_restart_runs_are_sorted_and_filtered() {
        let temp = TempDir::new("wake");
        enqueue(
            temp.path(),
            "run-b",
            "b1",
            DeliveryLane::Queue,
            "wake me",
            true,
            1,
        );
        enqueue(
            temp.path(),
            "run-a",
            "a1",
            DeliveryLane::Steer,
            "no wake",
            false,
            2,
        );
        enqueue(
            temp.path(),
            "run-a",
            "a2",
            DeliveryLane::Queue,
            "wake me too",
            true,
            3,
        );
        enqueue(
            temp.path(),
            "run-c",
            "c1",
            DeliveryLane::Steer,
            "nothing",
            false,
            4,
        );

        assert_eq!(
            list_wake_on_restart_runs(temp.path()).expect("list wake runs"),
            vec!["run-a".to_string(), "run-b".to_string()]
        );
    }

    #[test]
    fn wake_on_restart_clears_after_delivery() {
        let temp = TempDir::new("wake-cleared");
        enqueue(
            temp.path(),
            "run-1",
            "q1",
            DeliveryLane::Queue,
            "wake me",
            true,
            1,
        );
        assert_eq!(
            list_wake_on_restart_runs(temp.path()).unwrap(),
            vec!["run-1".to_string()]
        );

        pop_next_queue_message(temp.path(), "run-1").expect("pop queue");
        assert!(list_wake_on_restart_runs(temp.path()).unwrap().is_empty());
    }

    #[test]
    fn missing_inbox_dir_lists_no_wake_runs() {
        let temp = TempDir::new("no-dir");
        assert!(list_wake_on_restart_runs(temp.path()).unwrap().is_empty());
    }

    #[test]
    fn non_inbox_files_are_ignored_by_wake_scan() {
        let temp = TempDir::new("strays");
        let dir = temp.path().join(INBOX_DIR);
        fs::create_dir_all(&dir).expect("create inbox dir");
        fs::write(dir.join("notes.txt"), "not an inbox").expect("write stray");
        fs::write(dir.join("weird name.json"), "{}").expect("write stray json");
        fs::create_dir_all(dir.join("run-dir.json")).expect("create stray dir");

        assert!(list_wake_on_restart_runs(temp.path()).unwrap().is_empty());
    }

    #[test]
    fn path_traversal_is_rejected_everywhere() {
        let temp = TempDir::new("traversal");
        let bad_ids = ["../escape", "a/b", "..", ".", "", "run id", "run\\id"];

        for bad in bad_ids {
            for result in [
                load_inbox(temp.path(), bad).map(|_| ()),
                enqueue_message(
                    temp.path(),
                    bad,
                    "id",
                    DeliveryLane::Steer,
                    "body",
                    false,
                    1,
                )
                .map(|_| ()),
                drain_steer_messages(temp.path(), bad).map(|_| ()),
                pop_next_queue_message(temp.path(), bad).map(|_| ()),
                pending_lane_counts(temp.path(), bad).map(|_| ()),
            ] {
                let err = result.expect_err("traversal run id must be rejected");
                assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "id {bad:?}");
            }
        }

        // Nothing was created outside the inbox root.
        assert!(!temp.path().join(INBOX_DIR).exists());
        assert!(!temp.path().join("escape.json").exists());
    }

    #[test]
    fn unsafe_name_never_reaches_the_filesystem() {
        let temp = TempDir::new("hostile");
        let err = inbox_path(temp.path(), "../../../etc/passwd").expect_err("reject traversal");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("invalid run_id"));
    }

    #[test]
    fn lane_counts_track_both_lanes() {
        let temp = TempDir::new("counts");
        assert_eq!(pending_lane_counts(temp.path(), "run-1").unwrap(), (0, 0));

        enqueue(
            temp.path(),
            "run-1",
            "s1",
            DeliveryLane::Steer,
            "s1",
            false,
            1,
        );
        enqueue(
            temp.path(),
            "run-1",
            "s2",
            DeliveryLane::Steer,
            "s2",
            false,
            2,
        );
        enqueue(
            temp.path(),
            "run-1",
            "q1",
            DeliveryLane::Queue,
            "q1",
            false,
            3,
        );
        assert_eq!(pending_lane_counts(temp.path(), "run-1").unwrap(), (2, 1));

        // Other runs are isolated.
        assert_eq!(pending_lane_counts(temp.path(), "run-2").unwrap(), (0, 0));
    }

    #[test]
    fn inboxes_are_isolated_per_run() {
        let temp = TempDir::new("isolation");
        enqueue(
            temp.path(),
            "run-1",
            "m1",
            DeliveryLane::Steer,
            "for one",
            false,
            1,
        );
        enqueue(
            temp.path(),
            "run-2",
            "m2",
            DeliveryLane::Queue,
            "for two",
            false,
            2,
        );

        let drained = drain_steer_messages(temp.path(), "run-1").expect("drain run-1");
        assert_eq!(bodies(&drained), vec!["for one"]);
        assert_eq!(pending_lane_counts(temp.path(), "run-2").unwrap(), (0, 1));
        assert_eq!(
            inbox_path(temp.path(), "run-1").unwrap(),
            temp.path().join(INBOX_DIR).join("run-1.json")
        );
    }

    #[test]
    fn invalid_state_file_is_reported() {
        let temp = TempDir::new("corrupt");
        let path = inbox_path(temp.path(), "run-1").expect("inbox path");
        fs::create_dir_all(path.parent().unwrap()).expect("create inbox dir");
        fs::write(&path, "{ not json").expect("write corrupt inbox");

        let err = load_inbox(temp.path(), "run-1").expect_err("corrupt inbox must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn stale_next_seq_is_repaired_on_load() {
        let temp = TempDir::new("repair");
        let path = inbox_path(temp.path(), "run-1").expect("inbox path");
        fs::create_dir_all(path.parent().unwrap()).expect("create inbox dir");
        fs::write(
            &path,
            r#"{
                "run_id": "run-1",
                "next_seq": 1,
                "messages": [
                    {
                        "id": "m1",
                        "run_id": "run-1",
                        "lane": "queue",
                        "enqueued_seq": 7,
                        "body": "old",
                        "wake_on_restart": false,
                        "created_at_ms": 1
                    }
                ]
            }"#,
        )
        .expect("write inbox");

        let state = load_inbox(temp.path(), "run-1").expect("load inbox");
        assert_eq!(state.next_seq, 8);
        let next = enqueue(
            temp.path(),
            "run-1",
            "m2",
            DeliveryLane::Queue,
            "new",
            false,
            2,
        );
        assert_eq!(next.enqueued_seq, 8);
    }

    #[test]
    fn lane_serializes_as_snake_case() {
        let steer = serde_json::to_string(&DeliveryLane::Steer).expect("serialize steer");
        let queue = serde_json::to_string(&DeliveryLane::Queue).expect("serialize queue");
        assert_eq!(steer, "\"steer\"");
        assert_eq!(queue, "\"queue\"");

        let decoded: DeliveryLane = serde_json::from_str("\"queue\"").expect("deserialize queue");
        assert_eq!(decoded, DeliveryLane::Queue);
    }
    #[test]
    fn concurrent_enqueues_keep_every_message() {
        let temp = TempDir::new("concurrent");
        let mut handles = Vec::new();
        for index in 0..8 {
            let dir = temp.path().to_path_buf();
            handles.push(std::thread::spawn(move || {
                enqueue_message(
                    &dir,
                    "run-1",
                    &format!("msg-{index}"),
                    DeliveryLane::Steer,
                    &format!("body-{index}"),
                    true,
                    index,
                )
                .map(|_| ())
            }));
        }
        for handle in handles {
            handle.join().expect("join").expect("enqueue");
        }
        let state = load_inbox(temp.path(), "run-1").expect("load inbox");
        assert_eq!(state.messages.len(), 8);
        let mut ids: Vec<String> = state.messages.iter().map(|m| m.id.clone()).collect();
        ids.sort();
        assert_eq!(ids, (0..8).map(|i| format!("msg-{i}")).collect::<Vec<_>>());
    }

    #[test]
    fn disarm_wake_on_restart_and_acknowledge_child_completions() {
        let temp = TempDir::new("ack-disarm");
        enqueue_message(
            temp.path(),
            "parent-1",
            "child-completed-c1",
            DeliveryLane::Steer,
            "done c1",
            true,
            1,
        )
        .unwrap();
        enqueue_message(
            temp.path(),
            "parent-1",
            "child-completed-c2",
            DeliveryLane::Steer,
            "done c2",
            true,
            2,
        )
        .unwrap();
        let acked = acknowledge_child_completions(temp.path(), "parent-1", &["c1".into()]).unwrap();
        assert_eq!(acked, 1);
        let (_, inserted) = enqueue_message_with_status(
            temp.path(),
            "parent-1",
            "child-completed-c1",
            DeliveryLane::Steer,
            "done c1 again",
            true,
            3,
        )
        .unwrap();
        assert!(!inserted);

        let disarmed = disarm_wake_on_restart(temp.path(), "parent-1").unwrap();
        assert_eq!(disarmed, 1);
        let state = load_inbox(temp.path(), "parent-1").unwrap();
        assert_eq!(state.messages.len(), 1);
        assert_eq!(state.messages[0].id, "child-completed-c2");
        assert!(!state.messages[0].wake_on_restart);
        assert!(list_wake_on_restart_runs(temp.path()).unwrap().is_empty());
    }
}
