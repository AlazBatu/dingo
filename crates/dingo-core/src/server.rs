//! Central daemon server (`dingo serve`), Unix socket NDJSON bus, and cache metrics.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::actor::ActorContext;
use crate::adapter::{adapter_for_with_model_effort, AgentEvent, ProviderId};
use crate::config::{
    load_role_instructions, load_role_summary, load_run_role_instructions,
    resolve_effort_with_overrides, role_mode_limit, DefaultsConfig, EffortLevel, ProjectConfig,
    RoleModelConfig,
};
use crate::engine::{
    compact_run, continue_run, create_queued_run, execute_queued_run_with_routing,
    switch_run_backend, ContinueOptions, RunOptions, RunProgress, RunStatus,
};
use crate::goals::{
    execute_goal_with_observer_cancellable, format_goal_iteration_summary, resolve_goal_backend,
    validate_goal_start, verify_goal_record, GoalOptions,
};
use crate::memory::{capture_merge_memory, capture_run_handoff};
use crate::permissions::{
    actor_tool_denial, evaluate_permission_in_workspace, load_role_permission_policy,
    ApprovalCallback, ApprovalRequest, ControlPaths, PermissionDecision, PermissionMode,
};
use crate::private_chat::{Accepted, UserText};
use crate::quota::{collect_quota_snapshot, QuotaSnapshot};
use crate::rewind::told;
use crate::skill_learning::run_due_idle_explore;
use crate::stacked::Stacked;
use crate::store::ends::{StoppedBy, MAX_RESUMES, RESUMED};
use crate::store::{
    now_ms, CheckpointRecord, MemoryEntry, MemoryKind, ResponseCapability, RunRecord,
    RuntimeRequestRecord, RuntimeRequestStatus, SqliteStore, StoreError, StoredEvent, TodoItem,
    UsageRow, UsageScope,
};
use crate::transport::{LocalListener, LocalStream};
use crate::workflows::{
    execute_workflow_with_policy_and_model, load_workflow, load_workflow_retry_context,
    load_workflow_snapshot_by_id, name_models, planned_workflow_steps, preflight_with_profiles,
    resolve_workflow_step_provider, retry_workflow_step_with_policy_and_model,
    workflow_retry_final_status, WorkflowError, WorkflowSeatAction, WorkflowStepEvent,
};
use crate::workspace::{
    diff_worktree_branch, merge_worktree_branch_with_options, process_merge_queue, MergePolicy,
    MergeQueueItem, MergeQueueOutcome, MergeQueueStatus, VerificationResult,
};

/// Returns the Unix domain socket path for the Dingo daemon under `data_dir`.
pub fn socket_path(data_dir: &Path) -> PathBuf {
    data_dir.join("dingo.sock")
}

static DAEMON_BUILD_ID: OnceLock<String> = OnceLock::new();

/// Identifies the `dingo` binary currently on disk: package version plus the
/// executable's size and modification time. A reinstall changes this value.
pub fn current_build_id() -> String {
    let version = env!("CARGO_PKG_VERSION");
    let meta = std::env::current_exe()
        .ok()
        .and_then(|exe| fs::canonicalize(exe).ok())
        .and_then(|exe| fs::metadata(exe).ok());
    let Some(meta) = meta else {
        return version.to_owned();
    };
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{version}-{}-{mtime}", meta.len())
}

/// Build identity captured when this daemon process started.
fn daemon_build_id() -> &'static str {
    DAEMON_BUILD_ID.get_or_init(current_build_id)
}

/// Returns `true` when an active daemon is listening on `<data_dir>/dingo.sock`.
pub fn is_daemon_running(data_dir: &Path) -> bool {
    LocalStream::connect(socket_path(data_dir)).is_ok()
}

/// Computes rounded prompt cache hit percentage `cache_read / (input + cache_read + cache_write)`.
pub fn compute_cache_hit_pct(
    input_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
) -> Option<u8> {
    let total = input_tokens
        .saturating_add(cache_read_tokens)
        .saturating_add(cache_write_tokens);
    if total == 0 {
        return None;
    }
    let pct = (cache_read_tokens
        .saturating_mul(100)
        .saturating_add(total / 2))
        / total;
    Some(pct.min(100) as u8)
}

fn default_rewind_steps() -> usize {
    1
}

fn default_revert_files() -> bool {
    true
}

/// Version of the daemon/client NDJSON wire protocol.
pub const PROTOCOL_VERSION: u32 = 2;

fn default_event_schema_version() -> String {
    crate::adapter::EVENT_SCHEMA_VERSION.to_owned()
}

fn default_protocol_version() -> u32 {
    PROTOCOL_VERSION
}

/// What [`ClientRequest::TakeBack`] asks for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TakeBack {
    pub run_id: String,
    pub before_seq: i64,
    /// The newest event the user has seen.
    pub seen_seq: i64,
    /// Messages the user has sent that were not among those events yet.
    pub own: Vec<UserText>,
    pub restore_files: bool,
    pub prompt: Option<UserText>,
    pub no_review: bool,
}

/// Client-to-daemon NDJSON commands sent over `dingo.sock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum ClientRequest {
    SessionTool {
        turn: String,
        name: String,
        arguments: serde_json::Value,
    },
    Ping,
    /// Asks the daemon for its build identity; legacy daemons answer with `Error`.
    Version,
    /// Stops the daemon process after removing its socket.
    Shutdown,
    Snapshot {
        limit: Option<usize>,
    },
    GetEvents {
        run_id: String,
    },
    GetDiff {
        run_id: String,
    },
    Start {
        #[serde(default)]
        bot_id: Option<String>,
        #[serde(default)]
        trigger: Option<String>,
        project_root: PathBuf,
        prompt: UserText,
        provider: Option<ProviderId>,
        watchdog: Option<ProviderId>,
        no_review: bool,
        auto_merge: bool,
        #[serde(default)]
        parent_run_id: Option<String>,
        #[serde(default)]
        role_name: Option<String>,
        #[serde(default)]
        isolated_worktree: bool,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        effort: Option<EffortLevel>,
        /// Optional soul/persona name (`.dingo/souls/<name>.md` or built-in) for this run.
        #[serde(default)]
        soul: Option<String>,
        /// The parts of a long meeting that the prompt names, see [`crate::draft_parts`].
        #[serde(default)]
        meeting_draft: Option<String>,
    },
    FollowOnce {
        run_id: String,
        message_id: String,
        prompt: UserText,
        no_review: bool,
        /// When the user wrote it, for a message that waited until the agent was free.
        #[serde(default)]
        written_ms: Option<i64>,
    },
    Follow {
        run_id: String,
        prompt: UserText,
        no_review: bool,
    },
    Merge {
        run_id: String,
        #[serde(default)]
        squash: bool,
    },
    MergeQueue {
        #[serde(default)]
        squash: bool,
    },
    /// A separate wire command prevents older daemons ignoring a selection
    /// and processing the entire queue.
    MergeSelected {
        squash: bool,
        run_ids: Vec<String>,
    },
    /// Read-only: lists the branches a merge-queue run would touch.
    MergeQueuePreview,
    Compact {
        run_id: String,
    },
    /// Takes the message `before_seq` and everything after it out of the conversation, and
    /// sends `prompt` in its place. A turn under way is stopped first.
    TakeBack(TakeBack),
    /// Brings back what the newest [`Self::TakeBack`] took. A turn under way is stopped first.
    BringBack {
        run_id: String,
        marker: i64,
    },
    Rewind {
        run_id: String,
        #[serde(default = "default_rewind_steps")]
        steps: usize,
        #[serde(default = "default_revert_files")]
        revert_files: bool,
    },
    Cancel {
        run_id: String,
    },
    DeleteRun {
        run_id: String,
        #[serde(default)]
        force: bool,
    },
    Approve {
        request_id: String,
        approved: bool,
    },
    SetPermissionMode {
        mode: PermissionMode,
    },
    SetRunModel {
        run_id: String,
        provider: ProviderId,
        model: Option<String>,
    },
    SetRunEffort {
        run_id: String,
        effort: Option<EffortLevel>,
    },
    SetRoleModel {
        role: String,
        provider: Option<ProviderId>,
        model: Option<String>,
    },
    Fork {
        run_id: String,
    },
    Search {
        query: String,
        #[serde(default)]
        limit: Option<usize>,
    },
    Rename {
        run_id: String,
        name: String,
    },
    RunWorkflow {
        project_root: PathBuf,
        #[serde(default)]
        workflow_name: Option<String>,
        task: String,
        #[serde(default)]
        parent_run_id: Option<String>,
        /// Models that the user named for the steps that run side by side.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        models: Vec<String>,
    },
    /// Retries a single failed/skipped workflow step without rerunning completed independent steps.
    RetryWorkflowStep {
        run_id: String,
        step_id: String,
        #[serde(default)]
        project_root: Option<PathBuf>,
    },
    RunGoal {
        project_root: PathBuf,
        goal: String,
        #[serde(default)]
        verify_command: Option<String>,
        #[serde(default)]
        allow_no_verify: bool,
        #[serde(default)]
        max_iterations: Option<u32>,
        #[serde(default)]
        parent_run_id: Option<String>,
        #[serde(default)]
        provider: Option<ProviderId>,
        #[serde(default)]
        model: Option<String>,
    },
    GetTodos {
        run_id: String,
    },
    /// Lists a run's `/rewind` checkpoints, newest first (index 0 = `steps` 1).
    ListCheckpoints {
        run_id: String,
    },
    SearchMemory {
        project_root: PathBuf,
        #[serde(default)]
        query: Option<String>,
        #[serde(default)]
        kind: Option<MemoryKind>,
        #[serde(default)]
        limit: Option<usize>,
    },
    AddMemory {
        project_root: PathBuf,
        #[serde(default)]
        run_id: Option<String>,
        kind: MemoryKind,
        title: String,
        body: String,
        #[serde(default)]
        tags: Vec<String>,
        #[serde(default)]
        pinned: bool,
    },
    CaptureHandoff {
        run_id: String,
    },
    GetQuota {
        #[serde(default)]
        refresh: bool,
    },
    /// Local consumption rollup (tokens, cache, tool calls) per backend.
    GetUsage {
        scope: UsageScope,
        #[serde(default)]
        run_id: Option<String>,
        project_root: PathBuf,
    },
    /// GetEventsAfter returns only events whose `seq` is greater than `after_seq`.
    GetEventsAfter {
        run_id: String,
        #[serde(default)]
        after_seq: i64,
    },
    /// Shuts the daemon down only when it has no active runs or operations.
    ShutdownIfIdle,
    /// Overrides the auto-compaction threshold (clamped to the safe range).
    SetCompactThreshold {
        threshold_pct: u8,
    },
    /// Sets or clears the live reasoning effort override (`/effort`).
    ///
    /// Without `role` it applies to every role (and clears per-role effort overrides);
    /// with `role` it applies to that role only. `None` clears the override.
    SetEffort {
        #[serde(default)]
        effort: Option<EffortLevel>,
        #[serde(default)]
        role: Option<String>,
    },
    /// Requests recent git commits for a run's worktree or project repository.
    GetCommits {
        run_id: String,
        #[serde(default)]
        limit: Option<usize>,
    },
    /// What the user said about a question or an assumption.
    ReplyDecision {
        id: i64,
        reply: crate::store::decisions::DecisionReply,
    },
    /// Enables or disables automatic Watchdog runs in the daemon (`/watchdog off|on`).
    SetWatchdogEnabled {
        enabled: bool,
    },
    /// Sets live tool profile overrides (`/tools`).
    SetToolProfile {
        #[serde(default)]
        enabled_tools: Option<Vec<String>>,
        #[serde(default)]
        disabled_tools: Vec<String>,
    },
}

/// One branch eligible for the merge queue, returned by `MergeQueuePreview`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeQueueCandidate {
    pub run_id: String,
    pub name: String,
    pub project_root: PathBuf,
    pub branch_name: String,
    pub base_branch: String,
    pub status: RunStatus,
    #[serde(default)]
    pub summary: Option<String>,
    /// Verification commands the queue will run on the branch before merging it.
    pub verify_commands: Vec<String>,
    /// Why the queue will not verify the branch, and so not merge it either.
    #[serde(default)]
    pub verify_blocked: Option<String>,
    /// Most recent recorded verification result for this run, if any.
    #[serde(default)]
    pub last_verification: Option<VerificationResult>,
}

/// Daemon-to-client NDJSON messages broadcast or replied over `dingo.sock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum ServerMessage {
    SessionToolResult {
        output: String,
    },
    Pong,
    Version {
        build_id: String,
        pid: u32,
        active_runs: usize,
        // The wire envelope already emits `protocol_version`; skip it here to
        // avoid a duplicate JSON key when the message is flattened.
        #[serde(default = "default_protocol_version", skip_serializing)]
        protocol_version: u32,
    },
    /// Comes before the reply when a private session has accepted text of the user. A known name
    /// can still be at `left` places, such as a first name alone.
    TextAccepted {
        left: u64,
    },
    /// Emitted synchronously in reply to `Start` once the run has begun.
    Started {
        run_id: String,
    },
    Snapshot {
        runs: Vec<RunRecord>,
        active_run_ids: Vec<String>,
    },
    Events {
        run_id: String,
        events: Vec<StoredEvent>,
        verifications: Vec<VerificationResult>,
    },
    Diff {
        run_id: String,
        diff: String,
    },
    Progress {
        run_id: String,
        progress: RunProgress,
    },
    RunCompleted {
        run: RunRecord,
    },
    Merged {
        run_id: String,
        message: String,
    },
    MergeQueueCompleted {
        summary: String,
    },
    /// Read-only preview of the branches a merge-queue run would touch.
    MergeQueuePreview {
        candidates: Vec<MergeQueueCandidate>,
    },
    Compacted {
        run_id: String,
        summary: String,
    },
    Rewound {
        run_id: String,
        commit_sha: String,
        label: String,
    },
    /// Messages left the conversation or came back. `marker` is what brings them back.
    ConversationChanged {
        run_id: String,
        marker: Option<i64>,
    },
    Cancelled {
        run_id: String,
    },
    Deleted {
        run_id: String,
        name: String,
        /// What stays of a private session.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stays: Option<String>,
    },
    ApprovalRequested {
        request: ApprovalRequest,
    },
    ApprovalResolved {
        request_id: String,
        approved: bool,
    },
    PermissionModeChanged {
        mode: PermissionMode,
    },
    RoleModelChanged {
        role: String,
        provider: Option<ProviderId>,
        model: Option<String>,
    },
    CompactThresholdChanged {
        threshold_pct: u8,
    },
    EffortChanged {
        #[serde(default)]
        effort: Option<EffortLevel>,
        #[serde(default)]
        role: Option<String>,
    },
    Commits {
        run_id: String,
        commits: String,
    },
    Forked {
        source_run_id: String,
        new_run: RunRecord,
    },
    SearchResults {
        query: String,
        runs: Vec<RunRecord>,
    },
    Renamed {
        run_id: String,
        name: String,
    },
    WorkflowCompleted {
        workflow_name: String,
        succeeded: bool,
        summary: String,
    },
    GoalIteration {
        #[serde(default)]
        parent_run_id: Option<String>,
        goal: String,
        iteration: u32,
        max_iterations: u32,
        run_id: String,
        callsign: String,
        status: RunStatus,
        verify_passed: bool,
        remaining_todos: usize,
        made_progress: bool,
        #[serde(default)]
        summary: Option<String>,
        #[serde(default)]
        verify_error: Option<String>,
    },
    GoalCompleted {
        #[serde(default)]
        parent_run_id: Option<String>,
        goal: String,
        succeeded: bool,
        stop_reason: String,
        iterations: usize,
    },
    Todos {
        run_id: String,
        items: Vec<TodoItem>,
    },
    Checkpoints {
        run_id: String,
        items: Vec<CheckpointRecord>,
    },
    Memories {
        query: Option<String>,
        entries: Vec<MemoryEntry>,
    },
    MemorySaved {
        entry: MemoryEntry,
    },
    Quota {
        snapshot: QuotaSnapshot,
    },
    Usage {
        scope: UsageScope,
        rows: Vec<UsageRow>,
    },
    Error {
        message: String,
    },
}

/// Wire envelope wrapping a [`ClientRequest`] with optional correlation and
/// protocol metadata. Raw `ClientRequest` JSON deserializes here with
/// `req_id: None` and `protocol_version: None`, preserving backwards compatibility.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientEnvelope {
    #[serde(default)]
    pub req_id: Option<String>,
    #[serde(default)]
    pub protocol_version: Option<u32>,
    #[serde(flatten)]
    pub request: ClientRequest,
}

/// Wire envelope wrapping a [`ServerMessage`] with optional correlation and
/// protocol metadata. Serializes as flat JSON so legacy `ServerMessage` parsers
/// keep working (the extra `req_id`/`protocol_version` keys are ignored).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerEnvelope {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub req_id: Option<String>,
    #[serde(default = "default_protocol_version")]
    pub protocol_version: u32,
    /// Event schema version (`major.minor`); additive, absent on old servers.
    #[serde(default = "default_event_schema_version")]
    pub schema_version: String,
    #[serde(flatten)]
    pub message: ServerMessage,
}

/// Errors returned while starting or running the daemon server.
#[derive(Debug, Error)]
pub enum ServerError {
    #[error("daemon I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("persistence error: {0}")]
    Store(#[from] StoreError),

    #[error("daemon already running at {0}")]
    AlreadyRunning(PathBuf),
}

const CLIENT_QUEUE_BOUND: usize = 256;
/// Upper bound on simultaneously connected clients to protect daemon resources.
const MAX_CONNECTED_CLIENTS: usize = 128;
/// Upper bound on concurrent daemon operations (merge, merge queue, goal/workflow bootstrap) so
/// clients cannot spawn unbounded threads. Runs themselves are capped by `max_concurrent_runs`.
const MAX_CONCURRENT_OPS: usize = 32;

#[derive(Clone)]
struct ClientWriter {
    tx: Arc<mpsc::SyncSender<String>>,
}

impl ClientWriter {
    fn try_send_line(&self, payload: String) -> bool {
        self.tx.try_send(payload).is_ok()
    }
}

/// A tool-approval prompt waiting for a client decision. The request is kept so clients that
/// attach later (or reattach) still receive it; approvals never expire on their own.
struct PendingApproval {
    tx: mpsc::Sender<bool>,
    request: ApprovalRequest,
}

struct Broker {
    clients: Vec<ClientWriter>,
    active_runs: HashSet<String>,
    active_ops: usize,
    pending_run_starts: usize,
    active_cancels: HashMap<String, Arc<AtomicBool>>,
    active_goals: HashMap<String, Arc<AtomicBool>>,
    active_workflows: HashMap<String, Arc<AtomicBool>>,
    merging_projects: HashSet<PathBuf>,
    pending_approvals: HashMap<String, PendingApproval>,
    permission_mode_override: Option<PermissionMode>,
    role_overrides: HashMap<String, RoleModelConfig>,
    compact_threshold_override: Option<u8>,
    effort_override: Option<EffortLevel>,
    watchdog_disabled: bool,
    enabled_tools_override: Option<Vec<String>>,
    disabled_tools_override: Vec<String>,
    cached_quota: Option<QuotaSnapshot>,
    quota_refresh_in_flight: bool,
    connected_clients: usize,
}

impl Broker {
    fn new() -> Self {
        Self {
            clients: Vec::new(),
            active_runs: HashSet::new(),
            active_ops: 0,
            pending_run_starts: 0,
            active_cancels: HashMap::new(),
            active_goals: HashMap::new(),
            active_workflows: HashMap::new(),
            merging_projects: HashSet::new(),
            pending_approvals: HashMap::new(),
            permission_mode_override: None,
            role_overrides: HashMap::new(),
            compact_threshold_override: None,
            effort_override: None,
            watchdog_disabled: false,
            enabled_tools_override: None,
            disabled_tools_override: Vec::new(),
            cached_quota: None,
            quota_refresh_in_flight: false,
            connected_clients: 0,
        }
    }

    /// Applies the session's overrides to a run's policy. The mode override replaces the
    /// policy's mode but never goes past `role_limit` (see [`role_mode_limit`]).
    fn apply_policy(
        &self,
        policy: &mut crate::permissions::PermissionPolicy,
        role_limit: PermissionMode,
    ) {
        if let Some(mode) = self.permission_mode_override {
            policy.mode = mode.stricter(role_limit);
        }
        if let Some(ref enabled) = self.enabled_tools_override {
            policy.enabled_tools = Some(enabled.clone());
        }
        for tool in &self.disabled_tools_override {
            if !policy.disabled_tools.iter().any(|d| d == tool) {
                policy.disabled_tools.push(tool.clone());
            }
        }
    }

    // A pending command may outlive a switch to a more restrictive tool profile or mode.
    // Re-evaluate the original tool/input (bash and non-bash) against the current policy and
    // the run's actor so a stale or changed decision is denied instead of blanket-approved.
    fn permits_approval(&self, scope: &ApprovalScope, request: &ApprovalRequest) -> bool {
        let mut policy = scope.base_policy.clone();
        self.apply_policy(&mut policy, scope.role_limit);
        revalidate_approval(scope, &policy, request).is_ok()
    }

    fn add_client(&mut self, mut writer: ClientWriter) {
        if let Some(mode) = self.permission_mode_override {
            send_reply(
                &mut writer,
                None,
                &ServerMessage::PermissionModeChanged { mode },
            );
        }
        // Replay still-unanswered approval prompts so a late or reconnecting client can answer.
        let mut pending: Vec<&PendingApproval> = self.pending_approvals.values().collect();
        pending.sort_by(|a, b| a.request.request_id.cmp(&b.request.request_id));
        for p in pending {
            let envelope = ServerEnvelope {
                req_id: None,
                protocol_version: PROTOCOL_VERSION,
                schema_version: default_event_schema_version(),
                message: ServerMessage::ApprovalRequested {
                    request: p.request.clone(),
                },
            };
            if let Ok(line) = serde_json::to_string(&envelope) {
                let _ = writer.try_send_line(format!("{line}\n"));
            }
        }
        self.clients.push(writer);
    }

    /// Non-blocking broadcast: enqueues the serialized NDJSON line onto each client's
    /// bounded queue and drops slow or disconnected clients without blocking the lock.
    fn broadcast(&mut self, msg: &ServerMessage) {
        let envelope = ServerEnvelope {
            req_id: None,
            protocol_version: PROTOCOL_VERSION,
            schema_version: default_event_schema_version(),
            message: msg.clone(),
        };
        let Ok(line) = serde_json::to_string(&envelope) else {
            return;
        };
        let payload = format!("{line}\n");
        self.clients
            .retain(|client| client.try_send_line(payload.clone()));
    }

    fn active_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.active_runs.iter().cloned().collect();
        ids.sort();
        ids
    }

    fn busy_count(&self) -> usize {
        self.active_runs.len().saturating_add(self.active_ops)
    }

    /// Capacity error for starting another go-fetch goal or workflow, or `None` when a slot is
    /// free. Goals/workflows do not reserve a run slot themselves (their steps do), so they get
    /// their own count against the same `max_concurrent_runs` ceiling. Distinct cancel-flag
    /// pointers are counted so a parented group registered under two keys counts once.
    fn group_capacity_error(&self, max: usize) -> Option<String> {
        let used: HashSet<*const AtomicBool> = self
            .active_goals
            .values()
            .chain(self.active_workflows.values())
            .map(Arc::as_ptr)
            .collect();
        let used = used.len();
        at_capacity(used, max).then(|| {
            format!(
                "daemon at capacity: {used}/{} concurrent goals/workflows; retry later or cancel one",
                max.max(1)
            )
        })
    }

    fn is_busy(&self) -> bool {
        !self.active_runs.is_empty() || self.active_ops > 0
    }
}

struct ActiveOpGuard {
    broker: Arc<Mutex<Broker>>,
}

impl ActiveOpGuard {
    /// Refuses once [`MAX_CONCURRENT_OPS`] operations are in flight so a client cannot spawn
    /// unbounded merge/queue/goal/workflow threads.
    fn try_enter(broker: &Arc<Mutex<Broker>>) -> Result<Self, String> {
        let mut guard = broker
            .lock()
            .map_err(|_| "broker lock poisoned".to_owned())?;
        if guard.active_ops >= MAX_CONCURRENT_OPS {
            return Err(format!(
                "daemon busy: {} concurrent operations; retry later",
                guard.active_ops
            ));
        }
        guard.active_ops = guard.active_ops.saturating_add(1);
        drop(guard);
        Ok(Self {
            broker: Arc::clone(broker),
        })
    }
}

impl Drop for ActiveOpGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.broker.lock() {
            guard.active_ops = guard.active_ops.saturating_sub(1);
        }
    }
}

/// Pure capacity decision: `true` when `active` runs already meet the cap (`0` acts as `1`).
fn at_capacity(active: usize, max: usize) -> bool {
    active >= max.max(1)
}

/// Loads the project's `max_concurrent_runs` (default 8; `0` clamps to 1).
fn max_concurrent_runs_for(project_root: &Path) -> usize {
    ProjectConfig::load_from_dir(project_root)
        .ok()
        .flatten()
        .map(|c| c.defaults.effective_max_concurrent_runs())
        .unwrap_or_else(|| DefaultsConfig::default().effective_max_concurrent_runs())
}

/// Whether a start was refused only because too many runs are active.
pub(crate) fn is_at_capacity(error: &str) -> bool {
    error.starts_with("daemon at capacity") || error.starts_with("parallel run limit reached")
}

/// Slot reserved in the broker (under its lock) between the capacity check and the run
/// being inserted into `active_runs`; released on drop.
struct RunSlotGuard {
    broker: Arc<Mutex<Broker>>,
}

impl RunSlotGuard {
    /// Atomically checks capacity and reserves a slot under a single broker lock.
    fn reserve(broker: &Arc<Mutex<Broker>>, max: usize) -> Result<Self, String> {
        let mut guard = broker
            .lock()
            .map_err(|_| "broker lock poisoned".to_owned())?;
        let used = guard
            .active_runs
            .len()
            .saturating_add(guard.pending_run_starts);
        if at_capacity(used, max) {
            let max = max.max(1);
            return Err(format!(
                "daemon at capacity: {used}/{max} concurrent runs; retry later or cancel a run"
            ));
        }
        guard.pending_run_starts = guard.pending_run_starts.saturating_add(1);
        drop(guard);
        Ok(Self {
            broker: Arc::clone(broker),
        })
    }
}

impl Drop for RunSlotGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.broker.lock() {
            guard.pending_run_starts = guard.pending_run_starts.saturating_sub(1);
        }
    }
}

struct ActiveRunGuard {
    broker: Arc<Mutex<Broker>>,
    cancel_flag: Arc<AtomicBool>,
    run_id: Option<String>,
}

impl ActiveRunGuard {
    fn new(broker: Arc<Mutex<Broker>>, cancel_flag: Arc<AtomicBool>) -> Self {
        Self {
            broker,
            cancel_flag,
            run_id: None,
        }
    }

    /// Atomically checks that `run_id` is not already active and that the daemon has capacity,
    /// then marks `run_id` active under a single broker lock.
    fn try_reserve_existing(
        broker: Arc<Mutex<Broker>>,
        run_id: String,
        cancel_flag: Arc<AtomicBool>,
        max: usize,
    ) -> Result<Self, String> {
        let mut guard = broker
            .lock()
            .map_err(|_| "broker lock poisoned".to_owned())?;
        if guard.active_runs.contains(&run_id) {
            return Err(format!("run '{run_id}' is already active"));
        }
        let used = guard
            .active_runs
            .len()
            .saturating_add(guard.pending_run_starts);
        if at_capacity(used, max) {
            let max = max.max(1);
            return Err(format!(
                "daemon at capacity: {used}/{max} concurrent runs; retry later or cancel a run"
            ));
        }
        guard.active_runs.insert(run_id.clone());
        guard
            .active_cancels
            .insert(run_id.clone(), Arc::clone(&cancel_flag));
        drop(guard);
        Ok(Self {
            broker,
            cancel_flag,
            run_id: Some(run_id),
        })
    }

    fn set_run_id(&mut self, run_id: String) {
        if let Ok(mut guard) = self.broker.lock() {
            guard.active_runs.insert(run_id.clone());
            guard
                .active_cancels
                .insert(run_id.clone(), Arc::clone(&self.cancel_flag));
        }
        self.run_id = Some(run_id);
    }
}

impl Drop for ActiveRunGuard {
    fn drop(&mut self) {
        if let Some(ref run_id) = self.run_id {
            if let Ok(mut guard) = self.broker.lock() {
                guard.active_runs.remove(run_id);
                guard.active_cancels.remove(run_id);
            }
        }
    }
}

/// Increments the connected-client count on construction and decrements it on drop,
/// so idle or panicking handler threads always release their slot.
struct ClientConnectionGuard {
    writer: Option<ClientWriter>,
    broker: Arc<Mutex<Broker>>,
}

impl ClientConnectionGuard {
    fn try_enter(broker: &Arc<Mutex<Broker>>, max: usize) -> Option<Self> {
        let mut guard = broker.lock().ok()?;
        if guard.connected_clients >= max {
            return None;
        }
        guard.connected_clients = guard.connected_clients.saturating_add(1);
        Some(Self {
            writer: None,
            broker: Arc::clone(broker),
        })
    }
}

impl Drop for ClientConnectionGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.broker.lock() {
            guard.connected_clients = guard.connected_clients.saturating_sub(1);
            // Release the idle writer and its socket even when no further broadcasts occur.
            if let Some(writer) = &self.writer {
                guard.clients.retain(|c| !Arc::ptr_eq(&c.tx, &writer.tx));
            }
        }
    }
}

/// Which registry a [`ActiveGroupGuard`] maintains.
#[derive(Clone, Copy)]
enum GroupCancelKind {
    Goal,
    Workflow,
}

/// Keeps a goal/workflow cancel flag registered under one or more keys and
/// removes those keys when the owning thread exits (including on panic).
struct ActiveGroupGuard {
    broker: Arc<Mutex<Broker>>,
    kind: GroupCancelKind,
    keys: Vec<String>,
}

impl ActiveGroupGuard {
    #[cfg(test)]
    fn new(
        broker: Arc<Mutex<Broker>>,
        kind: GroupCancelKind,
        keys: Vec<String>,
        flag: Arc<AtomicBool>,
    ) -> Self {
        if let Ok(mut guard) = broker.lock() {
            let registry = match kind {
                GroupCancelKind::Goal => &mut guard.active_goals,
                GroupCancelKind::Workflow => &mut guard.active_workflows,
            };
            for key in &keys {
                registry.insert(key.clone(), Arc::clone(&flag));
            }
        }
        Self { broker, kind, keys }
    }

    /// Atomically checks group capacity and inserts cancel keys under one broker lock.
    fn try_reserve(
        broker: Arc<Mutex<Broker>>,
        kind: GroupCancelKind,
        keys: Vec<String>,
        flag: Arc<AtomicBool>,
        max_groups: usize,
    ) -> Result<Self, String> {
        {
            let mut guard = broker
                .lock()
                .map_err(|_| "broker lock poisoned".to_owned())?;
            if let Some(err) = guard.group_capacity_error(max_groups) {
                return Err(err);
            }
            let registry = match kind {
                GroupCancelKind::Goal => &mut guard.active_goals,
                GroupCancelKind::Workflow => &mut guard.active_workflows,
            };
            for key in &keys {
                registry.insert(key.clone(), Arc::clone(&flag));
            }
        }
        Ok(Self { broker, kind, keys })
    }
}

/// Serializes git merges per repository root so concurrent `Merge` / `MergeQueue` calls cannot
/// race `git rebase` or `git merge` in the same checkout.
struct ProjectMergeGuard {
    broker: Arc<Mutex<Broker>>,
    project_root: PathBuf,
}

impl ProjectMergeGuard {
    fn try_enter(broker: &Arc<Mutex<Broker>>, project_root: &Path) -> Result<Self, String> {
        let canonical =
            std::fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());
        let mut guard = broker
            .lock()
            .map_err(|_| "broker lock poisoned".to_owned())?;
        if !guard.merging_projects.insert(canonical.clone()) {
            return Err(format!(
                "a merge is already in progress for '{}'; retry shortly",
                project_root.display()
            ));
        }
        drop(guard);
        Ok(Self {
            broker: Arc::clone(broker),
            project_root: canonical,
        })
    }
}

impl Drop for ProjectMergeGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.broker.lock() {
            guard.merging_projects.remove(&self.project_root);
        }
    }
}

/// Temporarily marks a batch of runs active during a merge so a concurrent `Follow` cannot
/// mutate a worktree while its branch is being rebased or merged.
struct MergingRunsGuard {
    broker: Arc<Mutex<Broker>>,
    run_ids: Vec<String>,
}

impl MergingRunsGuard {
    fn try_enter(broker: &Arc<Mutex<Broker>>, run_ids: Vec<String>) -> Result<Self, String> {
        let mut guard = broker
            .lock()
            .map_err(|_| "broker lock poisoned".to_owned())?;
        for id in &run_ids {
            if guard.active_runs.contains(id) {
                return Err(format!(
                    "run '{id}' is currently active; wait for it to finish"
                ));
            }
        }
        for id in &run_ids {
            guard.active_runs.insert(id.clone());
        }
        drop(guard);
        Ok(Self {
            broker: Arc::clone(broker),
            run_ids,
        })
    }
}

impl Drop for MergingRunsGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.broker.lock() {
            for id in &self.run_ids {
                guard.active_runs.remove(id);
            }
        }
    }
}

impl Drop for ActiveGroupGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.broker.lock() {
            let registry = match self.kind {
                GroupCancelKind::Goal => &mut guard.active_goals,
                GroupCancelKind::Workflow => &mut guard.active_workflows,
            };
            for key in &self.keys {
                registry.remove(key);
            }
        }
    }
}

/// Clears `quota_refresh_in_flight` when dropped, even if the refresh thread panics.
struct QuotaRefreshGuard {
    broker: Arc<Mutex<Broker>>,
}

impl QuotaRefreshGuard {
    fn new(broker: Arc<Mutex<Broker>>) -> Self {
        Self { broker }
    }
}

impl Drop for QuotaRefreshGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.broker.lock() {
            guard.quota_refresh_in_flight = false;
        }
    }
}

/// Starts the foreground Dingo daemon on `<data_dir>/dingo.sock`.
pub fn run_server(data_dir: &Path) -> Result<(), ServerError> {
    // Capture the build identity before the binary on disk can be replaced.
    let _ = daemon_build_id();
    crate::process::make_room_for_files();
    crate::private_view::never_in_this_process();
    fs::create_dir_all(data_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(data_dir, fs::Permissions::from_mode(0o700));
    }
    let sock_path = socket_path(data_dir);

    if is_daemon_running(data_dir) {
        return Err(ServerError::AlreadyRunning(sock_path));
    }
    #[cfg(unix)]
    if sock_path.exists() {
        let _ = fs::remove_file(&sock_path);
    }

    // Initialize database schema upfront so concurrent readers succeed immediately,
    // and recover any active runs orphaned by an unexpected daemon crash.
    let db_path = data_dir.join("state.db");
    let store = SqliteStore::open(&db_path)?;
    // A `live` approval prompt is bound to a blocked callback in the old process, so it
    // can never be answered after a restart. Expire it first and record why, then let
    // `recover_stale_runs` move the owning run out of `running`.
    let now_ms = crate::clock::now_ms();
    if let Ok(expired) = store.expire_orphaned_runtime_requests(now_ms) {
        for req in &expired {
            record_expired_approval_event(&store, req);
        }
    }
    let last_daemon = crate::orphans::replace_daemon(data_dir);
    let _ = store.recover_stale_runs(last_daemon);
    crate::orphans::end_all(data_dir, last_daemon);
    resume_interrupted_runs(&store, data_dir, now_ms);
    crate::adapter::remove_old_instruction_files();
    crate::browser::end_all(data_dir);
    // Dingo renewed the sign-in of Claude Code itself up to 0.2.0, and kept the result here.
    let _ = fs::remove_file(data_dir.join("claude-oauth-token.json"));
    crate::adapter::kept::nobody_works(data_dir);
    crate::rewind::settle_interrupted_undos(&store);

    let listener = LocalListener::bind(&sock_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600));
    }
    serve_listener(listener, data_dir.to_path_buf(), None)
}

fn spawn_client_writer(mut stream: LocalStream) -> ClientWriter {
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let (tx, rx) = mpsc::sync_channel::<String>(CLIENT_QUEUE_BOUND);
    thread::spawn(move || {
        while let Ok(payload) = rx.recv() {
            if stream.write_all(payload.as_bytes()).is_err() || stream.flush().is_err() {
                break;
            }
        }
    });
    ClientWriter { tx: Arc::new(tx) }
}

const SCHEDULER_POLL_INTERVAL: Duration = Duration::from_secs(30);
/// How often the scheduler looks for an idle project to learn from. Idle windows are hours
/// long, and each look reads every run in the store.
const IDLE_LEARNING_POLL_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// Collects distinct project roots from recent runs, newest first.
fn recent_projects(store: &SqliteStore) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    store
        .list_runs(200)
        .unwrap_or_default()
        .into_iter()
        .map(|run| run.project_root)
        .filter(|root| seen.insert(root.clone()))
        .collect()
}

/// Collects every project with a run on record that has a `.dingo/schedules.toml` file. The copy
/// of a private session can have one from the real folder or from its agent, and starts nothing.
pub(crate) fn discover_scheduled_projects(data_dir: &Path) -> Vec<PathBuf> {
    let Ok(store) = SqliteStore::open(&data_dir.join("state.db")) else {
        return Vec::new();
    };
    let mut projects = store.project_roots().unwrap_or_default();
    projects.retain(|root| {
        root.join(".dingo").join("schedules.toml").is_file()
            && !crate::private_run::is_private_run(Some(data_dir), root)
    });
    projects
}

/// Collects recent projects the daemon may learn from. Bot chat workspaces live inside
/// `data_dir` and are not projects the user can add skills to.
fn discover_learning_projects(data_dir: &Path, store: &SqliteStore) -> Vec<PathBuf> {
    let mut projects = recent_projects(store);
    projects.retain(|root| root.is_dir() && !root.starts_with(data_dir));
    projects
}

/// Starts one background skill scan on its own thread, so a slow model never delays
/// routines. Returns `None` without starting while the daemon has work in progress.
fn spawn_idle_learning(
    data_dir: &Path,
    broker: &Arc<Mutex<Broker>>,
    now_ms: i64,
) -> Option<thread::JoinHandle<()>> {
    if broker.lock().map_or(true, |b| b.is_busy()) {
        return None;
    }
    let data_dir = data_dir.to_path_buf();
    thread::Builder::new()
        .name("dingo-idle-learning".to_owned())
        .spawn(move || {
            let outcome = SqliteStore::open(&data_dir.join("state.db"))
                .map_err(|e| e.to_string())
                .and_then(|store| {
                    let projects = discover_learning_projects(&data_dir, &store);
                    run_due_idle_explore(&store, &data_dir, &projects, None, now_ms)
                });
            if let Err(e) = outcome {
                eprintln!("Idle skill learning: {e}");
            }
        })
        .ok()
}

/// Evaluates all known projects' `.dingo/schedules.toml` jobs at `now_secs` and dispatches
/// any due job directly through the daemon broker. Returns the number of dispatched jobs.
fn run_scheduler_tick(data_dir: &Path, broker: &Arc<Mutex<Broker>>, now_secs: i64) -> usize {
    send_decisions(data_dir, broker);
    resume_waiting_runs(data_dir, broker);
    wake_waiting_runs(data_dir, broker);
    finish_merged_runs(data_dir, broker);
    let dispatched = SqliteStore::open(&data_dir.join("state.db"))
        .and_then(|db| {
            db.dispatch_routines(now_secs, |job| {
                let bot = db.bot_snapshot(&job.bot, None).map_err(|e| e.to_string())?;
                if bot.profile.archived {
                    return Err("Bot archived".into());
                }
                if let Some(root) = &job.project {
                    if !root.is_dir() {
                        return Err("Project unavailable".into());
                    }
                    bot.check_project(root).map_err(|e| e.to_string())?;
                }
                let trigger = if job.project.is_some() {
                    "routine"
                } else {
                    "routine_chat"
                };
                spawn_start_run(
                    data_dir,
                    broker,
                    job.project.clone().unwrap_or_default(),
                    job.prompt.clone().into(),
                    None,
                    None,
                    false,
                    false,
                    None,
                    Some(bot.profile.role),
                    false,
                    None,
                    None,
                    None,
                    Some(job.bot.clone()),
                    Some(trigger.into()),
                    None,
                )
                .map(|(run_id, _)| run_id)
            })
        })
        .unwrap_or_else(|e| {
            eprintln!("Routine scheduler: {e}");
            0
        });
    let projects = discover_scheduled_projects(data_dir);
    if projects.is_empty() {
        return dispatched;
    }
    let start = |project_root: &Path, job: &crate::schedule::Job| {
        crate::private_run::check_side_job(data_dir, project_root, "A scheduled job")?;
        let provider = job
            .provider
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|s| s.parse::<ProviderId>().ok());
        spawn_start_run(
            data_dir,
            broker,
            project_root.to_path_buf(),
            job.prompt.clone().into(),
            provider,
            None,
            false,
            false,
            None,
            job.role.clone(),
            false,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .map(drop)
        .map_err(crate::schedule::StartError::from)
    };
    dispatched + crate::schedule::start_due_jobs(data_dir, &projects, now_secs, start)
}

fn role_overrides_path(data_dir: &Path) -> PathBuf {
    data_dir.join("role-routing.json")
}

/// Loads persisted live role routing overrides from `data_dir/role-routing.json`.
pub fn load_persisted_role_overrides(data_dir: &Path) -> HashMap<String, RoleModelConfig> {
    crate::config::load_persisted_role_overrides(data_dir)
}

fn save_persisted_role_overrides(
    data_dir: &Path,
    overrides: &HashMap<String, RoleModelConfig>,
) -> std::io::Result<()> {
    let path = role_overrides_path(data_dir);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let ordered: std::collections::BTreeMap<&String, &RoleModelConfig> = overrides.iter().collect();
    let json = serde_json::to_string_pretty(&ordered)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let tmp = path.with_extension(format!("json.tmp.{}", uuid::Uuid::new_v4()));
    fs::write(&tmp, json)?;
    if let Err(err) = fs::rename(&tmp, &path) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

fn serve_listener(
    listener: LocalListener,
    data_dir: PathBuf,
    max_connections: Option<usize>,
) -> Result<(), ServerError> {
    let mut initial_broker = Broker::new();
    let role_routing_path = role_overrides_path(&data_dir);
    let raw_had_legacy_keys = fs::read_to_string(&role_routing_path)
        .ok()
        .and_then(|raw| {
            serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&raw).ok()
        })
        .is_some_and(|map| {
            map.keys()
                .any(|k| crate::role_id_for_name(k) != k.trim().to_ascii_lowercase())
        });
    initial_broker.role_overrides = load_persisted_role_overrides(&data_dir);
    if raw_had_legacy_keys {
        let _ = save_persisted_role_overrides(&data_dir, &initial_broker.role_overrides);
    }
    let broker = Arc::new(Mutex::new(initial_broker));
    let mut handled = 0usize;

    if max_connections.is_none() {
        let sched_data_dir = data_dir.clone();
        let sched_broker = Arc::clone(&broker);
        thread::spawn(move || {
            let mut learning: Option<thread::JoinHandle<()>> = None;
            let mut learning_checked = Instant::now();
            loop {
                thread::sleep(SCHEDULER_POLL_INTERVAL);
                let now_ms = crate::clock::now_ms();
                let _ = run_scheduler_tick(&sched_data_dir, &sched_broker, now_ms / 1000);
                if learning_checked.elapsed() >= IDLE_LEARNING_POLL_INTERVAL
                    && learning.as_ref().map_or(true, |scan| scan.is_finished())
                {
                    learning_checked = Instant::now();
                    learning = spawn_idle_learning(&sched_data_dir, &sched_broker, now_ms);
                }
            }
        });

        let (dir, by_itself) = (data_dir.clone(), Arc::clone(&broker));
        crate::adapter::kept::wake_with(move |run_id| wake_or_warn(&dir, &by_itself, run_id));

        let wake_data_dir = data_dir.clone();
        let wake_broker = Arc::clone(&broker);
        thread::spawn(move || {
            resume_waiting_runs(&wake_data_dir, &wake_broker);
            match crate::inbox::list_wake_on_restart_runs(&wake_data_dir) {
                Ok(runs) => {
                    for run_id in runs {
                        wake_or_warn(&wake_data_dir, &wake_broker, &run_id);
                    }
                }
                Err(err) => {
                    eprintln!("dingo: failed to scan pending inbox wakes on startup: {err}")
                }
            }
        });
    }

    loop {
        let mut stream = match listener.accept() {
            Ok(s) => s,
            Err(_) => continue,
        };

        let Some(mut connection_guard) =
            ClientConnectionGuard::try_enter(&broker, MAX_CONNECTED_CLIENTS)
        else {
            if let Ok(line) = serde_json::to_string(&ServerMessage::Error {
                message: format!(
                    "daemon connection limit reached ({MAX_CONNECTED_CLIENTS}); try again later"
                ),
            }) {
                let _ = writeln!(stream, "{line}");
                let _ = stream.flush();
            }
            continue;
        };

        let Ok(writer_stream) = stream.try_clone() else {
            continue;
        };
        let writer = spawn_client_writer(writer_stream);
        connection_guard.writer = Some(writer.clone());
        if let Ok(mut guard) = broker.lock() {
            guard.add_client(writer.clone());
        }

        let client_broker = Arc::clone(&broker);
        let client_data_dir = data_dir.clone();
        let join_handle = thread::spawn(move || {
            let _connection_guard = connection_guard;
            handle_client(stream, writer, &client_data_dir, &client_broker);
        });

        handled += 1;
        if let Some(limit) = max_connections {
            if handled >= limit {
                let _ = join_handle.join();
                break;
            }
        }
    }

    Ok(())
}

fn send_reply(writer: &mut ClientWriter, req_id: Option<&str>, msg: &ServerMessage) {
    let envelope = ServerEnvelope {
        req_id: req_id.map(ToOwned::to_owned),
        protocol_version: PROTOCOL_VERSION,
        schema_version: default_event_schema_version(),
        message: msg.clone(),
    };
    if let Ok(line) = serde_json::to_string(&envelope) {
        let _ = writer.try_send_line(format!("{line}\n"));
    }
}

/// Says how sure Dingo is about text that a private session has accepted.
fn tell_accepted(writer: &mut ClientWriter, req_id: Option<&str>, left: Option<u64>) {
    if let Some(left) = left {
        send_reply(writer, req_id, &ServerMessage::TextAccepted { left });
    }
}

fn build_snapshot(data_dir: &Path, limit: usize, broker: &Arc<Mutex<Broker>>) -> ServerMessage {
    let db_path = data_dir.join("state.db");
    match SqliteStore::open(&db_path).and_then(|store| store.list_runs(limit)) {
        Ok(runs) => {
            let active_run_ids = broker.lock().map(|b| b.active_ids()).unwrap_or_default();
            ServerMessage::Snapshot {
                runs,
                active_run_ids,
            }
        }
        Err(err) => ServerMessage::Error {
            message: err.to_string(),
        },
    }
}

fn handle_client(
    stream: LocalStream,
    mut writer: ClientWriter,
    data_dir: &Path,
    broker: &Arc<Mutex<Broker>>,
) {
    let reader = BufReader::new(stream);

    for line in reader.lines() {
        let Ok(line) = line else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let envelope: ClientEnvelope = match serde_json::from_str(trimmed) {
            Ok(env) => env,
            Err(err) => {
                send_reply(
                    &mut writer,
                    None,
                    &ServerMessage::Error {
                        message: format!("invalid request JSON: {err}"),
                    },
                );
                continue;
            }
        };
        let req_id = envelope.req_id;

        match envelope.request {
            ClientRequest::SessionTool {
                turn,
                name,
                arguments,
            } => {
                let op_guard = match ActiveOpGuard::try_enter(broker) {
                    Ok(g) => g,
                    Err(message) => {
                        send_reply(
                            &mut writer,
                            req_id.as_deref(),
                            &ServerMessage::Error { message },
                        );
                        continue;
                    }
                };
                let live = broker
                    .lock()
                    .map(|b| crate::session_tools::LivePolicyOverrides {
                        mode: b.permission_mode_override,
                        enabled_tools: b.enabled_tools_override.clone(),
                        disabled_tools: b.disabled_tools_override.clone(),
                    })
                    .unwrap_or_else(|_| crate::session_tools::LivePolicyOverrides {
                        mode: Some(PermissionMode::ReadOnly),
                        ..Default::default()
                    });
                let response = match crate::session_tools::call(&turn, &name, &arguments, &live) {
                    Ok(output) => ServerMessage::SessionToolResult { output },
                    Err(message) => ServerMessage::Error { message },
                };
                drop(op_guard);
                send_reply(&mut writer, req_id.as_deref(), &response);
            }
            ClientRequest::Version => {
                let active_runs = broker.lock().map(|b| b.busy_count()).unwrap_or(0);
                send_reply(
                    &mut writer,
                    req_id.as_deref(),
                    &ServerMessage::Version {
                        build_id: daemon_build_id().to_owned(),
                        pid: std::process::id(),
                        active_runs,
                        protocol_version: PROTOCOL_VERSION,
                    },
                );
            }
            ClientRequest::Shutdown => {
                let busy = broker.lock().map(|b| b.is_busy()).unwrap_or(false);
                if busy {
                    send_reply(
                        &mut writer,
                        req_id.as_deref(),
                        &ServerMessage::Error {
                            message:
                                "daemon is busy with active runs or operations; refusing shutdown"
                                    .to_owned(),
                        },
                    );
                } else {
                    send_reply(&mut writer, req_id.as_deref(), &ServerMessage::Pong);
                    thread::sleep(Duration::from_millis(20));
                    #[cfg(unix)]
                    let _ = fs::remove_file(socket_path(data_dir));
                    crate::adapter::kept::end_all();
                    std::process::exit(0);
                }
            }
            ClientRequest::ShutdownIfIdle => {
                let (reply, idle) = shutdown_if_idle_response(broker);
                send_reply(&mut writer, req_id.as_deref(), &reply);
                if idle {
                    thread::sleep(Duration::from_millis(20));
                    #[cfg(unix)]
                    let _ = fs::remove_file(socket_path(data_dir));
                    crate::adapter::kept::end_all();
                    std::process::exit(0);
                }
            }
            ClientRequest::Ping => {
                send_reply(&mut writer, req_id.as_deref(), &ServerMessage::Pong);
            }
            ClientRequest::Snapshot { limit } => {
                let msg = build_snapshot(data_dir, limit.unwrap_or(50), broker);
                send_reply(&mut writer, req_id.as_deref(), &msg);
            }
            ClientRequest::GetEvents { run_id } => {
                let msg = load_events_message(data_dir, &run_id);
                send_reply(&mut writer, req_id.as_deref(), &msg);
            }
            ClientRequest::GetEventsAfter { run_id, after_seq } => {
                let msg = load_events_after_message(data_dir, &run_id, after_seq);
                send_reply(&mut writer, req_id.as_deref(), &msg);
            }
            ClientRequest::GetDiff { run_id } => {
                let msg = load_diff_message(data_dir, &run_id);
                send_reply(&mut writer, req_id.as_deref(), &msg);
            }
            ClientRequest::Start {
                bot_id,
                trigger,
                project_root,
                prompt,
                provider,
                watchdog,
                no_review,
                auto_merge,
                parent_run_id,
                role_name,
                isolated_worktree,
                model,
                effort,
                soul,
                meeting_draft,
            } => match spawn_start_run(
                data_dir,
                broker,
                project_root,
                prompt,
                provider,
                watchdog,
                no_review,
                auto_merge,
                parent_run_id,
                role_name,
                isolated_worktree,
                model,
                effort,
                soul,
                bot_id,
                trigger,
                meeting_draft,
            ) {
                Ok((run_id, left)) => {
                    tell_accepted(&mut writer, req_id.as_deref(), left);
                    send_reply(
                        &mut writer,
                        req_id.as_deref(),
                        &ServerMessage::Started { run_id },
                    );
                }
                Err(err) => send_reply(
                    &mut writer,
                    req_id.as_deref(),
                    &ServerMessage::Error { message: err },
                ),
            },
            ClientRequest::FollowOnce {
                run_id,
                message_id,
                prompt,
                no_review,
                written_ms,
            } => {
                let prompt = prompt.written_at(written_ms);
                let result = (|| -> Result<Option<u64>, String> {
                    let db =
                        SqliteStore::open(&data_dir.join("state.db")).map_err(|e| e.to_string())?;
                    let resolved_id = db
                        .find_run_by_prefix(&run_id)
                        .map_err(|e| e.to_string())?
                        .ok_or_else(|| format!("run '{run_id}' not found"))?
                        .id;
                    match db
                        .claim_follow(&resolved_id, &message_id)
                        .map_err(|e| e.to_string())?
                    {
                        Some(true) => return Ok(None),
                        Some(false) => return Err("Delivery pending confirmation".into()),
                        None => {}
                    }
                    let result =
                        spawn_follow_run(data_dir, broker, &resolved_id, prompt, no_review);
                    if let Err(err) = db.finish_follow(&resolved_id, &message_id, result.is_ok()) {
                        if result.is_ok() {
                            eprintln!(
                                "dingo: failed to confirm follow receipt {message_id} for {resolved_id}: {err}"
                            );
                        } else {
                            return result;
                        }
                    }
                    result
                })();
                match result {
                    Ok(left) => tell_accepted(&mut writer, req_id.as_deref(), left),
                    Err(message) => send_reply(
                        &mut writer,
                        req_id.as_deref(),
                        &ServerMessage::Error { message },
                    ),
                }
            }
            ClientRequest::Follow {
                run_id,
                prompt,
                no_review,
            } => match spawn_follow_run(data_dir, broker, &run_id, prompt, no_review) {
                Ok(left) => tell_accepted(&mut writer, req_id.as_deref(), left),
                Err(message) => send_reply(
                    &mut writer,
                    req_id.as_deref(),
                    &ServerMessage::Error { message },
                ),
            },
            ClientRequest::Merge { run_id, squash } => {
                let msg = execute_merge(data_dir, broker, &run_id, squash);
                send_reply(&mut writer, req_id.as_deref(), &msg);
            }
            ClientRequest::MergeQueue { squash } => {
                if let Err(message) = execute_merge_queue(data_dir, broker, squash, None) {
                    send_reply(
                        &mut writer,
                        req_id.as_deref(),
                        &ServerMessage::Error { message },
                    );
                }
            }
            ClientRequest::MergeSelected { squash, run_ids } => {
                if let Err(message) = execute_merge_queue(data_dir, broker, squash, Some(run_ids)) {
                    send_reply(
                        &mut writer,
                        req_id.as_deref(),
                        &ServerMessage::Error { message },
                    );
                }
            }
            ClientRequest::MergeQueuePreview => match collect_merge_candidates(data_dir, broker) {
                Ok(candidates) => send_reply(
                    &mut writer,
                    req_id.as_deref(),
                    &ServerMessage::MergeQueuePreview { candidates },
                ),
                Err(message) => send_reply(
                    &mut writer,
                    req_id.as_deref(),
                    &ServerMessage::Error { message },
                ),
            },
            ClientRequest::Compact { run_id } => {
                if let Err(message) = execute_compact(data_dir, broker, &run_id) {
                    send_reply(
                        &mut writer,
                        req_id.as_deref(),
                        &ServerMessage::Error { message },
                    );
                }
            }
            ClientRequest::TakeBack(ask) => {
                let changed = execute_take_back(data_dir, broker, &ask);
                let changed = changed.map(|(run_id, marker, left)| {
                    tell_accepted(&mut writer, req_id.as_deref(), left);
                    (run_id, marker)
                });
                reply_conversation_changed(data_dir, broker, &mut writer, &req_id, changed);
            }
            ClientRequest::BringBack { run_id, marker } => {
                let changed = execute_bring_back(data_dir, broker, &run_id, marker);
                reply_conversation_changed(data_dir, broker, &mut writer, &req_id, changed);
            }
            ClientRequest::Rewind {
                run_id,
                steps,
                revert_files,
            } => {
                if let Err(message) = execute_rewind(data_dir, broker, &run_id, |store, run| {
                    crate::rewind::rewind_run_with_options(
                        store,
                        &run.id,
                        steps.max(1),
                        revert_files,
                    )
                }) {
                    send_reply(
                        &mut writer,
                        req_id.as_deref(),
                        &ServerMessage::Error { message },
                    );
                }
            }
            ClientRequest::Cancel { run_id } => {
                if let Err(message) = execute_cancel(data_dir, broker, &run_id) {
                    send_reply(
                        &mut writer,
                        req_id.as_deref(),
                        &ServerMessage::Error { message },
                    );
                }
            }
            ClientRequest::DeleteRun { run_id, force } => {
                if let Err(message) = execute_delete(data_dir, broker, &run_id, force) {
                    send_reply(
                        &mut writer,
                        req_id.as_deref(),
                        &ServerMessage::Error { message },
                    );
                }
            }
            ClientRequest::Approve {
                request_id,
                approved,
            } => {
                if let Err(message) = execute_approve(data_dir, broker, &request_id, approved) {
                    send_reply(
                        &mut writer,
                        req_id.as_deref(),
                        &ServerMessage::Error { message },
                    );
                }
            }
            ClientRequest::SetPermissionMode { mode } => {
                if let Ok(mut b) = broker.lock() {
                    b.permission_mode_override = Some(mode);
                    b.broadcast(&ServerMessage::PermissionModeChanged { mode });
                }
                crate::adapter::kept::limit_to(match mode {
                    PermissionMode::ReadOnly => crate::providers::modes::Mode::Plan,
                    PermissionMode::Ask => crate::providers::modes::Mode::Ask,
                    PermissionMode::Auto => crate::providers::modes::Mode::Full,
                });
            }
            ClientRequest::SetRunModel {
                run_id,
                provider,
                model,
            } => {
                if let Err(message) = update_run_routing(data_dir, broker, &run_id, |route| {
                    route.provider = Some(provider);
                    route.model = model.map(|m| m.trim().to_owned()).filter(|m| !m.is_empty());
                }) {
                    send_reply(
                        &mut writer,
                        req_id.as_deref(),
                        &ServerMessage::Error { message },
                    );
                }
            }
            ClientRequest::SetRunEffort { run_id, effort } => {
                if let Err(message) =
                    update_run_routing(data_dir, broker, &run_id, |route| route.effort = effort)
                {
                    send_reply(
                        &mut writer,
                        req_id.as_deref(),
                        &ServerMessage::Error { message },
                    );
                }
            }
            ClientRequest::SetRoleModel {
                role,
                provider,
                model,
            } => {
                let role_key = crate::role_id_for_name(&role).to_ascii_lowercase();
                if role_key.is_empty() {
                    send_reply(
                        &mut writer,
                        req_id.as_deref(),
                        &ServerMessage::Error {
                            message: "role name cannot be empty".to_owned(),
                        },
                    );
                } else if let Ok(mut b) = broker.lock() {
                    // Keep a live per-role effort override set earlier via `/effort <level> <role>`.
                    let effort = b.role_overrides.get(&role_key).and_then(|ov| ov.effort);
                    b.role_overrides.insert(
                        role_key.clone(),
                        RoleModelConfig {
                            provider,
                            model: model.clone(),
                            effort,
                        },
                    );
                    let _ = save_persisted_role_overrides(data_dir, &b.role_overrides);
                    b.broadcast(&ServerMessage::RoleModelChanged {
                        role: role_key,
                        provider,
                        model,
                    });
                }
            }
            ClientRequest::Fork { run_id } => {
                if let Err(message) = execute_fork(data_dir, broker, &run_id) {
                    send_reply(
                        &mut writer,
                        req_id.as_deref(),
                        &ServerMessage::Error { message },
                    );
                }
            }
            ClientRequest::Search { query, limit } => {
                let msg = load_search_message(data_dir, &query, limit.unwrap_or(20));
                send_reply(&mut writer, req_id.as_deref(), &msg);
            }
            ClientRequest::Rename { run_id, name } => {
                if let Err(message) = execute_rename(data_dir, broker, &run_id, &name) {
                    send_reply(
                        &mut writer,
                        req_id.as_deref(),
                        &ServerMessage::Error { message },
                    );
                }
            }
            ClientRequest::RunWorkflow {
                project_root,
                workflow_name,
                task,
                parent_run_id,
                models,
            } => {
                if let Err(message) = spawn_workflow_run(
                    data_dir,
                    broker,
                    project_root,
                    workflow_name,
                    task,
                    parent_run_id,
                    &models,
                ) {
                    send_reply(
                        &mut writer,
                        req_id.as_deref(),
                        &ServerMessage::Error { message },
                    );
                }
            }
            ClientRequest::RetryWorkflowStep {
                run_id,
                step_id,
                project_root,
            } => {
                if let Err(message) = spawn_retry_workflow_step(
                    data_dir,
                    broker,
                    &run_id,
                    &step_id,
                    project_root.as_deref(),
                ) {
                    send_reply(
                        &mut writer,
                        req_id.as_deref(),
                        &ServerMessage::Error { message },
                    );
                }
            }
            ClientRequest::RunGoal {
                project_root,
                goal,
                verify_command,
                allow_no_verify,
                max_iterations,
                parent_run_id,
                provider,
                model,
            } => {
                if let Err(message) = spawn_goal_run(
                    data_dir,
                    broker,
                    project_root,
                    goal,
                    verify_command,
                    allow_no_verify,
                    max_iterations,
                    parent_run_id,
                    provider,
                    model,
                ) {
                    send_reply(
                        &mut writer,
                        req_id.as_deref(),
                        &ServerMessage::Error { message },
                    );
                }
            }
            ClientRequest::GetTodos { run_id } => match execute_get_todos(data_dir, &run_id) {
                Ok((resolved_run_id, items)) => {
                    send_reply(
                        &mut writer,
                        req_id.as_deref(),
                        &ServerMessage::Todos {
                            run_id: resolved_run_id,
                            items,
                        },
                    );
                }
                Err(message) => {
                    send_reply(
                        &mut writer,
                        req_id.as_deref(),
                        &ServerMessage::Error { message },
                    );
                }
            },
            ClientRequest::ListCheckpoints { run_id } => {
                match execute_list_checkpoints(data_dir, &run_id) {
                    Ok((resolved_run_id, items)) => send_reply(
                        &mut writer,
                        req_id.as_deref(),
                        &ServerMessage::Checkpoints {
                            run_id: resolved_run_id,
                            items,
                        },
                    ),
                    Err(message) => send_reply(
                        &mut writer,
                        req_id.as_deref(),
                        &ServerMessage::Error { message },
                    ),
                }
            }
            ClientRequest::SearchMemory {
                project_root,
                query,
                kind,
                limit,
            } => match execute_search_memory(data_dir, &project_root, query, kind, limit) {
                Ok(msg) => send_reply(&mut writer, req_id.as_deref(), &msg),
                Err(message) => send_reply(
                    &mut writer,
                    req_id.as_deref(),
                    &ServerMessage::Error { message },
                ),
            },
            ClientRequest::AddMemory {
                project_root,
                run_id,
                kind,
                title,
                body,
                tags,
                pinned,
            } => match execute_add_memory(
                data_dir,
                &project_root,
                run_id,
                kind,
                &title,
                &body,
                &tags,
                pinned,
            ) {
                Ok(entry) => send_reply(
                    &mut writer,
                    req_id.as_deref(),
                    &ServerMessage::MemorySaved { entry },
                ),
                Err(message) => send_reply(
                    &mut writer,
                    req_id.as_deref(),
                    &ServerMessage::Error { message },
                ),
            },
            ClientRequest::CaptureHandoff { run_id } => {
                match execute_capture_handoff(data_dir, &run_id) {
                    Ok(entry) => send_reply(
                        &mut writer,
                        req_id.as_deref(),
                        &ServerMessage::MemorySaved { entry },
                    ),
                    Err(message) => send_reply(
                        &mut writer,
                        req_id.as_deref(),
                        &ServerMessage::Error { message },
                    ),
                }
            }
            ClientRequest::GetUsage {
                scope,
                run_id,
                project_root,
            } => match execute_get_usage(data_dir, scope, run_id.as_deref(), &project_root) {
                Ok(rows) => {
                    send_reply(
                        &mut writer,
                        req_id.as_deref(),
                        &ServerMessage::Usage { scope, rows },
                    );
                }
                Err(message) => {
                    send_reply(
                        &mut writer,
                        req_id.as_deref(),
                        &ServerMessage::Error { message },
                    );
                }
            },
            ClientRequest::GetQuota { refresh } => {
                handle_get_quota(data_dir, broker, &mut writer, req_id.as_deref(), refresh);
            }
            ClientRequest::SetCompactThreshold { threshold_pct } => {
                let applied = apply_compact_threshold(broker, threshold_pct);
                send_reply(
                    &mut writer,
                    req_id.as_deref(),
                    &ServerMessage::CompactThresholdChanged {
                        threshold_pct: applied,
                    },
                );
            }
            ClientRequest::SetEffort { effort, role } => {
                let role_key = role
                    .as_deref()
                    .map(|r| crate::role_id_for_name(r).to_ascii_lowercase())
                    .filter(|r| !r.is_empty());
                if let Ok(mut b) = broker.lock() {
                    match &role_key {
                        Some(key) => {
                            b.role_overrides.entry(key.clone()).or_default().effort = effort;
                        }
                        None => {
                            // A global change supersedes earlier per-role effort overrides.
                            b.effort_override = effort;
                            for ov in b.role_overrides.values_mut() {
                                ov.effort = None;
                            }
                        }
                    }
                    let _ = save_persisted_role_overrides(data_dir, &b.role_overrides);
                    b.broadcast(&ServerMessage::EffortChanged {
                        effort,
                        role: role_key.clone(),
                    });
                }
                send_reply(
                    &mut writer,
                    req_id.as_deref(),
                    &ServerMessage::EffortChanged {
                        effort,
                        role: role_key,
                    },
                );
            }
            ClientRequest::GetCommits { run_id, limit } => {
                let msg = load_commits_message(data_dir, &run_id, limit.unwrap_or(20));
                send_reply(&mut writer, req_id.as_deref(), &msg);
            }
            ClientRequest::ReplyDecision { id, reply } => {
                let saved = SqliteStore::open(&data_dir.join("state.db"))
                    .and_then(|store| store.reply_decision(id, &reply, now_ms()));
                let response = match saved {
                    Ok(left) => {
                        tell_accepted(&mut writer, req_id.as_deref(), left);
                        send_decisions(data_dir, broker);
                        ServerMessage::Pong
                    }
                    Err(err) => ServerMessage::Error {
                        message: err.to_string(),
                    },
                };
                send_reply(&mut writer, req_id.as_deref(), &response);
            }
            ClientRequest::SetWatchdogEnabled { enabled } => {
                if let Ok(mut b) = broker.lock() {
                    b.watchdog_disabled = !enabled;
                }
                send_reply(&mut writer, req_id.as_deref(), &ServerMessage::Pong);
            }
            ClientRequest::SetToolProfile {
                enabled_tools,
                disabled_tools,
            } => {
                if let Ok(mut b) = broker.lock() {
                    b.enabled_tools_override = enabled_tools;
                    b.disabled_tools_override = disabled_tools;
                }
                send_reply(&mut writer, req_id.as_deref(), &ServerMessage::Pong);
            }
        }
    }
}

fn load_commits_message(data_dir: &Path, run_id: &str, limit: usize) -> ServerMessage {
    let store = match SqliteStore::open(&data_dir.join("state.db")) {
        Ok(s) => s,
        Err(err) => {
            return ServerMessage::Error {
                message: err.to_string(),
            }
        }
    };
    let run = match store.find_run_by_prefix(run_id) {
        Ok(Some(r)) => r,
        Ok(None) => {
            return ServerMessage::Error {
                message: format!("run '{run_id}' not found"),
            }
        }
        Err(err) => {
            return ServerMessage::Error {
                message: err.to_string(),
            }
        }
    };
    let dir = run
        .worktree_path
        .as_deref()
        .filter(|p| p.exists())
        .unwrap_or(&run.project_root);
    let capped = limit.clamp(1, 50);
    let count_arg = format!("-n{capped}");
    let log = ["log", &count_arg, "--stat", "--decorate", "--oneline"];
    let out = crate::git::command(dir, &log).and_then(|mut git| git.output());
    let commits = match out {
        Ok(output) if output.status.success() => {
            let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            if text.is_empty() {
                "(no commits)".to_owned()
            } else {
                text
            }
        }
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            format!("(git log failed: {stderr})")
        }
        Err(err) => format!("(git unavailable: {err})"),
    };
    ServerMessage::Commits {
        run_id: run.id,
        commits,
    }
}

const QUOTA_CACHE_TTL_MS: i64 = 90_000;

fn handle_get_quota(
    data_dir: &Path,
    broker: &Arc<Mutex<Broker>>,
    writer: &mut ClientWriter,
    req_id: Option<&str>,
    refresh: bool,
) {
    let now = now_ms();
    let mut should_spawn = false;
    let mut cached_reply = None;

    if let Ok(mut b) = broker.lock() {
        if !refresh {
            if let Some(ref cached) = b.cached_quota {
                if now.saturating_sub(cached.fetched_at_ms) < QUOTA_CACHE_TTL_MS
                    || b.quota_refresh_in_flight
                {
                    cached_reply = Some(cached.clone());
                }
            }
        }
        if cached_reply.is_none() && !b.quota_refresh_in_flight {
            b.quota_refresh_in_flight = true;
            should_spawn = true;
        }
    }

    if let Some(snapshot) = cached_reply {
        send_reply(writer, req_id, &ServerMessage::Quota { snapshot });
        return;
    }

    if !should_spawn {
        return;
    }

    let thread_data_dir = data_dir.to_path_buf();
    let thread_broker = Arc::clone(broker);
    let refresh_guard = QuotaRefreshGuard::new(Arc::clone(&thread_broker));
    thread::spawn(move || {
        let _refresh_guard = refresh_guard;
        let store_res = SqliteStore::open(&thread_data_dir.join("state.db"));
        match store_res {
            Ok(store) => {
                let snapshot = collect_quota_snapshot(&store);
                if let Ok(mut b) = thread_broker.lock() {
                    b.cached_quota = Some(snapshot.clone());
                    b.broadcast(&ServerMessage::Quota { snapshot });
                }
            }
            Err(err) => {
                if let Ok(mut b) = thread_broker.lock() {
                    b.broadcast(&ServerMessage::Error {
                        message: err.to_string(),
                    });
                }
            }
        }
    });
}

/// Builds the reply for `ShutdownIfIdle`: `Pong` with `idle == true` when the
/// broker has no active runs or operations, otherwise an `Error` with `idle == false`.
fn shutdown_if_idle_response(broker: &Arc<Mutex<Broker>>) -> (ServerMessage, bool) {
    let idle = broker.lock().map(|b| !b.is_busy()).unwrap_or(false);
    if idle {
        (ServerMessage::Pong, true)
    } else {
        (
            ServerMessage::Error {
                message: "daemon is busy with active runs or operations; refusing shutdown"
                    .to_owned(),
            },
            false,
        )
    }
}

/// Clamps and stores a runtime auto-compaction threshold override, then broadcasts it.
/// The percentage from Settings, or the one of the configuration while nothing is chosen there.
fn compact_percent(data_dir: &Path, project_root: &Path, configured: u8) -> u8 {
    let project = crate::store::canonical_project_key(project_root);
    crate::features::Features::load(data_dir)
        .ok()
        .and_then(|features| features.compact_percent(Some(&project)))
        .unwrap_or(configured)
}

fn apply_compact_threshold(broker: &Arc<Mutex<Broker>>, threshold_pct: u8) -> u8 {
    let clamped = crate::config::clamp_auto_compact_threshold_pct(threshold_pct);
    if let Ok(mut b) = broker.lock() {
        b.compact_threshold_override = Some(clamped);
        b.broadcast(&ServerMessage::CompactThresholdChanged {
            threshold_pct: clamped,
        });
    }
    clamped
}

fn execute_rename(
    data_dir: &Path,
    broker: &Arc<Mutex<Broker>>,
    run_id: &str,
    name: &str,
) -> Result<(), String> {
    let store = SqliteStore::open(&data_dir.join("state.db")).map_err(|err| err.to_string())?;
    let updated = store
        .rename_run(run_id, name)
        .map_err(|err| err.to_string())?;
    let display = updated.display_name();

    if let Ok(mut b) = broker.lock() {
        b.broadcast(&ServerMessage::Renamed {
            run_id: updated.id,
            name: display,
        });
    }
    let snapshot = build_snapshot(data_dir, 50, broker);
    if let Ok(mut b) = broker.lock() {
        b.broadcast(&snapshot);
    }
    Ok(())
}

fn load_search_message(data_dir: &Path, query: &str, limit: usize) -> ServerMessage {
    let db_path = data_dir.join("state.db");
    let store = match SqliteStore::open(&db_path) {
        Ok(s) => s,
        Err(err) => {
            return ServerMessage::Error {
                message: err.to_string(),
            }
        }
    };
    match store.search_runs(query, limit) {
        Ok(runs) => ServerMessage::SearchResults {
            query: query.to_owned(),
            runs,
        },
        Err(err) => ServerMessage::Error {
            message: err.to_string(),
        },
    }
}

fn execute_fork(data_dir: &Path, broker: &Arc<Mutex<Broker>>, run_id: &str) -> Result<(), String> {
    let store = SqliteStore::open(&data_dir.join("state.db")).map_err(|err| err.to_string())?;
    let source = store
        .find_run_by_prefix(run_id)
        .map_err(|err| err.to_string())?
        .ok_or_else(|| format!("run '{run_id}' not found"))?;
    let forked = store
        .fork_run(&source.id, None)
        .map_err(|err| err.to_string())?;

    if let Ok(mut b) = broker.lock() {
        b.broadcast(&ServerMessage::Forked {
            source_run_id: source.id,
            new_run: forked,
        });
    }
    let snapshot = build_snapshot(data_dir, 50, broker);
    if let Ok(mut b) = broker.lock() {
        b.broadcast(&snapshot);
    }
    Ok(())
}

fn load_events_message(data_dir: &Path, run_id: &str) -> ServerMessage {
    let db_path = data_dir.join("state.db");
    let store = match SqliteStore::open(&db_path) {
        Ok(s) => s,
        Err(err) => {
            return ServerMessage::Error {
                message: err.to_string(),
            }
        }
    };

    let run = match store.find_run_by_prefix(run_id) {
        Ok(Some(r)) => r,
        Ok(None) => {
            return ServerMessage::Error {
                message: format!("run '{run_id}' not found"),
            }
        }
        Err(err) => {
            return ServerMessage::Error {
                message: err.to_string(),
            }
        }
    };

    match (
        store.list_events(&run.id),
        store.list_verifications(&run.id),
    ) {
        (Ok(events), Ok(verifications)) => ServerMessage::Events {
            run_id: run.id,
            events,
            verifications,
        },
        (Err(err), _) | (_, Err(err)) => ServerMessage::Error {
            message: err.to_string(),
        },
    }
}

fn load_events_after_message(data_dir: &Path, run_id: &str, after_seq: i64) -> ServerMessage {
    let db_path = data_dir.join("state.db");
    let store = match SqliteStore::open(&db_path) {
        Ok(s) => s,
        Err(err) => {
            return ServerMessage::Error {
                message: err.to_string(),
            }
        }
    };

    let run = match store.find_run_by_prefix(run_id) {
        Ok(Some(r)) => r,
        Ok(None) => {
            return ServerMessage::Error {
                message: format!("run '{run_id}' not found"),
            }
        }
        Err(err) => {
            return ServerMessage::Error {
                message: err.to_string(),
            }
        }
    };

    match (
        store.list_events_after(&run.id, after_seq),
        store.list_verifications(&run.id),
    ) {
        (Ok(events), Ok(verifications)) => ServerMessage::Events {
            run_id: run.id,
            events,
            verifications,
        },
        (Err(err), _) | (_, Err(err)) => ServerMessage::Error {
            message: err.to_string(),
        },
    }
}

fn load_diff_message(data_dir: &Path, run_id: &str) -> ServerMessage {
    let db_path = data_dir.join("state.db");
    let store = match SqliteStore::open(&db_path) {
        Ok(s) => s,
        Err(err) => {
            return ServerMessage::Error {
                message: err.to_string(),
            }
        }
    };

    let run = match store.find_run_by_prefix(run_id) {
        Ok(Some(r)) => r,
        Ok(None) => {
            return ServerMessage::Error {
                message: format!("run '{run_id}' not found"),
            }
        }
        Err(err) => {
            return ServerMessage::Error {
                message: err.to_string(),
            }
        }
    };

    let diff = match (run.base_branch.as_deref(), run.branch_name.as_deref()) {
        (Some(base), Some(branch)) => {
            match diff_worktree_branch(&run.project_root, base, branch, false) {
                Ok(text) => text,
                Err(err) => {
                    return ServerMessage::Error {
                        message: err.to_string(),
                    }
                }
            }
        }
        _ => String::new(),
    };

    ServerMessage::Diff {
        run_id: run.id,
        diff,
    }
}

/// Effort for `role_name` at run start: live per-role / global `/effort` overrides held by the
/// broker, then `.dingo/config.toml`. Resolved per run so one run's override never leaks into
/// another through process state.
fn live_effort_for_role(
    broker: &Arc<Mutex<Broker>>,
    project_root: &Path,
    role_name: &str,
) -> Option<EffortLevel> {
    let config = ProjectConfig::load_from_dir(project_root)
        .ok()
        .flatten()
        .unwrap_or_default();
    let (overrides, live) = broker
        .lock()
        .map(|b| (b.role_overrides.clone(), b.effort_override))
        .unwrap_or_default();
    resolve_effort_with_overrides(&config, &overrides, live, role_name)
}

fn resolve_role_backend(
    config: &ProjectConfig,
    project_root: &Path,
    overrides: &HashMap<String, RoleModelConfig>,
    role_name: &str,
) -> (ProviderId, Option<String>) {
    crate::config::resolve_role_with_overrides(config, project_root, overrides, role_name)
}

/// Applies an explicit `--model` override over a resolved role model.
///
/// A non-empty override always wins; blank or absent input leaves the resolved
/// model untouched.
fn apply_model_override(resolved: Option<String>, model: Option<&str>) -> Option<String> {
    match model.map(str::trim).filter(|m| !m.is_empty()) {
        Some(override_model) => Some(override_model.to_owned()),
        None => resolved,
    }
}

#[allow(clippy::too_many_arguments)]
fn prepare_start_run_options(
    data_dir: &Path,
    broker: &Arc<Mutex<Broker>>,
    project_root: PathBuf,
    prompt: UserText,
    provider: Option<ProviderId>,
    watchdog: Option<ProviderId>,
    no_review: bool,
    auto_merge: bool,
    parent_run_id: Option<String>,
    role_name: Option<String>,
    isolated_worktree: bool,
    model: Option<String>,
    soul: Option<String>,
) -> Result<(RunOptions, Option<String>, Option<String>), String> {
    // If this run is a child subagent spawned from inside a parent's worktree, inherit the
    // parent's canonical `project_root` so project-scoped TUI views always display it, and
    // derive the child actor from the parent's persisted identity (never inheriting Admin).
    let (project_root, parent_run_id, actor) = if let Some(pid) = parent_run_id {
        let parent = SqliteStore::open(&data_dir.join("state.db"))
            .and_then(|store| store.find_run_by_prefix(&pid))
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("parent run '{pid}' not found"))?;
        let actor = ActorContext::child_of(&ActorContext::from_run(&parent));
        (parent.project_root, Some(parent.id), actor)
    } else {
        (project_root, None, ActorContext::user())
    };

    let config =
        ProjectConfig::load_for_new_run(&project_root, data_dir).map_err(|e| e.to_string())?;

    let active_role = role_name
        .map(|name| crate::role_id_for_name(&name))
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "alpha".to_owned());
    let role_summary = load_role_summary(&project_root, &active_role);
    let selected_soul = crate::souls::resolve_soul_selection(
        &project_root,
        soul.as_deref(),
        role_summary
            .as_ref()
            .and_then(|role| role.default_soul.as_deref()),
    )?;
    let mut policy = load_role_permission_policy(&project_root, data_dir, &active_role);
    let role_limit = role_mode_limit(&project_root, &active_role);
    let (role_overrides, watchdog_disabled) = if let Ok(b) = broker.lock() {
        b.apply_policy(&mut policy, role_limit);
        (b.role_overrides.clone(), b.watchdog_disabled)
    } else {
        (HashMap::new(), false)
    };

    let (role_provider, mut provider_model) =
        resolve_role_backend(&config, &project_root, &role_overrides, &active_role);
    let active_provider = provider.unwrap_or(role_provider);
    if provider.is_some_and(|w| w != role_provider) {
        provider_model = None;
    }
    provider_model = apply_model_override(provider_model, model.as_deref());

    let (rev_role_provider, watchdog_model) =
        resolve_role_backend(&config, &project_root, &role_overrides, "watchdog");
    let active_watchdog = if no_review || watchdog_disabled {
        None
    } else if let Some(explicit) = watchdog {
        Some(explicit)
    } else if crate::workspace::detect_git_repo(&project_root).is_none() {
        None
    } else {
        Some(rev_role_provider)
    };
    let merge_policy = if auto_merge {
        MergePolicy::AutoMerge
    } else {
        MergePolicy::ManualApproval
    };

    let cancel_flag = Arc::new(AtomicBool::new(false));
    let approval_handler = make_approval_handler(
        data_dir.to_path_buf(),
        Arc::clone(broker),
        Arc::clone(&cancel_flag),
    );
    let role_instructions = load_run_role_instructions(&project_root, &active_role);
    let role_instructions =
        crate::souls::apply_soul_to_instructions(role_instructions, selected_soul.as_ref());
    let options = RunOptions {
        actor,
        role_instructions,
        watchdog_instructions: load_role_instructions(&project_root, "watchdog"),
        project_root,
        data_dir: data_dir.to_path_buf(),
        prompt,
        provider: active_provider,
        watchdog: active_watchdog,
        merge_policy,
        isolated_worktree,
        max_retries: config.defaults.max_retries,
        max_tool_calls: config.defaults.max_tool_calls,
        verify: config.verify,
        parent_run_id,
        role_name: active_role,
        cancel_flag: Some(cancel_flag),
        permission_policy: policy,
        approval_handler: Some(approval_handler),
    };
    Ok((options, provider_model, watchdog_model))
}

/// Bounds the live payload of a progress event before it reaches socket clients.
///
/// Persistence keeps the complete tool output; only the broadcast is clipped so a
/// multi-megabyte result cannot stall a slow client writer.
fn bound_progress_for_wire(mut progress: RunProgress) -> RunProgress {
    if let RunProgress::Agent {
        event: AgentEvent::ToolResult { output, .. },
        ..
    } = &mut progress
    {
        let max = crate::output_spill::DEFAULT_WIRE_LIMIT_BYTES;
        *output = match crate::private_run::is_private() {
            true => crate::output_spill::truncate_between_words(output, max),
            false => crate::output_spill::truncate_wire_payload(output, max).0,
        };
    }
    progress
}

fn is_wakeable_parent_status(status: RunStatus) -> bool {
    matches!(status, RunStatus::Completed | RunStatus::ReadyForMerge)
}

/// Prefix of the inbox message that tells a session it was cut off.
const INTERRUPTED: &str = "interrupted-";
/// The message that lets a waiting run go on.
/// What a session reads that was cut off.
const GO_ON: &str = "You were cut off while you were working, and go on now. The last step may be done, half done or not started: look before you repeat anything that has an effect outside this workspace. Then go on with the task.";
/// How the note about it starts in the chat.
const INTERRUPTED_NOTE: &str = "[interrupted]";
/// After this long the user has moved on, and a session that starts by itself surprises them.
const RESUME_WITHIN_MS: i64 = 60 * 60 * 1000;

/// Lets sessions go on that were working when Dingo stopped: what the user started, and the
/// subagents. A session that is cut off again before the user wrote anything stays as it is, since
/// it may be what stops Dingo. A subagent has [`MAX_RESUMES`] tries.
fn resume_interrupted_runs(store: &SqliteStore, data_dir: &Path, now: i64) {
    let on = crate::features::Features::load(data_dir)
        .is_ok_and(|features| features.enabled(crate::features::RESUME, None));
    if !on {
        return;
    }
    let mut runs = store.list_runs(200).unwrap_or_default();
    runs.retain(|run| {
        let cut_off = run.status == RunStatus::Failed
            && run.error.as_deref().is_some_and(|error| {
                error.starts_with("crash recovery") || error == "interrupted by daemon restart"
            })
            && !is_stopped(run);
        let recent = store
            .last_heartbeat(&run.id)
            .ok()
            .flatten()
            .is_some_and(|beat| now.saturating_sub(beat) < RESUME_WITHIN_MS);
        cut_off && recent
    });
    // A lead hears which of its subagents go on.
    let (children, leads): (Vec<_>, Vec<_>) = runs
        .into_iter()
        .partition(|run| run.parent_run_id.is_some());
    for run in children {
        if resume_subagent(store, data_dir, &run, now) {
            continue;
        }
        // A lead that ended its turn to wait for this subagent would wait for good.
        let waits = (run.parent_run_id.as_deref())
            .and_then(|parent| store.get_run(parent).ok().flatten())
            .is_some_and(|lead| is_wakeable_parent_status(lead.status));
        if waits {
            let _ = crate::parent_notify::notify_parent_of_child_terminal(store, data_dir, &run);
        }
    }
    for run in leads {
        if !matches!(run.trigger.as_deref(), None | Some("user" | "bot_chat")) {
            continue;
        }
        let events = store.list_events(&run.id).unwrap_or_default();
        let since_user = events
            .iter()
            .rev()
            .take_while(|event| event.role != "user")
            .filter_map(|event| match &event.event {
                AgentEvent::TextDelta { text } if event.role == "system" => Some(text),
                _ => None,
            });
        if { since_user }.any(|text| text.starts_with(INTERRUPTED_NOTE)) {
            continue;
        }
        let children = store.list_children(&run.id).unwrap_or_default();
        let names = |picked: &dyn Fn(&RunRecord) -> bool| {
            let picked = children.iter().filter(|child| picked(child));
            let names = picked.map(|child| {
                let id: String = child.id.chars().take(8).collect();
                format!("{} ({id})", child.display_name())
            });
            names.collect::<Vec<_>>().join(", ")
        };
        let ended = names(&|child| {
            child.status == RunStatus::Failed && child.updated_at_ms >= run.updated_at_ms - 5000
        });
        let going_on = names(&|child| child.status == RunStatus::Waiting);
        let mut body = GO_ON.to_owned();
        if !going_on.is_empty() {
            body.push_str(&format!(
                " These subagents go on by themselves, in their own sessions. Do not start their work again, and wait for their results: {going_on}."
            ));
        }
        if !ended.is_empty() {
            body.push_str(&format!(
                " These subagents stopped too and do not go on by themselves: {ended}."
            ));
        }
        let queued = crate::inbox::enqueue_message(
            data_dir,
            &run.id,
            &format!("{INTERRUPTED}{now}"),
            crate::inbox::DeliveryLane::Steer,
            &body,
            true,
            now,
        );
        if queued.is_ok() {
            note_interruption(store, &run.id);
        }
    }
}

fn note_interruption(store: &SqliteStore, run_id: &str) {
    if let Ok(seq) = store.next_event_seq(run_id) {
        let text = format!(
            "{INTERRUPTED_NOTE} Dingo stopped while this session was working. It goes on now."
        );
        let _ = store.append_event(run_id, seq, "system", &AgentEvent::TextDelta { text });
    }
}

/// Whether the user or Alpha ended this work.
fn is_stopped(run: &RunRecord) -> bool {
    run.status == RunStatus::Cancelled
        || (run.end.as_ref()).is_some_and(|end| end.stopped_by.is_a_decision())
}

/// Lets a subagent that was cut off go on in its own session and folder. `false` when it does not,
/// and nobody has told its lead why.
fn resume_subagent(store: &SqliteStore, data_dir: &Path, run: &RunRecord, now: i64) -> bool {
    let (led_by_daemon, resumes) = store.resumes(&run.id).unwrap_or_default();
    // A goal or a workflow leads its own steps, and ended with Dingo.
    if !led_by_daemon {
        return false;
    }
    if store.lead_is_stopped(&run.id).unwrap_or(true) {
        return false;
    }
    let folder = store.last_exec_dir(&run.id).ok().flatten();
    let why_not = if resumes >= MAX_RESUMES {
        format!("Dingo stopped again each of the {resumes} times that it went on by itself")
    } else if !folder.is_some_and(|folder| folder.is_dir()) {
        "the folder it worked in is gone".to_owned()
    } else if store.wait_until(&run.id, now, None).unwrap_or(false) {
        note_interruption(store, &run.id);
        return true;
    } else {
        return false;
    };
    let why = format!("Dingo stopped while this subagent was working. It does not go on: {why_not}. Look at what it has done before you give the task to another one.");
    end_waiting(store, data_dir, &run.id, &why);
    true
}

/// Ends a run that cannot go on by itself, and tells its lead why.
fn end_waiting(store: &SqliteStore, data_dir: &Path, run_id: &str, why: &str) {
    // The user can stop it at the same moment.
    let run = store.get_run(run_id).ok().flatten();
    if run.map_or(true, |run| run.status == RunStatus::Cancelled) {
        return;
    }
    let ended = store.update_run_status(run_id, RunStatus::Failed, None, Some(why));
    if let Err(err) = ended {
        eprintln!("dingo: run {run_id} cannot go on, and could not be marked: {err}");
        return;
    }
    if let Err(err) = crate::parent_notify::notify_parent_for_run(store, data_dir, run_id) {
        eprintln!("dingo: failed to notify parent of failed run {run_id}: {err}");
    }
}

/// What a run reads when it goes on by itself.
fn resume_message(store: &SqliteStore, run: &RunRecord) -> String {
    let mut body = GO_ON.to_owned();
    let knows_nothing = run.session_id.is_none() && run.compacted_context.is_none();
    if knows_nothing {
        body.push_str(&format!("\n\nThe task:\n{}", run.prompt));
    }
    // A service that refused the last message may not have kept it.
    if knows_nothing || run.error.is_some() {
        let (_, events) =
            crate::engine::active_transcript(store.list_events(&run.id).unwrap_or_default());
        let last = events.iter().rev().find_map(|event| match &event.event {
            AgentEvent::TextDelta { text } if event.role == "user" => Some(text),
            _ => None,
        });
        if let Some(text) = last {
            body.push_str(&format!("\n\nThe last message of the user:\n{text}"));
        }
    }
    body
}

/// Starts the runs whose time to go on has come. A run stays in the database as waiting until its
/// turn begins, so neither a full daemon nor a restart loses it.
fn resume_waiting_runs_with<F>(
    data_dir: &Path,
    broker: &Arc<Mutex<Broker>>,
    now: i64,
    spawn_follow: F,
) -> Result<(), String>
where
    F: Fn(&str) -> Result<(), String>,
{
    let store = SqliteStore::open(&data_dir.join("state.db")).map_err(|e| e.to_string())?;
    for run in store.runs_to_resume(now).map_err(|e| e.to_string())? {
        let is_active = broker
            .lock()
            .map_or(true, |b| b.active_ids().contains(&run.id));
        if is_active {
            continue;
        }
        if store.lead_is_stopped(&run.id).map_err(|e| e.to_string())? {
            store
                .stop_waiting(&run.id, StoppedBy::User)
                .map_err(|e| e.to_string())?;
            continue;
        }
        crate::inbox::enqueue_message(
            data_dir,
            &run.id,
            RESUMED,
            crate::inbox::DeliveryLane::Steer,
            &resume_message(&store, &run),
            false,
            now,
        )
        .map_err(|e| e.to_string())?;
        match spawn_follow(&run.id) {
            Ok(()) => {}
            Err(err) if err.contains("already active") || err.contains("at capacity") => {}
            Err(err) => {
                end_waiting(&store, data_dir, &run.id, &err);
                if let Some(parent) = &run.parent_run_id {
                    wake_or_warn(data_dir, broker, parent);
                }
            }
        }
    }
    Ok(())
}

fn resume_waiting_runs(data_dir: &Path, broker: &Arc<Mutex<Broker>>) {
    let start = |run_id: &str| {
        spawn_follow_run(data_dir, broker, run_id, UserText::default(), false).map(drop)
    };
    if let Err(err) = resume_waiting_runs_with(data_dir, broker, crate::clock::now_ms(), start) {
        eprintln!("dingo: waiting runs could not go on: {err}");
    }
}

/// Wakes an idle run that holds durable `wake_on_restart` steer notices by starting a
/// follow-up turn with an empty prompt; `continue_run` drains the inbox into that turn.
fn wake_run_with_pending_notices_with<F>(
    data_dir: &Path,
    broker: &Arc<Mutex<Broker>>,
    run_id: &str,
    spawn_follow: F,
) -> Result<bool, String>
where
    F: FnOnce(&Path, &Arc<Mutex<Broker>>, &str, String, bool) -> Result<(), String>,
{
    let state = crate::inbox::load_inbox(data_dir, run_id).map_err(|e| e.to_string())?;
    let has_wake_notice = state.messages.iter().any(|message| {
        message.lane == crate::inbox::DeliveryLane::Steer && message.wake_on_restart
    });
    if !has_wake_notice {
        return Ok(false);
    }
    let was_cut_off = (state.messages.iter()).any(|message| message.id.starts_with(INTERRUPTED));
    {
        let b = broker
            .lock()
            .map_err(|_| "broker lock poisoned".to_owned())?;
        if b.active_runs.contains(run_id)
            || b.active_goals.contains_key(run_id)
            || b.active_workflows.contains_key(run_id)
        {
            return Ok(false);
        }
    }
    let store = SqliteStore::open(&data_dir.join("state.db")).map_err(|e| e.to_string())?;
    let Some(run) = store
        .find_run_by_prefix(run_id)
        .map_err(|e| e.to_string())?
    else {
        return Ok(false);
    };
    if !is_wakeable_parent_status(run.status) && !(was_cut_off && run.status == RunStatus::Failed) {
        return Ok(false);
    }
    match spawn_follow(data_dir, broker, &run.id, String::new(), false) {
        Ok(()) => Ok(true),
        Err(err) if err.contains("already active") || err.contains("at capacity") => Ok(false),
        Err(err) => Err(err),
    }
}

/// Production wake path: schedules a follow-up turn for an idle run with pending notices.
fn wake_run_with_pending_notices(
    data_dir: &Path,
    broker: &Arc<Mutex<Broker>>,
    run_id: &str,
) -> Result<bool, String> {
    wake_run_with_pending_notices_with(
        data_dir,
        broker,
        run_id,
        |data_dir, broker, run_id, prompt, no_review| {
            spawn_follow_run(data_dir, broker, run_id, prompt.into(), no_review).map(drop)
        },
    )
}

fn wake_after_run_finished(
    data_dir: &Path,
    broker: &Arc<Mutex<Broker>>,
    run_id: &str,
    parent_run_id: Option<&str>,
    include_self: bool,
) {
    let mut ids: Vec<&str> = Vec::new();
    if let Some(parent_id) = parent_run_id.map(str::trim).filter(|id| !id.is_empty()) {
        ids.push(parent_id);
    }
    if include_self {
        let trimmed = run_id.trim();
        if !trimmed.is_empty() && !ids.contains(&trimmed) {
            ids.push(trimmed);
        }
    }
    for id in ids {
        wake_or_warn(data_dir, broker, id);
    }
}

/// Wakes a run that has pending notices, and says so in its transcript when that fails: an
/// auto-started daemon has no other place where the user would see it.
fn wake_or_warn(data_dir: &Path, broker: &Arc<Mutex<Broker>>, run_id: &str) {
    let Err(err) = wake_run_with_pending_notices(data_dir, broker, run_id) else {
        return;
    };
    eprintln!("dingo: failed to wake run {run_id} with pending notices: {err}");
    let Ok(store) = SqliteStore::open(&data_dir.join("state.db")) else {
        return;
    };
    let err = err.split_whitespace().collect::<Vec<_>>().join(" ");
    let message = format!(
        "a waiting notice could not wake this session, which gets it with your next message. {err}"
    );
    let warned = crate::engine::warn_idle_run(&store, run_id, &message);
    if let (Some(progress), Ok(mut b)) = (warned, broker.lock()) {
        b.broadcast(&ServerMessage::Progress {
            run_id: run_id.to_owned(),
            progress,
        });
    }
}

/// Wakes runs whose notice found every slot taken. The first attempt already told the user
/// about any other problem, so a repeated one only goes to the log.
fn wake_waiting_runs(data_dir: &Path, broker: &Arc<Mutex<Broker>>) {
    let runs = crate::inbox::list_wake_on_restart_runs(data_dir).unwrap_or_default();
    for run_id in runs {
        if let Err(err) = wake_run_with_pending_notices(data_dir, broker, &run_id) {
            eprintln!("dingo: failed to wake run {run_id} with pending notices: {err}");
        }
    }
}

/// Puts settled decisions in the inbox of the run that asked, and wakes it. A message stays
/// in the store until its inbox has it, so the next tick repeats whatever failed here.
fn send_decisions(data_dir: &Path, broker: &Arc<Mutex<Broker>>) {
    // The tick and an answer can arrive together, and both would send the same message.
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let sent = SqliteStore::open(&data_dir.join("state.db"))
        .map_err(|e| e.to_string())
        .and_then(|store| {
            store
                .expire_decisions(now_ms())
                .map_err(|e| e.to_string())?;
            for message in store.unsent_decisions().map_err(|e| e.to_string())? {
                crate::inbox::enqueue_message(
                    data_dir,
                    &message.run_id,
                    &message.inbox_id,
                    crate::inbox::DeliveryLane::Steer,
                    &message.body,
                    true,
                    now_ms(),
                )
                .map_err(|e| e.to_string())?;
                store.decision_sent(&message).map_err(|e| e.to_string())?;
                wake_or_warn(data_dir, broker, &message.run_id);
            }
            Ok(())
        });
    if let Err(err) = sent {
        eprintln!("dingo: decisions could not be delivered: {err}");
    }
}

fn resolve_bot_chat_workspace(data_dir: &Path, bot_id: &str) -> Result<PathBuf, String> {
    let safe: String = bot_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    let id = if safe.is_empty() { "alpha" } else { &safe };
    let dir = data_dir.join("bots").join(id).join("workspace");
    fs::create_dir_all(&dir)
        .map_err(|e| format!("create bot workspace '{}': {e}", dir.display()))?;
    Ok(dir)
}

fn is_empty_or_home_root(path: &Path) -> bool {
    let raw = path.as_os_str().is_empty();
    if raw {
        return true;
    }
    crate::config::user_home_dir().is_some_and(|home| {
        if path == home {
            return true;
        }
        match (fs::canonicalize(path), fs::canonicalize(&home)) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
    })
}

fn notify_parent_after_error(data_dir: &Path, run_id: &str) {
    if run_id.trim().is_empty() {
        return;
    }
    let Ok(store) = SqliteStore::open(&data_dir.join("state.db")) else {
        return;
    };
    if let Err(err) = crate::parent_notify::notify_parent_for_run(&store, data_dir, run_id) {
        eprintln!("dingo: failed to notify parent of failed run {run_id}: {err}");
    }
}

fn run_parent_id(data_dir: &Path, run_id: &str, fallback: Option<String>) -> Option<String> {
    fallback.or_else(|| {
        SqliteStore::open(&data_dir.join("state.db"))
            .ok()
            .and_then(|store| store.get_run(run_id).ok().flatten())
            .and_then(|run| run.parent_run_id)
    })
}

#[allow(clippy::too_many_arguments)]
fn execute_daemon_run_sync(
    data_dir: &Path,
    broker: &Arc<Mutex<Broker>>,
    options: RunOptions,
    provider_model: Option<&str>,
    explicit_effort: Option<EffortLevel>,
    watchdog_model: Option<&str>,
    started_tx: Option<mpsc::SyncSender<Result<String, String>>>,
    run_id: Option<String>,
) -> Result<RunRecord, String> {
    let store = SqliteStore::open(&data_dir.join("state.db")).map_err(|e| e.to_string())?;
    let bot_effort = || {
        let id = options.actor.bot_id.as_deref()?;
        if options.parent_run_id.is_some() {
            return None;
        }
        store
            .bot_snapshot(id, options.actor.bot_revision_id)
            .ok()?
            .profile
            .routing
            .effort
    };
    let provider_effort = explicit_effort
        .or_else(bot_effort)
        .or_else(|| live_effort_for_role(broker, &options.project_root, &options.role_name));
    let watchdog_effort = live_effort_for_role(broker, &options.project_root, "watchdog");
    let timeouts = ProjectConfig::load_from_dir(&options.project_root)
        .ok()
        .flatten()
        .unwrap_or_default()
        .timeouts;
    let provider_adapter = crate::adapter::adapter_for_with_effort(
        options.provider,
        provider_model,
        provider_effort,
        &timeouts,
    );
    let watchdog_adapter = options
        .watchdog
        .map(|k| adapter_for_with_model_effort(k, watchdog_model, watchdog_effort));
    let cancel_flag = options
        .cancel_flag
        .clone()
        .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
    let mut guard = ActiveRunGuard::new(Arc::clone(broker), cancel_flag);
    let mut current_run_id = String::new();
    let mut started_sent = false;
    let mut on_record = false;

    let routing = RoleModelConfig {
        provider: Some(options.provider),
        model: provider_model.map(str::to_owned),
        effort: provider_effort,
    };
    let mut on_progress = |progress| {
        let is_started = matches!(progress, RunProgress::RunStarted { .. });
        if let RunProgress::RunStarted { ref run_id, .. } = progress {
            current_run_id = run_id.clone();
            guard.set_run_id(run_id.clone());
            if !started_sent {
                if let Some(ref tx) = started_tx {
                    let _ = tx.send(Ok(run_id.clone()));
                }
                started_sent = true;
            }
        }
        if !current_run_id.is_empty() {
            if let Ok(mut b) = broker.lock() {
                b.broadcast(&ServerMessage::Progress {
                    run_id: current_run_id.clone(),
                    progress: bound_progress_for_wire(progress),
                });
            }
            if is_started {
                let snapshot = build_snapshot(data_dir, 50, broker);
                if let Ok(mut b) = broker.lock() {
                    b.broadcast(&snapshot);
                }
            }
        }
    };
    let res = create_queued_run(&store, &options, Some(routing), run_id).and_then(|initial| {
        on_record = true;
        execute_queued_run_with_routing(
            &store,
            provider_adapter.as_ref(),
            watchdog_adapter.as_deref(),
            &options,
            initial,
            &mut on_progress,
        )
    });

    drop(guard);

    match res {
        Ok(run) => {
            notify_root_run_finished(data_dir, &run);
            if let Ok(mut b) = broker.lock() {
                b.broadcast(&ServerMessage::RunCompleted { run: run.clone() });
            }
            let snapshot = build_snapshot(data_dir, 50, broker);
            if let Ok(mut b) = broker.lock() {
                b.broadcast(&snapshot);
            }
            wake_after_run_finished(
                data_dir,
                broker,
                &run.id,
                run.parent_run_id.as_deref(),
                true,
            );
            Ok(run)
        }
        Err(err) => {
            let msg = err.to_string();
            if !started_sent {
                if let Some(ref tx) = started_tx {
                    let _ = tx.send(Err(if on_record {
                        format!("{}: {msg}", crate::schedule::RUN_FAILED_AT_START)
                    } else {
                        msg.clone()
                    }));
                }
            }
            if !current_run_id.is_empty() {
                notify_parent_after_error(data_dir, &current_run_id);
                if options.parent_run_id.is_none()
                    && !matches!(options.actor.trigger.as_deref(), Some("room" | "room_chat"))
                {
                    maybe_dispatch_notification(
                        data_dir,
                        crate::notify::NotificationEvent::RunCompleted {
                            run_id: current_run_id.clone(),
                            role: options.role_name.clone(),
                            status: RunStatus::Failed.as_str().to_owned(),
                            summary: msg.clone(),
                        },
                    );
                }
            }
            if let Ok(mut b) = broker.lock() {
                b.broadcast(&ServerMessage::Error {
                    message: msg.clone(),
                });
            }
            if !current_run_id.is_empty() {
                let _ = crate::inbox::disarm_wake_on_restart(data_dir, &current_run_id);
                let parent_id =
                    run_parent_id(data_dir, &current_run_id, options.parent_run_id.clone());
                wake_after_run_finished(
                    data_dir,
                    broker,
                    &current_run_id,
                    parent_id.as_deref(),
                    false,
                );
            }
            Err(msg)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_start_run(
    data_dir: &Path,
    broker: &Arc<Mutex<Broker>>,
    project_root: PathBuf,
    prompt: UserText,
    provider: Option<ProviderId>,
    watchdog: Option<ProviderId>,
    no_review: bool,
    auto_merge: bool,
    parent_run_id: Option<String>,
    role_name: Option<String>,
    isolated_worktree: bool,
    model: Option<String>,
    effort: Option<EffortLevel>,
    soul: Option<String>,
    bot_id: Option<String>,
    trigger: Option<String>,
    meeting_draft: Option<String>,
) -> Result<(String, Option<u64>), String> {
    let max_parallel = ProjectConfig::load_from_dir(&project_root)
        .ok()
        .flatten()
        .map(|c| c.defaults.max_parallel)
        .unwrap_or(16)
        .max(1);
    let active_runs = broker.lock().map(|b| b.active_runs.len()).unwrap_or(0);
    if active_runs >= max_parallel {
        return Err(format!(
            "parallel run limit reached ({active_runs}/{max_parallel}); wait for a run to finish"
        ));
    }
    // Held until the run is registered in `active_runs` (or the start fails).
    let _slot = RunSlotGuard::reserve(broker, max_concurrent_runs_for(&project_root))?;

    if let Some(parent) = &parent_run_id {
        let chosen = crate::tools::ChosenRouting {
            provider,
            model: model.clone(),
            effort,
        };
        if bot_id.is_none()
            && (chosen == Default::default() || crate::tools::take_allowed_routing(parent, &chosen))
        {
            Ok(())
        } else {
            Err("delegated tasks must use role routing")
        }?;
    }
    if let Some(parent) = &parent_run_id {
        let store = SqliteStore::open(&data_dir.join("state.db")).map_err(|e| e.to_string())?;
        let role = role_name.as_deref().unwrap_or("hunter");
        crate::tools::refuse_to_pass_on(&store, parent, role, prompt.typed())?;
    }
    let default_alpha = parent_run_id.is_none()
        && role_name
            .as_deref()
            .map(crate::role_id_for_name)
            .as_deref()
            .unwrap_or("alpha")
            == "alpha";
    let is_room = matches!(trigger.as_deref(), Some("room" | "room_chat"));
    let is_bot_chat = matches!(
        trigger.as_deref(),
        Some("bot_chat" | "room_chat" | "routine_chat")
    );
    let effective_bot_id = bot_id.as_deref().or(default_alpha.then_some("alpha"));
    let project_root = if is_bot_chat && is_empty_or_home_root(&project_root) {
        resolve_bot_chat_workspace(data_dir, effective_bot_id.unwrap_or("alpha"))?
    } else {
        project_root
    };
    let bot = effective_bot_id
        .map(|id| {
            let db = SqliteStore::open(&data_dir.join("state.db"))?;
            let rev = db.bot_snapshot(id, None)?;
            rev.check_workspace(Some(data_dir), &project_root, is_bot_chat)?;
            Ok::<_, crate::store::StoreError>(rev)
        })
        .transpose()
        .map_err(|e| e.to_string())?;
    let role_name = bot.as_ref().map(|b| b.profile.role.clone()).or(role_name);
    let soul = soul.or_else(|| {
        bot.as_ref()
            .map(|b| b.profile.soul.clone())
            .filter(|s| !s.is_empty())
    });
    let mut options_tuple = prepare_start_run_options(
        data_dir,
        broker,
        project_root,
        prompt,
        provider.or_else(|| bot.as_ref()?.profile.routing.provider),
        watchdog,
        no_review,
        auto_merge,
        parent_run_id,
        role_name,
        isolated_worktree,
        model.or_else(|| bot.as_ref()?.profile.routing.model.clone()),
        soul,
    )?;

    if let Some(bot) = bot {
        options_tuple.0.actor = bot.actor();
        bot.limit(&mut options_tuple.0.permission_policy);
    }
    if is_room {
        let policy = &mut options_tuple.0.permission_policy;
        policy.mode = crate::permissions::PermissionMode::ReadOnly;
        policy.enabled_tools = Some(Vec::new());
    }
    if let Some(kind) = trigger.filter(|s| {
        matches!(
            s.as_str(),
            "bot_chat" | "user" | "room" | "room_chat" | "routine" | "routine_chat"
        )
    }) {
        options_tuple.0.actor.trigger = Some(kind);
    }
    let (mut options, provider_model, watchdog_model) = options_tuple;
    // The parts are the words of real people, and nothing masks a file on its way to the agent.
    if meeting_draft.is_some() && crate::private_view::is_private(data_dir, &options.project_root) {
        return Err(crate::private_chat::ATTACHMENTS_REFUSED.to_owned());
    }
    // Here and not in the thread, so that whoever has typed the text hears of it.
    let accepted = options.prompt.accept(data_dir, &options.project_root);
    let accepted = accepted.map_err(|err| err.to_string())?;
    let left = accepted.left();
    options.prompt = accepted.into();
    let run_id = uuid::Uuid::new_v4().to_string();
    if let Some(draft) = &meeting_draft {
        let store = SqliteStore::open(&data_dir.join("state.db")).map_err(|e| e.to_string())?;
        let text = options.prompt.typed();
        options.prompt =
            crate::draft_parts::hand_over(&store, data_dir, draft, &run_id, text)?.into();
    }
    let asked_id = run_id.clone();
    let thread_data_dir = data_dir.to_path_buf();
    let thread_broker = Arc::clone(broker);
    let (started_tx, started_rx) = mpsc::sync_channel::<Result<String, String>>(1);
    thread::spawn(move || {
        let _ = execute_daemon_run_sync(
            &thread_data_dir,
            &thread_broker,
            options,
            provider_model.as_deref(),
            effort,
            watchdog_model.as_deref(),
            Some(started_tx),
            Some(asked_id),
        );
    });

    match started_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(run_id)) => {
            if let Some(draft) = &meeting_draft {
                crate::draft_parts::forget(data_dir, draft);
            }
            Ok((run_id, left))
        }
        Ok(Err(err)) => {
            // A session on record keeps its files, also when its agent did not start.
            let is_on_record = err.starts_with(crate::schedule::RUN_FAILED_AT_START);
            if meeting_draft.is_some() && !is_on_record {
                crate::draft_parts::forget(data_dir, &run_id);
            }
            Err(err)
        }
        Err(_) => Err(format!("{} within 5s", crate::schedule::START_UNCONFIRMED)),
    }
}

fn group_cancel_keys(parent_run_id: &Option<String>) -> Vec<String> {
    let mut keys = Vec::new();
    if let Some(pid) = parent_run_id {
        let trimmed = pid.trim();
        if !trimmed.is_empty() {
            keys.push(trimmed.to_owned());
        }
    }
    keys.push(format!("op-{}", uuid::Uuid::new_v4()));
    keys
}

fn combined_role_overrides(
    data_dir: &Path,
    broker: &Arc<Mutex<Broker>>,
) -> HashMap<String, RoleModelConfig> {
    let mut overrides = crate::config::load_persisted_role_overrides(data_dir);
    if let Ok(broker) = broker.lock() {
        for (role, cfg) in &broker.role_overrides {
            overrides.insert(role.to_ascii_lowercase(), cfg.clone());
        }
    }
    overrides
}

/// Hands the result of a workflow to the run that started it, if one did.
fn tell_who_started_it(data_dir: &Path, broker: &Arc<Mutex<Broker>>, workflow_run_id: &str) {
    let Some(ended) = load_workflow_snapshot_by_id(data_dir, workflow_run_id) else {
        return;
    };
    let Some(parent) = ended.parent_run_id.as_deref() else {
        return;
    };
    let told = SqliteStore::open(&data_dir.join("state.db"))
        .map_err(std::io::Error::other)
        .and_then(|store| {
            crate::parent_notify::notify_parent_of_workflow_end(&store, data_dir, &ended)
        });
    match told {
        Ok(()) => wake_or_warn(data_dir, broker, parent),
        Err(err) => eprintln!("dingo: the end of workflow {workflow_run_id} reached nobody: {err}"),
    }
}

/// Where a step says which run does it, so that the chat can show the step while it works.
fn tell_step_run(
    data_dir: &Path,
    workflow_run_id: &str,
    step_id: &str,
) -> mpsc::SyncSender<Result<String, String>> {
    let (tell, told) = mpsc::sync_channel::<Result<String, String>>(1);
    let database = data_dir.join("state.db");
    let (workflow, step) = (workflow_run_id.to_owned(), step_id.to_owned());
    thread::spawn(move || {
        if let Ok(Ok(run_id)) = told.recv() {
            let noted = SqliteStore::open(&database)
                .and_then(|store| store.note_workflow_step_run(&workflow, &step, &run_id));
            if let Err(err) = noted {
                eprintln!("dingo: step {step} is not on record as run {run_id}: {err}");
            }
        }
    });
    tell
}

fn spawn_workflow_run(
    data_dir: &Path,
    broker: &Arc<Mutex<Broker>>,
    project_root: PathBuf,
    workflow_name: Option<String>,
    task: String,
    parent_run_id: Option<String>,
    models: &[String],
) -> Result<(), String> {
    if let Some(parent) = &parent_run_id {
        // Everything else that reaches the daemon has to use the models of the roles.
        if !crate::tools::take_allowed_models(parent, models) {
            return Err("the models of a workflow need the user's permission".to_owned());
        }
    }
    // If this run is a child subagent spawned from inside a parent's worktree, inherit the
    // parent's canonical `project_root` so project-scoped TUI views always display it.
    let project_root = if let Some(ref pid) = parent_run_id {
        SqliteStore::open(&data_dir.join("state.db"))
            .ok()
            .and_then(|s| s.find_run_by_prefix(pid).ok().flatten())
            .map(|parent| parent.project_root)
            .unwrap_or(project_root)
    } else {
        project_root
    };

    crate::private_run::check_side_job(data_dir, &project_root, "A workflow")?;
    let config =
        ProjectConfig::load_for_new_run(&project_root, data_dir).map_err(|e| e.to_string())?;
    let resolved_name = workflow_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| config.default_workflow_name())
        .to_owned();
    let mut spec = load_workflow(&project_root, &resolved_name)
        .ok_or_else(|| format!("workflow '{resolved_name}' was not found"))?;
    name_models(&mut spec, models)?;
    let role_overrides = combined_role_overrides(data_dir, broker);
    let preflight =
        preflight_with_profiles(&config, &project_root, &spec, &role_overrides, data_dir)
            .map_err(|e| e.to_string())?;
    let execution_policy = preflight.configured_policy(&config);

    let cancel_flag = Arc::new(AtomicBool::new(false));
    let max_groups = config.defaults.effective_max_concurrent_runs();
    let wf_run_id = uuid::Uuid::new_v4().to_string();
    let mut cancel_keys = group_cancel_keys(&parent_run_id);
    cancel_keys.push(wf_run_id.clone());
    let group_guard = ActiveGroupGuard::try_reserve(
        Arc::clone(broker),
        GroupCancelKind::Workflow,
        cancel_keys,
        Arc::clone(&cancel_flag),
        max_groups,
    )?;

    let thread_data_dir = data_dir.to_path_buf();
    let thread_broker = Arc::clone(broker);
    let op_guard = ActiveOpGuard::try_enter(broker)?;
    let planned_steps = planned_workflow_steps(&spec).map_err(|e| e.to_string())?;
    if let Ok(store) = SqliteStore::open(&data_dir.join("state.db")) {
        let _ = store.create_workflow_run(
            &wf_run_id,
            &spec.name,
            &task,
            &project_root,
            parent_run_id.as_deref(),
            &planned_steps,
            now_ms(),
        );
        if !models.is_empty() {
            let _ = store.note_workflow_models(&wf_run_id, models);
        }
    }
    thread::spawn(move || {
        let _op_guard = op_guard;
        let hook_data_dir = thread_data_dir.clone();
        let hook_wf_id = wf_run_id.clone();
        let runner_config = &config;
        let runner_overrides = &role_overrides;
        let runner_project_root = &project_root;
        let runner_spec_name = &spec.name;
        let res = execute_workflow_with_policy_and_model(
            &spec,
            &task,
            parent_run_id,
            Some(Arc::clone(&cancel_flag)),
            &execution_policy,
            &|step, model, prompt, parent| {
                let mut effective_step = step.clone();
                if effective_step.provider.is_none() {
                    effective_step.provider = Some(
                        resolve_workflow_step_provider(
                            runner_spec_name,
                            step,
                            runner_config,
                            runner_project_root,
                            runner_overrides,
                        )
                        .0,
                    );
                }
                let (mut options, provider_model, watchdog_model) = prepare_start_run_options(
                    &thread_data_dir,
                    &thread_broker,
                    runner_project_root.clone(),
                    prompt.into(),
                    effective_step.provider,
                    None,
                    effective_step.no_review,
                    false,
                    parent,
                    Some(effective_step.role.clone()),
                    effective_step.isolated,
                    model.map(str::to_owned),
                    None,
                )?;
                if runner_spec_name == "council" {
                    options.permission_policy.mode = PermissionMode::ReadOnly;
                    options.verify = Default::default();
                }
                // Its workflow starts it, so nothing else may let it go on.
                options.actor.trigger = Some("workflow".to_owned());
                options.cancel_flag = Some(Arc::clone(&cancel_flag));
                execute_daemon_run_sync(
                    &thread_data_dir,
                    &thread_broker,
                    options,
                    provider_model.as_deref(),
                    None,
                    watchdog_model.as_deref(),
                    Some(tell_step_run(&thread_data_dir, &wf_run_id, &step.id)),
                    None,
                )
            },
            &|event| {
                if let Ok(store) = SqliteStore::open(&hook_data_dir.join("state.db")) {
                    match event {
                        WorkflowStepEvent::Started {
                            step_id,
                            started_at_ms,
                        } => {
                            let _ = store.mark_workflow_step_started(
                                &hook_wf_id,
                                &step_id,
                                None,
                                started_at_ms,
                            );
                        }
                        WorkflowStepEvent::Finished {
                            step_id,
                            run_id,
                            status,
                            finished_at_ms,
                            error,
                        } => {
                            let _ = store.mark_workflow_step_finished(
                                &hook_wf_id,
                                &step_id,
                                run_id.as_deref(),
                                &status,
                                finished_at_ms,
                                error.as_deref(),
                            );
                        }
                    }
                }
            },
        );

        let final_wf_status = match &res {
            Ok(outcome) if outcome.succeeded => "completed",
            Ok(_) => "failed",
            Err(WorkflowError::Cancelled) => "cancelled",
            Err(_) => "failed",
        };
        if let Ok(store) = SqliteStore::open(&thread_data_dir.join("state.db")) {
            let _ = store.finish_workflow_run(&wf_run_id, final_wf_status, now_ms());
        }
        // Nothing wakes a run while it has an active workflow.
        drop(group_guard);
        tell_who_started_it(&thread_data_dir, &thread_broker, &wf_run_id);

        match res {
            Ok(outcome) => {
                let total = outcome.steps.len();
                let passed = outcome
                    .steps
                    .iter()
                    .filter(|s| s.status != RunStatus::Failed)
                    .count();
                let labels: Vec<String> = outcome
                    .steps
                    .iter()
                    .map(|s| format!("{}[{}]", s.callsign, s.step_id))
                    .collect();
                let summary = format!(
                    "Workflow '{}' finished ({passed}/{total} ok): {}",
                    outcome.workflow_name,
                    labels.join(" -> ")
                );
                if let Ok(mut b) = thread_broker.lock() {
                    b.broadcast(&ServerMessage::WorkflowCompleted {
                        workflow_name: outcome.workflow_name,
                        succeeded: outcome.succeeded,
                        summary,
                    });
                }
            }
            Err(err) => {
                if let Ok(mut b) = thread_broker.lock() {
                    b.broadcast(&ServerMessage::Error {
                        message: err.to_string(),
                    });
                }
            }
        }
    });

    Ok(())
}

fn spawn_retry_workflow_step(
    data_dir: &Path,
    broker: &Arc<Mutex<Broker>>,
    run_id: &str,
    step_id: &str,
    project_root_hint: Option<&Path>,
) -> Result<(), String> {
    let mut ctx =
        load_workflow_retry_context(data_dir, run_id, step_id).map_err(|e| e.to_string())?;
    if !ctx.project_root.is_dir() {
        if let Some(root) = project_root_hint {
            if root.is_dir() {
                ctx.project_root = root.to_path_buf();
            }
        }
    }
    crate::private_run::check_side_job(data_dir, &ctx.project_root, "A workflow")?;
    let mut spec = load_workflow(&ctx.project_root, &ctx.workflow_name)
        .ok_or_else(|| format!("workflow '{}' was not found", ctx.workflow_name))?;
    let models = SqliteStore::open(&data_dir.join("state.db"))
        .and_then(|store| store.workflow_models(&ctx.workflow_run_id))
        .map_err(|e| e.to_string())?;
    name_models(&mut spec, &models)?;
    let config = ProjectConfig::load_from_dir(&ctx.project_root)
        .map_err(|e| e.to_string())?
        .unwrap_or_default();
    let role_overrides = combined_role_overrides(data_dir, broker);
    let preflight =
        preflight_with_profiles(&config, &ctx.project_root, &spec, &role_overrides, data_dir)
            .map_err(|e| e.to_string())?;
    if let Some(seat) = preflight.seat(step_id) {
        if seat.action == WorkflowSeatAction::Skip {
            return Err(seat
                .warning
                .clone()
                .unwrap_or_else(|| format!("step '{step_id}' cannot run")));
        }
    }
    let execution_policy = preflight.configured_policy(&config);
    let op_guard = ActiveOpGuard::try_enter(broker)?;
    let thread_data_dir = data_dir.to_path_buf();
    let thread_broker = Arc::clone(broker);
    let step_id_owned = step_id.to_owned();
    let hook_wf_id = ctx.workflow_run_id.clone();
    thread::spawn(move || {
        let _op_guard = op_guard;
        let hook_data_dir = thread_data_dir.clone();
        let hook_step_id = step_id_owned.clone();
        let runner_project_root = ctx.project_root.clone();
        let runner_task = ctx.task.clone();
        let runner_parent = ctx.parent_run_id.clone();
        let res = retry_workflow_step_with_policy_and_model(
            &spec,
            &runner_task,
            runner_parent,
            &ctx.completed_outputs,
            &ctx.completed_run_ids,
            &step_id_owned,
            &execution_policy,
            &|step, model, prompt, parent| {
                let mut effective_step = step.clone();
                if effective_step.provider.is_none() {
                    effective_step.provider = Some(
                        resolve_workflow_step_provider(
                            &spec.name,
                            step,
                            &config,
                            &runner_project_root,
                            &role_overrides,
                        )
                        .0,
                    );
                }
                let (mut options, provider_model, watchdog_model) = prepare_start_run_options(
                    &thread_data_dir,
                    &thread_broker,
                    runner_project_root.clone(),
                    prompt.into(),
                    effective_step.provider,
                    None,
                    effective_step.no_review,
                    false,
                    parent,
                    Some(effective_step.role.clone()),
                    effective_step.isolated,
                    model.map(str::to_owned),
                    None,
                )?;
                if spec.name == "council" {
                    options.permission_policy.mode = PermissionMode::ReadOnly;
                    options.verify = Default::default();
                }
                execute_daemon_run_sync(
                    &thread_data_dir,
                    &thread_broker,
                    options,
                    provider_model.as_deref(),
                    None,
                    watchdog_model.as_deref(),
                    Some(tell_step_run(
                        &thread_data_dir,
                        &ctx.workflow_run_id,
                        &step.id,
                    )),
                    None,
                )
            },
            &|event| {
                if let Ok(store) = SqliteStore::open(&hook_data_dir.join("state.db")) {
                    match event {
                        WorkflowStepEvent::Started {
                            step_id,
                            started_at_ms,
                        } => {
                            let _ = store.mark_workflow_step_started(
                                &hook_wf_id,
                                &step_id,
                                None,
                                started_at_ms,
                            );
                        }
                        WorkflowStepEvent::Finished {
                            step_id,
                            run_id,
                            status,
                            finished_at_ms,
                            error,
                        } => {
                            let _ = store.mark_workflow_step_finished(
                                &hook_wf_id,
                                &step_id,
                                run_id.as_deref(),
                                &status,
                                finished_at_ms,
                                error.as_deref(),
                            );
                        }
                    }
                }
            },
        );

        let succeeded = res.as_ref().map(|r| r.succeeded).unwrap_or(false);
        if let Ok(store) = SqliteStore::open(&thread_data_dir.join("state.db")) {
            let final_status =
                workflow_retry_final_status(&thread_data_dir, &hook_wf_id, succeeded);
            let _ = store.finish_workflow_run(&hook_wf_id, final_status, now_ms());
        }

        match res {
            Ok(outcome) => {
                let summary = match outcome.steps.first() {
                    Some(step) if step.status != RunStatus::Failed => format!(
                        "Workflow '{}' step '{}' retry completed ({})",
                        outcome.workflow_name, hook_step_id, step.callsign
                    ),
                    Some(step) => format!(
                        "Workflow '{}' step '{}' retry failed: {}",
                        outcome.workflow_name,
                        hook_step_id,
                        step.error.as_deref().unwrap_or("failed")
                    ),
                    None => format!(
                        "Workflow '{}' step '{}' retry produced no step result",
                        outcome.workflow_name, hook_step_id
                    ),
                };
                if let Ok(mut b) = thread_broker.lock() {
                    b.broadcast(&ServerMessage::WorkflowCompleted {
                        workflow_name: outcome.workflow_name,
                        succeeded: outcome.succeeded,
                        summary,
                    });
                }
            }
            Err(err) => {
                if let Ok(mut b) = thread_broker.lock() {
                    b.broadcast(&ServerMessage::Error {
                        message: err.to_string(),
                    });
                }
            }
        }
    });
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn spawn_goal_run(
    data_dir: &Path,
    broker: &Arc<Mutex<Broker>>,
    project_root: PathBuf,
    goal: String,
    verify_command: Option<String>,
    allow_no_verify: bool,
    max_iterations: Option<u32>,
    parent_run_id: Option<String>,
    provider: Option<ProviderId>,
    model: Option<String>,
) -> Result<(), String> {
    let trimmed_goal = goal.trim().to_owned();
    if trimmed_goal.is_empty() {
        return Err("goal cannot be empty".to_owned());
    }
    // If this run is a child subagent spawned from inside a parent's worktree, inherit the
    // parent's canonical `project_root` so project-scoped TUI views always display it.
    let project_root = if let Some(ref pid) = parent_run_id {
        SqliteStore::open(&data_dir.join("state.db"))
            .ok()
            .and_then(|s| s.find_run_by_prefix(pid).ok().flatten())
            .map(|parent| parent.project_root)
            .unwrap_or(project_root)
    } else {
        project_root
    };

    crate::private_run::check_side_job(data_dir, &project_root, "A goal")?;
    let config =
        ProjectConfig::load_for_new_run(&project_root, data_dir).map_err(|e| e.to_string())?;
    let cleaned_verify = verify_command
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty());
    validate_goal_start(cleaned_verify.as_deref(), &config.verify, allow_no_verify)?;

    let goal_opts = GoalOptions {
        goal: trimmed_goal,
        verify_command: cleaned_verify,
        allow_no_verify,
        max_iterations: max_iterations.unwrap_or(8).max(1),
        provider,
        model: model.map(|m| m.trim().to_owned()).filter(|m| !m.is_empty()),
        ..GoalOptions::default()
    };

    let thread_data_dir = data_dir.to_path_buf();
    let thread_broker = Arc::clone(broker);
    let initial_parent_id = parent_run_id.clone();
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let max_groups = config.defaults.effective_max_concurrent_runs();
    let group_guard = ActiveGroupGuard::try_reserve(
        Arc::clone(broker),
        GroupCancelKind::Goal,
        group_cancel_keys(&parent_run_id),
        Arc::clone(&cancel_flag),
        max_groups,
    )?;
    let op_guard = ActiveOpGuard::try_enter(broker)?;
    thread::spawn(move || {
        let _op_guard = op_guard;
        let _group_guard = group_guard;
        let store_path = thread_data_dir.join("state.db");
        let res = execute_goal_with_observer_cancellable(
            &store_path,
            parent_run_id,
            &goal_opts,
            Some(Arc::clone(&cancel_flag)),
            &|_iter, prompt, parent| {
                let iter_config = ProjectConfig::load_from_dir(&project_root)
                    .map_err(|e| e.to_string())?
                    .unwrap_or_default();
                let role_overrides = thread_broker
                    .lock()
                    .map(|b| b.role_overrides.clone())
                    .unwrap_or_default();
                let parent_run =
                    initial_parent_id
                        .as_deref()
                        .or(parent.as_deref())
                        .and_then(|pid| {
                            SqliteStore::open(&store_path)
                                .ok()
                                .and_then(|s| s.get_run(pid).ok().flatten())
                        });
                let (resolved_provider, resolved_model) = resolve_goal_backend(
                    &iter_config,
                    &role_overrides,
                    parent_run.as_ref(),
                    &goal_opts.role,
                    goal_opts.provider,
                    goal_opts.model.as_deref(),
                );
                let (mut options, _, watchdog_model) = prepare_start_run_options(
                    &thread_data_dir,
                    &thread_broker,
                    project_root.clone(),
                    prompt.into(),
                    Some(resolved_provider),
                    None,
                    true,
                    false,
                    parent,
                    Some(goal_opts.role.clone()),
                    false,
                    resolved_model.clone(),
                    None,
                )?;
                options.provider = resolved_provider;
                options.verify = Default::default();
                // Its workflow starts it, so nothing else may let it go on.
                options.actor.trigger = Some("workflow".to_owned());
                options.cancel_flag = Some(Arc::clone(&cancel_flag));
                execute_daemon_run_sync(
                    &thread_data_dir,
                    &thread_broker,
                    options,
                    resolved_model.as_deref(),
                    None,
                    watchdog_model.as_deref(),
                    None,
                    None,
                )
            },
            &|record| {
                verify_goal_record(
                    &thread_data_dir,
                    &project_root,
                    record,
                    &goal_opts,
                    &config,
                    Some(&cancel_flag),
                )
            },
            &|outcome| {
                if let Some(ref pid) = initial_parent_id {
                    if pid != &outcome.run_id {
                        if let Ok(store) = SqliteStore::open(&store_path) {
                            if let Ok(seq) = store.next_event_seq(pid) {
                                let summary = format_goal_iteration_summary(
                                    outcome,
                                    goal_opts.max_iterations,
                                );
                                let _ = store.append_event(
                                    pid,
                                    seq,
                                    "goal",
                                    &AgentEvent::Completed {
                                        summary: Some(summary),
                                    },
                                );
                            }
                        }
                    }
                }
                if let Ok(mut b) = thread_broker.lock() {
                    b.broadcast(&ServerMessage::GoalIteration {
                        parent_run_id: initial_parent_id
                            .clone()
                            .or_else(|| Some(outcome.run_id.clone())),
                        goal: goal_opts.goal.clone(),
                        iteration: outcome.iteration,
                        max_iterations: goal_opts.max_iterations,
                        run_id: outcome.run_id.clone(),
                        callsign: outcome.callsign.clone(),
                        status: outcome.status,
                        verify_passed: outcome.verify_passed,
                        remaining_todos: outcome.remaining_todos,
                        made_progress: outcome.made_progress,
                        summary: outcome.summary.clone(),
                        verify_error: outcome.verify_error.clone(),
                    });
                }
            },
        );

        match res {
            Ok(outcome) => {
                let target_parent = initial_parent_id
                    .clone()
                    .or_else(|| outcome.iterations.first().map(|it| it.run_id.clone()));
                if let Some(ref pid) = initial_parent_id {
                    if let Ok(store) = SqliteStore::open(&store_path) {
                        if let Ok(seq) = store.next_event_seq(pid) {
                            let status_label = if outcome.succeeded { "DONE" } else { "STOPPED" };
                            let summary = format!(
                                "[goal {status_label} in {} iter(s)] {} — {}",
                                outcome.iterations.len(),
                                outcome.stop_reason,
                                outcome.goal
                            );
                            let _ = store.append_event(
                                pid,
                                seq,
                                "goal",
                                &AgentEvent::Completed {
                                    summary: Some(summary),
                                },
                            );
                        }
                    }
                }
                if let Ok(mut b) = thread_broker.lock() {
                    b.broadcast(&ServerMessage::GoalCompleted {
                        parent_run_id: target_parent,
                        goal: outcome.goal,
                        succeeded: outcome.succeeded,
                        stop_reason: outcome.stop_reason,
                        iterations: outcome.iterations.len(),
                    });
                }
                let snapshot = build_snapshot(&thread_data_dir, 50, &thread_broker);
                if let Ok(mut b) = thread_broker.lock() {
                    b.broadcast(&snapshot);
                }
            }
            Err(err) => {
                if let Ok(mut b) = thread_broker.lock() {
                    b.broadcast(&ServerMessage::Error { message: err });
                }
            }
        }
    });

    Ok(())
}

fn execute_get_todos(
    data_dir: &Path,
    run_id_or_prefix: &str,
) -> Result<(String, Vec<TodoItem>), String> {
    let store = SqliteStore::open(&data_dir.join("state.db")).map_err(|e| e.to_string())?;
    let run = store
        .find_run_by_prefix(run_id_or_prefix)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("run '{run_id_or_prefix}' not found"))?;
    let root_id = store
        .resolve_root_run_id(&run.id)
        .map_err(|e| e.to_string())?
        .unwrap_or(run.id);
    let items = store.get_todos(&root_id).map_err(|e| e.to_string())?;
    Ok((root_id, items))
}

fn execute_list_checkpoints(
    data_dir: &Path,
    run_id_or_prefix: &str,
) -> Result<(String, Vec<CheckpointRecord>), String> {
    let store = SqliteStore::open(&data_dir.join("state.db")).map_err(|e| e.to_string())?;
    let run = store
        .find_run_by_prefix(run_id_or_prefix)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("run '{run_id_or_prefix}' not found"))?;
    let items = store.list_checkpoints(&run.id).map_err(|e| e.to_string())?;
    Ok((run.id, items))
}

fn execute_get_usage(
    data_dir: &Path,
    scope: UsageScope,
    run_id: Option<&str>,
    project_root: &Path,
) -> Result<Vec<UsageRow>, String> {
    let store = SqliteStore::open(&data_dir.join("state.db")).map_err(|e| e.to_string())?;
    let root_id = match (scope, run_id) {
        (UsageScope::Session, Some(id)) => Some(
            store
                .resolve_root_run_id(id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("run '{id}' not found"))?,
        ),
        (UsageScope::Session, None) => return Err("select a session to view /usage".to_owned()),
        _ => None,
    };
    let day_ms: i64 = 86_400_000;
    let now = now_ms();
    store
        .usage_rollup(
            scope,
            root_id.as_deref(),
            Some(project_root),
            now - now.rem_euclid(day_ms),
        )
        .map_err(|e| e.to_string())
}

fn execute_search_memory(
    data_dir: &Path,
    project_root: &Path,
    query: Option<String>,
    kind: Option<MemoryKind>,
    limit: Option<usize>,
) -> Result<ServerMessage, String> {
    let store = SqliteStore::open(&data_dir.join("state.db")).map_err(|e| e.to_string())?;
    let trimmed = query
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let max_items = limit.unwrap_or(15).clamp(1, 50);
    let entries = match trimmed.as_deref() {
        Some(q) => store.search_memories(project_root, q, kind, max_items),
        None => store.list_memories(project_root, kind, max_items),
    }
    .map_err(|e| e.to_string())?;
    Ok(ServerMessage::Memories {
        query: trimmed,
        entries,
    })
}

#[allow(clippy::too_many_arguments)]
fn execute_add_memory(
    data_dir: &Path,
    project_root: &Path,
    run_id: Option<String>,
    kind: MemoryKind,
    title: &str,
    body: &str,
    tags: &[String],
    pinned: bool,
) -> Result<MemoryEntry, String> {
    if title.trim().is_empty() || body.trim().is_empty() {
        return Err("memory title and body cannot be empty".to_owned());
    }
    let store = SqliteStore::open(&data_dir.join("state.db")).map_err(|e| e.to_string())?;
    store
        .add_memory(
            project_root,
            run_id.as_deref(),
            kind,
            title,
            body,
            tags,
            &[],
            pinned,
        )
        .map_err(|e| e.to_string())
}

fn execute_capture_handoff(data_dir: &Path, run_id_or_prefix: &str) -> Result<MemoryEntry, String> {
    let store = SqliteStore::open(&data_dir.join("state.db")).map_err(|e| e.to_string())?;
    let run = store
        .find_run_by_prefix(run_id_or_prefix)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("run '{run_id_or_prefix}' not found"))?;
    capture_run_handoff(&store, &run.id, "manual")?
        .ok_or_else(|| "project memory is disabled in .dingo/config.toml".to_owned())
}

fn update_run_routing(
    data_dir: &Path,
    broker: &Arc<Mutex<Broker>>,
    id: &str,
    update: impl FnOnce(&mut RoleModelConfig),
) -> Result<(), String> {
    let store = SqliteStore::open(&data_dir.join("state.db")).map_err(|e| e.to_string())?;
    store
        .update_routing(id, update)
        .map_err(|e| e.to_string())?;
    let snapshot = build_snapshot(data_dir, 200, broker);
    broker
        .lock()
        .map_err(|_| "broker lock poisoned".to_owned())?
        .broadcast(&snapshot);
    Ok(())
}

fn follow_routing(run: &RunRecord) -> (ProviderId, Option<String>, Option<EffortLevel>) {
    let route = run.routing.clone().unwrap_or_default();
    (
        route.provider.unwrap_or(run.provider),
        route.model,
        route.effort,
    )
}

fn spawn_follow_run(
    data_dir: &Path,
    broker: &Arc<Mutex<Broker>>,
    run_id_or_prefix: &str,
    prompt: UserText,
    no_review: bool,
) -> Result<Option<u64>, String> {
    let store = SqliteStore::open(&data_dir.join("state.db")).map_err(|e| e.to_string())?;
    let run = store
        .find_run_by_prefix(run_id_or_prefix)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("run '{run_id_or_prefix}' not found"))?;

    if !run.status.can_transition_to(RunStatus::Running) {
        return Err(format!(
            "run '{}' in state '{}' cannot be continued",
            run.id,
            run.status.as_str()
        ));
    }
    // Here and not in the thread of the turn, so that whoever has typed the text hears of it.
    let accepted = prompt.accept(data_dir, &run.project_root);
    let accepted = accepted.map_err(|err| err.to_string())?;
    let left = accepted.left();
    let config =
        ProjectConfig::load_for_new_run(&run.project_root, data_dir).map_err(|e| e.to_string())?;
    // Atomically verify the run is idle and reserve capacity BEFORE mutating the DB
    // (such as clearing session_id in `switch_run_backend`).
    let guard = ActiveRunGuard::try_reserve_existing(
        Arc::clone(broker),
        run.id.clone(),
        Arc::new(AtomicBool::new(false)),
        config.defaults.effective_max_concurrent_runs(),
    )?;
    prepare_follow(
        data_dir, broker, store, run, config, guard, accepted, no_review,
    )?
    .start(None);
    Ok(left)
}

/// A provider, and the model and effort to ask it for.
type Backend = (ProviderId, Option<String>, Option<EffortLevel>);

/// A turn that has all it needs, so that nothing but the turn itself can fail any more.
struct NextTurn {
    data_dir: PathBuf,
    broker: Arc<Mutex<Broker>>,
    store: SqliteStore,
    run_id: String,
    agent: Backend,
    watchdog: Option<Backend>,
    timeouts: crate::config::TimeoutsConfig,
    options: ContinueOptions,
    guard: ActiveRunGuard,
}

/// Prepares the next turn of `run`, which `guard` has reserved.
#[allow(clippy::too_many_arguments)]
fn prepare_follow(
    data_dir: &Path,
    broker: &Arc<Mutex<Broker>>,
    store: SqliteStore,
    run: RunRecord,
    config: ProjectConfig,
    guard: ActiveRunGuard,
    prompt: Accepted,
    no_review: bool,
) -> Result<NextTurn, String> {
    let cancel_flag = Arc::clone(&guard.cancel_flag);
    let mut policy = load_role_permission_policy(&run.project_root, data_dir, &run.role_name);
    let role_limit = role_mode_limit(&run.project_root, &run.role_name);
    let (role_overrides, compact_override, live_effort) = {
        let b = broker
            .lock()
            .map_err(|_| "broker lock poisoned".to_owned())?;
        b.apply_policy(&mut policy, role_limit);
        (
            b.role_overrides.clone(),
            b.compact_threshold_override,
            b.effort_override,
        )
    };

    let active_watchdog = if no_review { None } else { run.watchdog };
    // Role defaults only select new sessions. Old rows retain the provider owning their CLI session.
    let (mut role_provider, mut provider_model, mut provider_effort) = follow_routing(&run);
    if let Some(id) = run.bot_id.as_deref() {
        let snapshot = store.bot_snapshot(id, None).map_err(|e| e.to_string())?;
        snapshot
            .check_workspace(Some(data_dir), &run.project_root, false)
            .map_err(|e| e.to_string())?;
        if run.parent_run_id.is_none() && Some(snapshot.id) != run.bot_revision_id {
            let settings = &snapshot.profile.routing;
            let defaults =
                resolve_role_backend(&config, &run.project_root, &role_overrides, &run.role_name);
            role_provider = settings.provider.unwrap_or(defaults.0);
            provider_model = settings.model.clone().or_else(|| {
                (role_provider == defaults.0)
                    .then_some(defaults.1)
                    .flatten()
            });
            provider_effort = settings.effort.or_else(|| {
                resolve_effort_with_overrides(&config, &role_overrides, live_effort, &run.role_name)
            });
            store
                .update_routing(&run.id, |r| {
                    r.provider = Some(role_provider);
                    r.model.clone_from(&provider_model);
                    r.effort = provider_effort;
                })
                .map_err(|e| e.to_string())?;
        }
    }
    let (_, watchdog_model) =
        resolve_role_backend(&config, &run.project_root, &role_overrides, "watchdog");

    let watchdog_effort =
        resolve_effort_with_overrides(&config, &role_overrides, live_effort, "watchdog");

    // An explicit session change can select a different backend for the next turn.
    // A session id is only valid for the CLI that issued it, so compact the history into
    // `compacted_context`, drop the stale id and persist the new agent before continuing.
    if role_provider != run.provider {
        switch_run_backend(&store, &run.id, role_provider, None).map_err(|e| e.to_string())?;
    }

    let approval_handler = make_approval_handler(
        data_dir.to_path_buf(),
        Arc::clone(broker),
        Arc::clone(&cancel_flag),
    );
    let options = ContinueOptions {
        data_dir: data_dir.to_path_buf(),
        follow_up_prompt: prompt.into(),
        watchdog: active_watchdog,
        max_retries: config.defaults.max_retries,
        max_tool_calls: config.defaults.max_tool_calls,
        context_window_tokens: config.defaults.context_window_tokens,
        auto_compact_threshold_pct: compact_override.unwrap_or_else(|| {
            compact_percent(
                data_dir,
                &run.project_root,
                config.defaults.auto_compact_threshold_pct,
            )
        }),
        verify: config.verify,
        role_instructions: load_run_role_instructions(&run.project_root, &run.role_name),
        watchdog_instructions: load_role_instructions(&run.project_root, "watchdog"),
        cancel_flag: Some(Arc::clone(&cancel_flag)),
        permission_policy: policy,
        approval_handler: Some(approval_handler),
    };

    let watchdog = options
        .watchdog
        .map(|kind| (kind, watchdog_model, watchdog_effort));
    Ok(NextTurn {
        data_dir: data_dir.to_path_buf(),
        broker: Arc::clone(broker),
        store,
        run_id: run.id,
        agent: (role_provider, provider_model, provider_effort),
        watchdog,
        timeouts: config.timeouts,
        options,
        guard,
    })
}

impl NextTurn {
    /// Starts it. `replaces` is the marker of the messages its own takes the place of: when it
    /// ends before its message is in the conversation, they come back, and the receiver hears why.
    fn start(self, replaces: Option<i64>) -> mpsc::Receiver<String> {
        let (failed, failure) = mpsc::channel();
        thread::spawn(move || self.run(replaces, &failed));
        failure
    }

    fn run(self, replaces: Option<i64>, failed: &mpsc::Sender<String>) {
        let Self {
            data_dir: thread_data_dir,
            broker: thread_broker,
            store: thread_store,
            run_id,
            agent: (kind, model, effort),
            watchdog,
            timeouts,
            options,
            guard,
        } = self;
        let provider =
            crate::adapter::adapter_for_with_effort(kind, model.as_deref(), effort, &timeouts);
        let watchdog = watchdog.map(|(kind, model, effort)| {
            adapter_for_with_model_effort(kind, model.as_deref(), effort)
        });
        let res = continue_run(
            &thread_store,
            &run_id,
            provider.as_ref(),
            watchdog.as_deref(),
            &options,
            &mut |progress| {
                if let Ok(mut b) = thread_broker.lock() {
                    b.broadcast(&ServerMessage::Progress {
                        run_id: run_id.clone(),
                        progress: bound_progress_for_wire(progress),
                    });
                }
            },
        );

        if let (Err(err), Some(marker)) = (&res, replaces) {
            let back = thread_store
                .get_run(&run_id)
                .map_err(crate::engine::EngineError::from)
                .and_then(|run| match run {
                    Some(run) => crate::rewind::bring_back_unreplaced(&thread_store, &run, marker),
                    None => Ok(false),
                });
            match back {
                Ok(true) => _ = failed.send(told(err)),
                Ok(false) => {}
                Err(lost) => _ = failed.send(format!("{} {}", told(err), told(&lost))),
            }
        }
        drop(guard);

        match res {
            Ok(updated) => {
                notify_root_run_finished(&thread_data_dir, &updated);
                if let Ok(mut b) = thread_broker.lock() {
                    b.broadcast(&ServerMessage::RunCompleted {
                        run: updated.clone(),
                    });
                }
                let snapshot = build_snapshot(&thread_data_dir, 50, &thread_broker);
                if let Ok(mut b) = thread_broker.lock() {
                    b.broadcast(&snapshot);
                }
                wake_after_run_finished(
                    &thread_data_dir,
                    &thread_broker,
                    &updated.id,
                    updated.parent_run_id.as_deref(),
                    true,
                );
            }
            Err(err) => {
                if let Ok(mut b) = thread_broker.lock() {
                    b.broadcast(&ServerMessage::Error {
                        message: err.to_string(),
                    });
                }
                let _ = crate::inbox::disarm_wake_on_restart(&thread_data_dir, &run_id);
                // Its turn did not begin, and the next one would not either.
                let waits = thread_store.get_run(&run_id).ok().flatten();
                if waits.is_some_and(|run| run.status == RunStatus::Waiting) {
                    end_waiting(&thread_store, &thread_data_dir, &run_id, &err.to_string());
                }
                notify_parent_after_error(&thread_data_dir, &run_id);
                let parent_id = run_parent_id(&thread_data_dir, &run_id, None);
                wake_after_run_finished(
                    &thread_data_dir,
                    &thread_broker,
                    &run_id,
                    parent_id.as_deref(),
                    false,
                );
            }
        }
    }
}

fn execute_merge(
    data_dir: &Path,
    broker: &Arc<Mutex<Broker>>,
    run_id: &str,
    squash: bool,
) -> ServerMessage {
    let _op_guard = match ActiveOpGuard::try_enter(broker) {
        Ok(guard) => guard,
        Err(message) => return ServerMessage::Error { message },
    };
    let store = match SqliteStore::open(&data_dir.join("state.db")) {
        Ok(s) => s,
        Err(err) => {
            return ServerMessage::Error {
                message: err.to_string(),
            }
        }
    };

    let run = match store.find_run_by_prefix(run_id) {
        Ok(Some(r)) => r,
        Ok(None) => {
            return ServerMessage::Error {
                message: format!("run '{run_id}' not found"),
            }
        }
        Err(err) => {
            return ServerMessage::Error {
                message: err.to_string(),
            }
        }
    };

    let _merge_lock = match ProjectMergeGuard::try_enter(broker, &run.project_root) {
        Ok(guard) => guard,
        Err(message) => return ServerMessage::Error { message },
    };
    let _run_lock = match MergingRunsGuard::try_enter(broker, vec![run.id.clone()]) {
        Ok(guard) => guard,
        Err(message) => return ServerMessage::Error { message },
    };

    if !matches!(run.status, RunStatus::ReadyForMerge | RunStatus::Completed) {
        return ServerMessage::Error {
            message: format!(
                "run '{}' is '{}', expected 'ready_for_merge' or 'completed'",
                run.id,
                run.status.as_str()
            ),
        };
    }

    let (Some(branch_name), Some(base_branch)) =
        (run.branch_name.as_deref(), run.base_branch.as_deref())
    else {
        return ServerMessage::Error {
            message: format!("run '{}' has no isolated git worktree branch", run.id),
        };
    };
    if let Some(message) = crate::diff_review::merge_objection(data_dir, &run) {
        return ServerMessage::Error { message };
    }

    let stacked = Stacked::on(
        &store,
        &run.project_root,
        Some(branch_name),
        Some(base_branch),
    );
    if let Err(err) = merge_worktree_branch_with_options(
        &run.project_root,
        run.worktree_path.as_deref(),
        branch_name,
        base_branch,
        squash,
    ) {
        return ServerMessage::Error {
            message: err.to_string(),
        };
    }

    if let Err(err) = stacked.forget(&store, &run.id) {
        return ServerMessage::Error {
            message: err.to_string(),
        };
    }
    if run.status != RunStatus::Completed {
        if let Err(err) = store.transition_run_status(&run.id, RunStatus::Completed, None, None) {
            return ServerMessage::Error {
                message: err.to_string(),
            };
        }
    }

    let _ = capture_merge_memory(&store, &run, branch_name, base_branch);
    if ProjectConfig::load_from_dir(&run.project_root)
        .ok()
        .flatten()
        .is_some_and(|c| c.docs.enabled)
    {
        let _ = crate::docs::evaluate_and_record_docs_gate(&run.project_root, "merge", None);
    }

    let msg = if squash {
        format!("Squash merged {branch_name} into {base_branch}")
    } else {
        format!("Merged {branch_name} into {base_branch}")
    };
    let snapshot = build_snapshot(data_dir, 50, broker);
    if let Ok(mut b) = broker.lock() {
        b.broadcast(&snapshot);
    }

    ServerMessage::Merged {
        run_id: run.id,
        message: msg,
    }
}

/// Merges queued runs project by project. `lock_project` guards one project's merge and may
/// refuse it. A project that cannot be merged holds back only its own runs. Each merged run is
/// recorded, and every outcome reported, before the next project starts.
pub fn merge_queued_runs<Guard>(
    store: &SqliteStore,
    data_dir: &Path,
    runs: Vec<RunRecord>,
    squash: bool,
    lock_project: impl Fn(&Path, &[RunRecord]) -> Result<Guard, String>,
    mut on_outcome: impl FnMut(&Path, &MergeQueueOutcome),
) {
    for (project_root, group) in group_runs_by_project(runs) {
        let (group, objected): (Vec<_>, Vec<_>) = group
            .into_iter()
            .map(|run| {
                let objection = crate::diff_review::merge_objection(data_dir, &run);
                (run, objection)
            })
            .partition(|(_, objection)| objection.is_none());
        for (run, objection) in objected {
            let outcome = MergeQueueOutcome {
                run_id: run.id,
                branch_name: run.branch_name.unwrap_or_default(),
                status: MergeQueueStatus::Error(objection.unwrap_or_default()),
            };
            on_outcome(&project_root, &outcome);
        }
        let group: Vec<RunRecord> = group.into_iter().map(|(run, _)| run).collect();
        if group.is_empty() {
            continue;
        }
        let held_back = |status: MergeQueueStatus| {
            group
                .iter()
                .map(|run| MergeQueueOutcome {
                    run_id: run.id.clone(),
                    branch_name: run.branch_name.clone().unwrap_or_default(),
                    status: status.clone(),
                })
                .collect()
        };
        // Before the queue rebases a branch, which gives its commits other names.
        let stacked: HashMap<String, Stacked> = group
            .iter()
            .map(|run| {
                let (branch, base) = (run.branch_name.as_deref(), run.base_branch.as_deref());
                let stacked = Stacked::on(store, &project_root, branch, base);
                (run.id.clone(), stacked)
            })
            .collect();
        let outcomes: Vec<MergeQueueOutcome> = match lock_project(&project_root, &group) {
            Ok(_guard) => merge_project_runs(&project_root, data_dir, &group, squash)
                .unwrap_or_else(|reason| held_back(MergeQueueStatus::NotVerified(reason))),
            Err(reason) => held_back(MergeQueueStatus::Error(reason)),
        };
        for mut outcome in outcomes {
            if outcome.status == MergeQueueStatus::Merged {
                let stacked = &stacked[&outcome.run_id];
                if let Err(err) = record_merged_run(store, &outcome.run_id, stacked) {
                    outcome.status = MergeQueueStatus::Error(format!(
                        "merged, but the run could not be updated: {err}"
                    ));
                }
            }
            on_outcome(&project_root, &outcome);
        }
    }
}

fn record_merged_run(
    store: &SqliteStore,
    run_id: &str,
    stacked: &Stacked,
) -> Result<(), StoreError> {
    stacked.forget(store, run_id)?;
    store.transition_run_status(run_id, RunStatus::Completed, None, None)
}

/// Merges one project's queued runs with that project's config, verifying each branch inside
/// the sandbox the user configured. An error means that nothing was verified or merged.
fn merge_project_runs(
    project_root: &Path,
    data_dir: &Path,
    runs: &[RunRecord],
    squash: bool,
) -> Result<Vec<MergeQueueOutcome>, String> {
    let config =
        ProjectConfig::load_for_new_run(project_root, data_dir).map_err(|e| e.to_string())?;
    config.verify.require_approved()?;
    let _sandbox_guard = config.defaults.enter_sandbox(data_dir);
    let items: Vec<MergeQueueItem> = runs
        .iter()
        .filter_map(|r| {
            Some(MergeQueueItem {
                run_id: r.id.clone(),
                worktree_path: r.worktree_path.clone()?,
                branch_name: r.branch_name.clone()?,
                base_branch: r.base_branch.clone()?,
            })
        })
        .collect();
    Ok(process_merge_queue(
        project_root,
        &items,
        &config.verify.commands,
        squash,
    ))
}

/// Groups queued runs by their project root, preserving insertion order within
/// each group and deterministic project ordering via `BTreeMap`.
fn group_runs_by_project(runs: Vec<RunRecord>) -> BTreeMap<PathBuf, Vec<RunRecord>> {
    let mut groups: BTreeMap<PathBuf, Vec<RunRecord>> = BTreeMap::new();
    for run in runs {
        groups
            .entry(run.project_root.clone())
            .or_default()
            .push(run);
    }
    groups
}

/// Result of checking a queued run's persisted branch metadata against the real git repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeRunGitState {
    /// The branch exists and still has real work to merge.
    Eligible,
    /// The project root is missing or no longer a git repository.
    MissingProjectRoot,
    /// `refs/heads/<branch_name>` no longer exists in the repository.
    MissingBranch,
    /// The base branch or the commit range cannot be resolved safely.
    MissingBaseBranch,
    /// The branch has zero commits ahead of base and its worktree is clean.
    AlreadyMerged,
    /// The base does not have the commits, but the default branch of the repository does.
    InDefaultBranch,
}

impl MergeRunGitState {
    /// Returns `true` when the branch can still be offered to the merge queue.
    pub const fn is_mergeable(self) -> bool {
        matches!(self, Self::Eligible)
    }

    /// Returns `true` when the stored record is dead or already merged and safe to reconcile.
    pub const fn is_stale(self) -> bool {
        matches!(
            self,
            Self::MissingProjectRoot | Self::MissingBranch | Self::AlreadyMerged
        )
    }
}

fn git_stdout(dir: &Path, args: &[&str]) -> Option<String> {
    if !dir.is_dir() {
        return None;
    }
    let output = crate::git::command(dir, args).ok()?.output().ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn git_succeeds(dir: &Path, args: &[&str]) -> bool {
    git_stdout(dir, args).is_some()
}

/// Validates a run's persisted branch metadata against the actual git repository.
pub fn merge_run_git_state(run: &RunRecord) -> MergeRunGitState {
    let (Some(branch_name), Some(base_branch)) =
        (run.branch_name.as_deref(), run.base_branch.as_deref())
    else {
        return MergeRunGitState::MissingBranch;
    };
    if branch_name.trim().is_empty() || base_branch.trim().is_empty() {
        return MergeRunGitState::MissingBranch;
    }

    let project_root = &run.project_root;
    if !project_root.is_dir() || !git_succeeds(project_root, &["rev-parse", "--git-dir"]) {
        return MergeRunGitState::MissingProjectRoot;
    }

    let branch_ref = format!("refs/heads/{branch_name}");
    if !git_succeeds(
        project_root,
        &["show-ref", "--verify", "--quiet", &branch_ref],
    ) {
        return MergeRunGitState::MissingBranch;
    }

    let base_commit = format!("{base_branch}^{{commit}}");
    if !git_succeeds(
        project_root,
        &["rev-parse", "--verify", "--quiet", &base_commit],
    ) {
        // A session whose work went into the default branch by hand can be deleted since.
        let defaults = crate::workspace::default_branches(project_root);
        return match defaults.iter().any(|target| has_all_of(run, target)) {
            true => MergeRunGitState::InDefaultBranch,
            false => MergeRunGitState::MissingBaseBranch,
        };
    }

    let range = format!("{base_branch}..{branch_name}");
    let count = git_stdout(project_root, &["rev-list", "--count", &range])
        .and_then(|out| out.trim().parse::<u64>().ok());
    match count {
        None => MergeRunGitState::MissingBaseBranch,
        Some(0) => {
            let dirty = run
                .worktree_path
                .as_deref()
                .is_some_and(crate::workspace::worktree_has_uncommitted_changes);
            if dirty {
                MergeRunGitState::Eligible
            } else {
                MergeRunGitState::AlreadyMerged
            }
        }
        Some(_) => {
            let defaults = crate::workspace::default_branches(project_root);
            if defaults.iter().any(|target| has_all_of(run, target)) {
                MergeRunGitState::InDefaultBranch
            } else {
                MergeRunGitState::Eligible
            }
        }
    }
}

/// Whether `target` has every commit of the run, and its worktree nothing more.
fn has_all_of(run: &RunRecord, target: &str) -> bool {
    let Some(branch) = run.branch_name.as_deref().filter(|name| *name != target) else {
        return false;
    };
    let commit = |name: &str| format!("{name}^{{commit}}");
    let (branch, target) = (commit(branch), commit(target));
    let args = ["merge-base", "--is-ancestor", &branch, &target];
    let worktree = run.worktree_path.as_deref();
    git_succeeds(&run.project_root, &args)
        && !worktree.is_some_and(crate::workspace::worktree_has_uncommitted_changes)
}

/// Ends the wait of runs whose work was merged without Dingo: into their base, into the default
/// branch, or into the branch of the session that started them. Their folder and branch stay.
/// Returns how many there were.
fn finish_merged_runs(data_dir: &Path, broker: &Arc<Mutex<Broker>>) -> usize {
    let Ok(store) = SqliteStore::open(&data_dir.join("state.db")) else {
        return 0;
    };
    let active = broker_active_runs(broker);
    let runs = store.runs_ready_to_merge().unwrap_or_default();
    let mut finished = 0;
    for run in runs.iter().filter(|run| !active.contains(&run.id)) {
        let in_session = || {
            let parent = store.get_run(run.parent_run_id.as_deref()?).ok()??;
            Some(has_all_of(run, &parent.branch_name?))
        };
        let merged = match merge_run_git_state(run) {
            MergeRunGitState::AlreadyMerged | MergeRunGitState::InDefaultBranch => true,
            MergeRunGitState::Eligible => in_session().unwrap_or(false),
            _ => false,
        };
        let done = RunStatus::Completed;
        if merged
            && store
                .transition_run_status(&run.id, done, None, None)
                .is_ok()
        {
            finished += 1;
        }
    }
    if finished > 0 {
        let snapshot = build_snapshot(data_dir, 50, broker);
        if let Ok(mut b) = broker.lock() {
            b.broadcast(&snapshot);
        }
    }
    finished
}

fn is_live_merge_candidate(run: &RunRecord, active_ids: &HashSet<String>) -> bool {
    !active_ids.contains(&run.id)
        && matches!(run.status, RunStatus::ReadyForMerge | RunStatus::Completed)
        && run.branch_name.is_some()
        && run.base_branch.is_some()
        && run.worktree_path.is_some()
}

/// How many of the latest runs the merge queue looks at.
const MERGE_QUEUE_RUN_LIMIT: usize = 2000;

/// Clears stored worktree/branch metadata for dead or already-merged run records.
///
/// Only records that are provably stale (missing repo, deleted branch, or zero commits with a
/// clean worktree) are reconciled. Runs with uncommitted work or missing base refs are left intact.
pub fn reconcile_stale_merge_runs(
    store: &SqliteStore,
    active_ids: &HashSet<String>,
) -> Result<usize, String> {
    let mut runs = store
        .list_runs(MERGE_QUEUE_RUN_LIMIT)
        .map_err(|e| e.to_string())?;
    runs.reverse();
    let mut cleared = 0usize;
    for run in runs {
        // Read again: the run it is based on may be forgotten since, which gave it another base.
        let Some(run) = store.get_run(&run.id).map_err(|e| e.to_string())? else {
            continue;
        };
        if active_ids.contains(&run.id)
            || !matches!(run.status, RunStatus::ReadyForMerge | RunStatus::Completed)
            || run.branch_name.is_none()
            || run.base_branch.is_none()
            || run.worktree_path.is_none()
        {
            continue;
        }
        if merge_run_git_state(&run).is_stale() {
            let (branch, base) = (run.branch_name.as_deref(), run.base_branch.as_deref());
            Stacked::on(store, &run.project_root, branch, base)
                .forget(store, &run.id)
                .map_err(|e| e.to_string())?;
            if run.status == RunStatus::ReadyForMerge {
                store
                    .transition_run_status(&run.id, RunStatus::Completed, None, None)
                    .map_err(|e| e.to_string())?;
            }
            cleared += 1;
        }
    }
    Ok(cleared)
}

/// Returns every run whose isolated branch can still be merged, oldest first.
///
/// Runs in `active_ids`, not mergeable by status, missing a worktree branch, or stale
/// against the real git repository are excluded.
pub fn eligible_merge_runs(
    store: &SqliteStore,
    active_ids: &HashSet<String>,
) -> Result<Vec<RunRecord>, String> {
    let mut runs = store
        .list_runs(MERGE_QUEUE_RUN_LIMIT)
        .map_err(|e| e.to_string())?;
    runs.reverse();
    Ok(runs
        .into_iter()
        .filter(|r| is_live_merge_candidate(r, active_ids) && merge_run_git_state(r).is_mergeable())
        .collect())
}

fn broker_active_runs(broker: &Arc<Mutex<Broker>>) -> HashSet<String> {
    broker
        .lock()
        .map(|b| b.active_runs.iter().cloned().collect())
        .unwrap_or_default()
}

/// Narrows the eligible pool to the branches a user approved in the preview.
///
/// `None` keeps the legacy "merge every eligible run" behaviour. `Some(ids)`
/// rejects the whole batch when any id is not eligible, so a stale preview can
/// never silently merge a different branch.
fn select_approved_merge_runs(
    pool: Vec<RunRecord>,
    approved_run_ids: Option<&[String]>,
) -> Result<Vec<RunRecord>, String> {
    let Some(ids) = approved_run_ids else {
        return Ok(pool);
    };
    if ids.is_empty() {
        return Err("select at least one branch to merge".to_owned());
    }

    let requested: HashSet<&str> = ids.iter().map(String::as_str).collect();
    let available: HashSet<&str> = pool.iter().map(|r| r.id.as_str()).collect();
    let mut missing: Vec<&str> = requested
        .iter()
        .copied()
        .filter(|id| !available.contains(id))
        .collect();
    if !missing.is_empty() {
        missing.sort_unstable();
        return Err(format!(
            "not eligible for merge (already merged, active, or missing a worktree branch): {}",
            missing.join(", ")
        ));
    }

    Ok(pool
        .into_iter()
        .filter(|r| requested.contains(r.id.as_str()))
        .collect())
}

/// Builds the read-only preview shown before a merge-queue run starts.
fn collect_merge_candidates(
    data_dir: &Path,
    broker: &Arc<Mutex<Broker>>,
) -> Result<Vec<MergeQueueCandidate>, String> {
    let store = SqliteStore::open(&data_dir.join("state.db")).map_err(|e| e.to_string())?;
    let mut verify_by_project: HashMap<PathBuf, (Vec<String>, Option<String>)> = HashMap::new();
    let mut candidates = Vec::new();

    for run in eligible_merge_runs(&store, &broker_active_runs(broker))? {
        let (Some(branch_name), Some(base_branch)) =
            (run.branch_name.clone(), run.base_branch.clone())
        else {
            continue;
        };
        let (verify_commands, verify_blocked) = verify_by_project
            .entry(run.project_root.clone())
            .or_insert_with(
                || match ProjectConfig::load_for_new_run(&run.project_root, data_dir) {
                    Ok(config) => {
                        let blocked = config.verify.require_approved().err();
                        (config.verify.commands, blocked)
                    }
                    Err(err) => (Vec::new(), Some(err.to_string())),
                },
            )
            .clone();
        let verify_blocked = verify_blocked.or_else(|| {
            crate::workspace::missing_worktree(run.worktree_path.as_deref()?, &branch_name)
        });
        let last_verification = store
            .list_verifications(&run.id)
            .ok()
            .and_then(|results| results.into_iter().last());
        candidates.push(MergeQueueCandidate {
            name: run.display_name(),
            run_id: run.id,
            project_root: run.project_root,
            branch_name,
            base_branch,
            status: run.status,
            summary: run.summary,
            verify_commands,
            verify_blocked,
            last_verification,
        });
    }

    Ok(candidates)
}

fn execute_merge_queue(
    data_dir: &Path,
    broker: &Arc<Mutex<Broker>>,
    squash: bool,
    approved_run_ids: Option<Vec<String>>,
) -> Result<(), String> {
    let _op_guard = ActiveOpGuard::try_enter(broker)?;
    let store = SqliteStore::open(&data_dir.join("state.db")).map_err(|e| e.to_string())?;
    let active_ids = broker_active_runs(broker);
    let _ = reconcile_stale_merge_runs(&store, &active_ids)?;
    let queued_runs = eligible_merge_runs(&store, &active_ids)?;
    let queued_runs = select_approved_merge_runs(queued_runs, approved_run_ids.as_deref())?;

    if queued_runs.is_empty() {
        return Err("no pending worktree branches queued for merge".to_owned());
    }

    let mut merged = 0usize;
    let mut conflicts = 0usize;
    let mut verify_failed = 0usize;
    let mut errors = 0usize;
    let mut not_verified = 0usize;
    // One line per project and reason, since every run of a blocked project has the same one.
    let mut held_back: Vec<String> = Vec::new();

    merge_queued_runs(
        &store,
        data_dir,
        queued_runs,
        squash,
        |project_root, group| {
            let merge_lock = ProjectMergeGuard::try_enter(broker, project_root)?;
            let group_ids = group.iter().map(|r| r.id.clone()).collect();
            Ok((merge_lock, MergingRunsGuard::try_enter(broker, group_ids)?))
        },
        |project_root, outcome| {
            let (count, reason) = match &outcome.status {
                MergeQueueStatus::Merged => (&mut merged, None),
                MergeQueueStatus::Conflict(_) => (&mut conflicts, None),
                MergeQueueStatus::VerificationFailed(_) => (&mut verify_failed, None),
                MergeQueueStatus::Error(reason) => (&mut errors, Some(reason)),
                MergeQueueStatus::NotVerified(reason) => (&mut not_verified, Some(reason)),
            };
            *count += 1;
            if let Some(reason) = reason {
                let line = format!("{}: {}", project_root.display(), reason.trim());
                if !held_back.contains(&line) {
                    held_back.push(line);
                }
            }
        },
    );

    let mut summary = format!(
        "Merge queue: merged={merged}, conflicts={conflicts}, verify_failed={verify_failed}, errors={errors}, not_verified={not_verified}"
    );
    for line in held_back {
        summary.push_str("; ");
        summary.push_str(&line);
    }
    if let Ok(mut b) = broker.lock() {
        b.broadcast(&ServerMessage::MergeQueueCompleted { summary });
    }
    let snapshot = build_snapshot(data_dir, 50, broker);
    if let Ok(mut b) = broker.lock() {
        b.broadcast(&snapshot);
    }

    Ok(())
}

fn execute_rewind(
    data_dir: &Path,
    broker: &Arc<Mutex<Broker>>,
    run_id: &str,
    apply: impl FnOnce(
        &SqliteStore,
        &crate::store::RunRecord,
    ) -> Result<crate::store::CheckpointRecord, crate::engine::EngineError>,
) -> Result<(), String> {
    let store = SqliteStore::open(&data_dir.join("state.db")).map_err(|e| e.to_string())?;
    let run = store
        .find_run_by_prefix(run_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("run '{run_id}' not found"))?;

    // Serialize against follow-ups without holding the broker lock during Git I/O.
    let reservation = ActiveRunGuard::try_reserve_existing(
        Arc::clone(broker),
        run.id.clone(),
        Arc::new(AtomicBool::new(false)),
        usize::MAX,
    )?;
    let cp = apply(&store, &run).map_err(|e| e.to_string())?;
    drop(reservation);
    if let Ok(mut b) = broker.lock() {
        b.broadcast(&ServerMessage::Rewound {
            run_id: run.id,
            commit_sha: cp.commit_sha,
            label: cp.label,
        });
    }
    let snapshot = build_snapshot(data_dir, 50, broker);
    if let Ok(mut b) = broker.lock() {
        b.broadcast(&snapshot);
    }

    Ok(())
}

/// How long a turn may take to stop before a change of its conversation is given up.
const STOP_WAIT: Duration = Duration::from_secs(30);

/// Stops the turn of a run, if one is under way, and keeps the next one out until the guard is
/// dropped.
fn stop_and_reserve(
    data_dir: &Path,
    broker: &Arc<Mutex<Broker>>,
    run_id: &str,
) -> Result<ActiveRunGuard, String> {
    let deadline = Instant::now() + STOP_WAIT;
    loop {
        let under_way = broker
            .lock()
            .map_err(|_| "broker lock poisoned".to_owned())?
            .active_cancels
            .get(run_id)
            .cloned();
        match under_way {
            None => {
                let reserved = ActiveRunGuard::try_reserve_existing(
                    Arc::clone(broker),
                    run_id.to_owned(),
                    Arc::new(AtomicBool::new(false)),
                    usize::MAX,
                );
                if let Ok(guard) = reserved {
                    return Ok(guard);
                }
            }
            // It can have ended since the look, and that is as good.
            Some(stop) if !stop.load(Ordering::Relaxed) => {
                let _ = execute_cancel(data_dir, broker, run_id);
            }
            Some(_) => {}
        }
        if Instant::now() >= deadline {
            return Err(
                "The agent did not stop in time, so the chat is unchanged. Try again in a moment."
                    .to_owned(),
            );
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn session_to_change(data_dir: &Path, run_id: &str) -> Result<(SqliteStore, RunRecord), String> {
    let store = SqliteStore::open(&data_dir.join("state.db")).map_err(|e| e.to_string())?;
    let run = store
        .find_run_by_prefix(run_id)
        .map_err(|e| e.to_string())?
        .ok_or("This session no longer exists.")?;
    Ok((store, run))
}

/// How long the new message may take to get into the conversation before the answer goes out.
const BEGIN_WAIT: Duration = Duration::from_secs(10);

/// Everything that can refuse the request is asked before the turn is stopped, and again when
/// nothing can change any more. The new turn is ready before anything is taken back, and when it
/// ends before it has begun, the old messages come back.
fn execute_take_back(
    data_dir: &Path,
    broker: &Arc<Mutex<Broker>>,
    ask: &TakeBack,
) -> Result<(String, Option<i64>, Option<u64>), String> {
    let (store, run) = session_to_change(data_dir, &ask.run_id)?;
    // The chat of a private session has the texts as they were accepted.
    let typed: Vec<&UserText> = ask.own.iter().chain(&ask.prompt).collect();
    let accepted = crate::private_chat::accept_all(data_dir, &run.project_root, &typed);
    let mut own = accepted.map_err(|err| err.to_string())?;
    let prompt = ask.prompt.as_ref().and_then(|_| own.pop());
    let left = prompt.as_ref().and_then(Accepted::left);
    let find = |run: &RunRecord| {
        crate::rewind::Messages::find(&store, run, ask.before_seq, ask.seen_seq, &own)
            .map_err(|e| told(&e))
    };
    find(&run)?;
    let config =
        ProjectConfig::load_for_new_run(&run.project_root, data_dir).map_err(|e| e.to_string())?;

    let guard = stop_and_reserve(data_dir, broker, &run.id)?;
    let (own_store, run) = session_to_change(data_dir, &run.id)?;
    let take_back = |run: &RunRecord| {
        find(run)?
            .take_back(&store, run, ask.restore_files)
            .map_err(|e| told(&e))
    };
    let kept = |marker: i64| (!ask.restore_files).then_some(marker);
    let Some(prompt) = prompt else {
        let marker = take_back(&run)?;
        return Ok((run.id, kept(marker), None));
    };
    let id = run.id.clone();
    let turn = prepare_follow(
        data_dir,
        broker,
        own_store,
        run,
        config,
        guard,
        prompt,
        ask.no_review,
    )?;
    let (_, run) = session_to_change(data_dir, &id)?;
    let marker = take_back(&run)?;
    let failure = turn.start(Some(marker));
    let deadline = Instant::now() + BEGIN_WAIT;
    loop {
        match failure.recv_timeout(Duration::from_millis(50)) {
            Ok(why) => {
                let files = match ask.restore_files {
                    true => " Their file changes stay undone.",
                    false => "",
                };
                return Err(format!(
                    "The new message could not start, so the old ones are back.{files} {why}"
                ));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let since = store.list_events_after(&id, marker).unwrap_or_default();
                if crate::rewind::is_replaced(&since, marker) || Instant::now() >= deadline {
                    break;
                }
            }
        }
    }
    Ok((id, kept(marker), left))
}

fn execute_bring_back(
    data_dir: &Path,
    broker: &Arc<Mutex<Broker>>,
    run_id: &str,
    marker: i64,
) -> Result<(String, Option<i64>), String> {
    let (store, run) = session_to_change(data_dir, run_id)?;
    let _guard = stop_and_reserve(data_dir, broker, &run.id)?;
    let (_, run) = session_to_change(data_dir, &run.id)?;
    crate::rewind::bring_back(&store, &run, marker).map_err(|e| told(&e))?;
    Ok((run.id, None))
}

fn reply_conversation_changed(
    data_dir: &Path,
    broker: &Arc<Mutex<Broker>>,
    writer: &mut ClientWriter,
    req_id: &Option<String>,
    changed: Result<(String, Option<i64>), String>,
) {
    let reply = match changed {
        Ok((run_id, marker)) => ServerMessage::ConversationChanged { run_id, marker },
        Err(message) => ServerMessage::Error { message },
    };
    send_reply(writer, req_id.as_deref(), &reply);
    let snapshot = build_snapshot(data_dir, 50, broker);
    if let Ok(mut b) = broker.lock() {
        b.broadcast(&snapshot);
    }
}

fn execute_compact(
    data_dir: &Path,
    broker: &Arc<Mutex<Broker>>,
    run_id: &str,
) -> Result<(), String> {
    let store = SqliteStore::open(&data_dir.join("state.db")).map_err(|err| err.to_string())?;

    let run = store
        .find_run_by_prefix(run_id)
        .map_err(|err| err.to_string())?
        .ok_or_else(|| format!("run '{run_id}' not found"))?;

    if let Ok(b) = broker.lock() {
        if b.active_runs.contains(&run.id) {
            return Err(format!("run '{}' is active; wait for it to finish", run.id));
        }
    }

    let summary = compact_run(&store, &run.id).map_err(|err| err.to_string())?;

    if let Ok(mut b) = broker.lock() {
        b.broadcast(&ServerMessage::Compacted {
            run_id: run.id,
            summary,
        });
    }
    let snapshot = build_snapshot(data_dir, 50, broker);
    if let Ok(mut b) = broker.lock() {
        b.broadcast(&snapshot);
    }

    Ok(())
}

/// Stops a run that waits to go on by itself. `false` when it does not wait.
fn stop_waiting_run(
    data_dir: &Path,
    broker: &Arc<Mutex<Broker>>,
    run_id: &str,
    wakes_lead: bool,
) -> Result<bool, String> {
    let store = SqliteStore::open(&data_dir.join("state.db")).map_err(|e| e.to_string())?;
    let stopped = store
        .stop_waiting(run_id, StoppedBy::User)
        .map_err(|e| e.to_string())?;
    if !stopped {
        return Ok(false);
    }
    notify_parent_after_error(data_dir, run_id);
    if let Some(parent) = run_parent_id(data_dir, run_id, None).filter(|_| wakes_lead) {
        wake_or_warn(data_dir, broker, &parent);
    }
    let snapshot = build_snapshot(data_dir, 200, broker);
    if let Ok(mut b) = broker.lock() {
        b.broadcast(&ServerMessage::Cancelled {
            run_id: run_id.to_owned(),
        });
        b.broadcast(&snapshot);
    }
    Ok(true)
}

/// Stops the subagents below a run that wait, since they would start again after the user has
/// stopped their lead. Those at work are runs of their own and go on.
fn stop_waiting_below(
    data_dir: &Path,
    broker: &Arc<Mutex<Broker>>,
    run_id: &str,
) -> Result<bool, String> {
    let store = SqliteStore::open(&data_dir.join("state.db")).map_err(|e| e.to_string())?;
    let waiting = store.waiting_below(run_id).map_err(|e| e.to_string())?;
    for id in &waiting {
        // It can have started or ended since the look.
        if let Err(err) = stop_one_run(data_dir, broker, id, false) {
            eprintln!("dingo: waiting run {id} was not stopped: {err}");
        }
    }
    if !waiting.is_empty() {
        // The news about them would let the lead go on, and start the work again.
        let _ = crate::inbox::disarm_wake_on_restart(data_dir, run_id);
    }
    Ok(!waiting.is_empty())
}

/// Stops a run, and with it the subagents that wait.
fn execute_cancel(
    data_dir: &Path,
    broker: &Arc<Mutex<Broker>>,
    run_id: &str,
) -> Result<(), String> {
    let id = SqliteStore::open(&data_dir.join("state.db"))
        .ok()
        .and_then(|store| store.find_run_by_prefix(run_id).ok().flatten())
        .map_or_else(|| run_id.to_owned(), |run| run.id);
    // The lead first: from then on no subagent of it begins to wait.
    let stopped = stop_one_run(data_dir, broker, run_id, true);
    if stop_waiting_below(data_dir, broker, &id)? {
        return Ok(());
    }
    stopped
}

fn stop_one_run(
    data_dir: &Path,
    broker: &Arc<Mutex<Broker>>,
    run_id: &str,
    wakes_lead: bool,
) -> Result<(), String> {
    // Resolve any SQLite prefix lookup BEFORE taking the broker mutex so we never
    // hold the broker lock across blocking database I/O.
    let db_resolved: Option<String> = SqliteStore::open(&data_dir.join("state.db"))
        .ok()
        .and_then(|s| s.find_run_by_prefix(run_id).ok().flatten())
        .map(|r| r.id);
    // First, or it could start between the two looks. A turn that begins now has its flag below.
    let waited = match db_resolved.as_deref() {
        Some(id) => stop_waiting_run(data_dir, broker, id, wakes_lead)?,
        None => false,
    };
    // Between two messages there is no run to stop, only what the agent left running.
    let background = db_resolved
        .as_deref()
        .is_some_and(crate::adapter::kept::end);

    let b = broker
        .lock()
        .map_err(|_| "broker lock poisoned".to_owned())?;

    let exact = b.active_cancels.contains_key(run_id)
        || b.active_goals.contains_key(run_id)
        || b.active_workflows.contains_key(run_id);

    let resolved = if exact {
        Some(run_id.to_owned())
    } else {
        let mut matches: Vec<String> = b
            .active_cancels
            .keys()
            .chain(b.active_goals.keys())
            .chain(b.active_workflows.keys())
            .filter(|id| id.starts_with(run_id))
            .cloned()
            .collect();
        matches.sort();
        matches.dedup();
        if matches.len() == 1 {
            matches.pop()
        } else if matches.len() > 1 {
            return Err(format!("run prefix '{run_id}' is ambiguous"));
        } else {
            db_resolved.filter(|id| {
                b.active_cancels.contains_key(id)
                    || b.active_goals.contains_key(id)
                    || b.active_workflows.contains_key(id)
            })
        }
    };

    let Some(resolved_id) = resolved else {
        if background || waited {
            return Ok(());
        }
        return Err(format!("run '{run_id}' is not active"));
    };

    let flag = b
        .active_cancels
        .get(&resolved_id)
        .cloned()
        .or_else(|| b.active_goals.get(&resolved_id).cloned())
        .or_else(|| b.active_workflows.get(&resolved_id).cloned());
    drop(b);
    // Before the run or anybody else hears of it: they may close Dingo at once.
    if let Ok(store) = SqliteStore::open(&data_dir.join("state.db")) {
        let _ = store.note_cancel(&resolved_id);
    }
    if let Some(flag) = flag {
        flag.store(true, Ordering::Relaxed);
    }
    if let Ok(mut b) = broker.lock() {
        b.broadcast(&ServerMessage::Cancelled {
            run_id: resolved_id,
        });
    }
    Ok(())
}

fn execute_delete(
    data_dir: &Path,
    broker: &Arc<Mutex<Broker>>,
    run_id: &str,
    force: bool,
) -> Result<(), String> {
    let store = SqliteStore::open(&data_dir.join("state.db")).map_err(|err| err.to_string())?;
    let Some(run) = store
        .find_run_by_prefix(run_id)
        .map_err(|err| err.to_string())?
    else {
        return Err(format!("run '{run_id}' not found"));
    };

    let is_active = broker
        .lock()
        .map_err(|_| "broker lock poisoned".to_owned())?
        .active_ids()
        .contains(&run.id);
    if is_active {
        return Err(format!(
            "run '{}' is active; {}",
            run.display_name(),
            crate::store::HOW_TO_STOP_A_RUN
        ));
    }

    crate::adapter::kept::end(&run.id);
    crate::adapter::kept::forget_logs(&run.id);
    let _ = store.recover_unstarted_runs(crate::engine::DEFAULT_STALE_HEARTBEAT_MS);
    let is_shared = store
        .worktree_shared_for_delete(&run)
        .map_err(|err| err.to_string())?;
    let (branch, base) = (run.branch_name.as_deref(), run.base_branch.as_deref());
    let stacked = Stacked::on(&store, &run.project_root, branch, base);
    crate::workspace::cleanup_unshared_worktree_checked(
        &run.project_root,
        run.worktree_path.as_deref(),
        branch,
        base,
        is_shared,
        force,
    )?;

    // First, since a session without its copy can still be deleted, and a copy without its session
    // would stay for good.
    let stays = crate::private_chat::delete_copy_of(&store, data_dir, &run)?;
    let name = run.display_name();
    let left = store
        .delete_run_rows(&run.id)
        .map_err(|err| err.to_string())?;
    if let Err(err) = stacked.settle(&store) {
        eprintln!("dingo: failed to move the runs based on {}: {err}", run.id);
    }
    // Nobody has to wait for this: the run is gone already.
    thread::spawn(move || store.clean_up_deleted_runs(&left));
    // Clipboard image attachments are keyed by run id; drop them with the run.
    let _ = fs::remove_dir_all(data_dir.join("attachments").join(&run.id));
    // Spilled tool output is keyed by run id too; the run is gone, so sweep it.
    let _ = crate::output_spill::gc_run_spills(data_dir, &run.id);
    crate::turn_context::Heard::forget(data_dir, &run.id);

    if let Ok(mut b) = broker.lock() {
        b.broadcast(&ServerMessage::Deleted {
            run_id: run.id,
            name,
            stays: stays.map(str::to_owned),
        });
    }
    let snapshot = build_snapshot(data_dir, 200, broker);
    if let Ok(mut b) = broker.lock() {
        b.broadcast(&snapshot);
    }
    Ok(())
}

/// Fire-and-forget notification dispatch. Does nothing unless `<data_dir>/notify.toml` parses
/// and enables at least one channel; delivery runs on a detached thread and never blocks.
fn maybe_dispatch_notification(data_dir: &Path, event: crate::notify::NotificationEvent) {
    let path = data_dir.join(crate::notify::NOTIFY_CONFIG_FILE);
    if !path.exists() {
        let on = crate::features::Features::load(data_dir)
            .is_ok_and(|features| features.enabled(crate::features::NOTIFY, None));
        if on && !crate::notify::user_is_looking(data_dir, now_ms()) {
            thread::spawn(move || crate::notify::show_on_this_computer(&event));
        }
        return;
    }
    let Ok(raw) = fs::read_to_string(&path) else {
        return;
    };
    let Ok(cfg) = crate::notify::NotifyConfig::from_toml_str(&raw) else {
        return;
    };
    if !(cfg.macos_enabled || cfg.telegram.enabled || cfg.slack.enabled || cfg.discord.enabled) {
        return;
    }
    thread::spawn(move || {
        let _ = crate::notify::send_notification(&cfg, &event);
    });
}

/// Notifies about a root run that reached a terminal Completed or Failed state.
fn notify_root_run_finished(data_dir: &Path, run: &RunRecord) {
    if run.parent_run_id.is_some()
        || matches!(run.trigger.as_deref(), Some("room" | "room_chat"))
        || !matches!(run.status, RunStatus::Completed | RunStatus::Failed)
    {
        return;
    }
    // A lead can end its turn while a subagent works. It goes on when that one is done.
    let goes_on = run.status == RunStatus::Completed
        && SqliteStore::open(&data_dir.join("state.db"))
            .and_then(|store| store.has_active_children(&run.id))
            .unwrap_or(false);
    if goes_on {
        return;
    }
    // A notification can go through Telegram, Slack or Discord.
    let is_private = crate::private_run::is_private_run(Some(data_dir), &run.project_root);
    let summary = run
        .error
        .clone()
        .or_else(|| run.summary.clone())
        .filter(|_| !is_private)
        .unwrap_or_default();
    maybe_dispatch_notification(
        data_dir,
        crate::notify::NotificationEvent::RunCompleted {
            run_id: run.id.clone(),
            role: run.role_name.clone(),
            status: run.status.as_str().to_owned(),
            summary,
        },
    );
}

/// Appends a visible system note to a run whose `live` approval expired on daemon restart.
///
/// Without this the run history would show a truncated run with no explanation, which is
/// exactly the "silent hanging approval" the persistent runtime request table is meant to end.
fn record_expired_approval_event(store: &SqliteStore, req: &RuntimeRequestRecord) {
    let Ok(Some(run)) = store.get_run(&req.run_id) else {
        return;
    };
    if !matches!(run.status, RunStatus::Running) {
        return;
    }
    let Ok(seq) = store.next_event_seq(&req.run_id) else {
        return;
    };
    let tool = req.tool_name.as_deref().unwrap_or(req.kind.as_str());
    let text = format!(
        "[approval expired on daemon restart] The pending approval for '{tool}' can no longer \
         be answered because the daemon restarted. This run was stopped; re-run the task if \
         the action is still needed."
    );
    let _ = store.append_event(&req.run_id, seq, "system", &AgentEvent::TextDelta { text });
}

/// The run-scoped authority an approval is re-checked against.
struct ApprovalScope {
    actor: ActorContext,
    base_policy: crate::permissions::PermissionPolicy,
    role_limit: PermissionMode,
    workspace: PathBuf,
    control: ControlPaths,
}

impl ApprovalScope {
    /// Loads the run's actor, project policy and workspace. Unknown runs fall back to the
    /// legacy user identity with the default policy.
    fn load(data_dir: &Path, run_id: &str) -> Self {
        let home = crate::config::user_home_dir();
        let run = SqliteStore::open(&data_dir.join("state.db"))
            .ok()
            .and_then(|store| store.get_run(run_id).ok().flatten());
        let Some(run) = run else {
            // Unknown runs never re-validate with Admin authority.
            return Self {
                actor: ActorContext::child_of(&ActorContext::user()),
                base_policy: crate::permissions::PermissionPolicy::default(),
                role_limit: PermissionMode::Auto,
                workspace: data_dir.to_path_buf(),
                control: ControlPaths::new(data_dir, data_dir, home.as_deref()),
            };
        };
        let config = ProjectConfig::load_for_run(&run.project_root, data_dir);
        let actor = ActorContext::for_execution(
            &run,
            crate::engine::alpha_delegate_only_for(&run.role_name, &config),
        );
        Self {
            actor,
            base_policy: load_role_permission_policy(&run.project_root, data_dir, &run.role_name),
            role_limit: role_mode_limit(&run.project_root, &run.role_name),
            workspace: run
                .worktree_path
                .clone()
                .unwrap_or_else(|| run.project_root.clone()),
            control: ControlPaths::new(data_dir, &run.project_root, home.as_deref()),
        }
    }
}

/// Re-evaluates an approval request with the current `policy`: the actor gate must still
/// pass and the mode/effect policy must not deny it.
fn revalidate_approval(
    scope: &ApprovalScope,
    policy: &crate::permissions::PermissionPolicy,
    request: &ApprovalRequest,
) -> Result<(), String> {
    let input: serde_json::Value =
        serde_json::from_str(&request.input_json).unwrap_or(serde_json::Value::Null);
    if let Some(reason) = actor_tool_denial(
        &scope.actor,
        policy,
        &scope.workspace,
        &scope.control,
        &request.tool_name,
        &input,
    ) {
        return Err(reason);
    }
    match evaluate_permission_in_workspace(policy, &scope.workspace, &request.tool_name, &input) {
        PermissionDecision::Deny(reason) => Err(reason),
        PermissionDecision::Allow | PermissionDecision::Ask(_) => Ok(()),
    }
}

fn make_approval_handler(
    data_dir: PathBuf,
    broker: Arc<Mutex<Broker>>,
    cancel_flag: Arc<AtomicBool>,
) -> ApprovalCallback {
    let store = SqliteStore::open(&data_dir.join("state.db")).ok();
    Arc::new(move |req: ApprovalRequest| {
        let req_id = req.request_id.clone();
        let (tx, rx) = mpsc::channel::<bool>();
        let scope = ApprovalScope::load(&data_dir, &req.run_id);
        // Before anyone can see the request: a quick answer finds no record otherwise, and the
        // request stays pending for good.
        if let Some(store) = store.as_ref() {
            let record = RuntimeRequestRecord {
                id: req_id.clone(),
                run_id: req.run_id.clone(),
                kind: "approval".to_owned(),
                tool_name: Some(req.tool_name.clone()),
                summary: req.summary.clone(),
                response_capability: ResponseCapability::Live,
                status: RuntimeRequestStatus::Pending,
                created_at_ms: now_ms(),
                resolved_at_ms: None,
            };
            let _ = store.insert_runtime_request(&record);
        }
        if let Ok(mut b) = broker.lock() {
            if !b.permits_approval(&scope, &req) {
                resolve_persisted_request(store.as_ref(), &req_id, RuntimeRequestStatus::Denied);
                return false;
            }
            b.pending_approvals.insert(
                req_id.clone(),
                PendingApproval {
                    tx,
                    request: req.clone(),
                },
            );
            b.broadcast(&ServerMessage::ApprovalRequested {
                request: req.clone(),
            });
        } else {
            resolve_persisted_request(store.as_ref(), &req_id, RuntimeRequestStatus::Denied);
            return false;
        }

        maybe_dispatch_notification(
            &data_dir,
            crate::notify::NotificationEvent::ApprovalRequested {
                request_id: req_id.clone(),
                title: format!("Approval needed: {}", req.tool_name),
                // See `notify_root_run_finished`.
                detail: match crate::private_run::is_private() {
                    true => String::new(),
                    false => req.summary,
                },
            },
        );

        let _waiting = crate::permissions::WaitingForUser::enter(&req.run_id);
        // No wall-clock deadline: wait until a client answers. Only cancellation or a
        // dropped decision channel ends the wait early.
        loop {
            if cancel_flag.load(Ordering::Relaxed) {
                if let Ok(mut b) = broker.lock() {
                    b.pending_approvals.remove(&req_id);
                }
                resolve_persisted_request(store.as_ref(), &req_id, RuntimeRequestStatus::Denied);
                return false;
            }
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(decision) => return decision,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    resolve_persisted_request(
                        store.as_ref(),
                        &req_id,
                        RuntimeRequestStatus::Denied,
                    );
                    return false;
                }
            }
        }
    })
}

/// Marks a persisted runtime request terminal, ignoring store failures so an approval
/// path never fails because of bookkeeping.
fn resolve_persisted_request(
    store: Option<&SqliteStore>,
    request_id: &str,
    status: RuntimeRequestStatus,
) {
    if let Some(store) = store {
        let _ = store.resolve_runtime_request(request_id, status, now_ms());
    }
}

fn execute_approve(
    data_dir: &Path,
    broker: &Arc<Mutex<Broker>>,
    request_id: &str,
    approved: bool,
) -> Result<(), String> {
    let run_id = broker
        .lock()
        .map_err(|_| "broker lock poisoned".to_owned())?
        .pending_approvals
        .get(request_id)
        .map(|p| p.request.run_id.clone())
        .ok_or_else(|| format!("approval request '{request_id}' not found or already resolved"))?;
    let scope = ApprovalScope::load(data_dir, &run_id);
    let mut b = broker
        .lock()
        .map_err(|_| "broker lock poisoned".to_owned())?;
    let pending = b
        .pending_approvals
        .remove(request_id)
        .ok_or_else(|| format!("approval request '{request_id}' not found or already resolved"))?;
    let blocked = approved && !b.permits_approval(&scope, &pending.request);
    let approved = approved && !blocked;
    let _ = pending.tx.send(approved);
    b.broadcast(&ServerMessage::ApprovalResolved {
        request_id: request_id.to_owned(),
        approved,
    });
    drop(b);
    let status = if approved {
        RuntimeRequestStatus::Approved
    } else {
        RuntimeRequestStatus::Denied
    };
    if let Ok(store) = SqliteStore::open(&data_dir.join("state.db")) {
        resolve_persisted_request(Some(&store), request_id, status);
    }
    if blocked {
        let why = crate::config::check_user_settings(crate::config::user_home_dir().as_deref())
            .map_or_else(|err| format!(": {err}"), |()| String::new());
        return Err(format!(
            "Command blocked by the current Dingo permission policy{why}"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn at_capacity_decision() {
        assert!(!at_capacity(0, 8));
        assert!(!at_capacity(7, 8));
        assert!(at_capacity(8, 8));
        assert!(at_capacity(9, 8));
        assert!(!at_capacity(0, 0));
        assert!(at_capacity(1, 0));
    }

    #[test]
    fn group_capacity_counts_goals_and_workflows() {
        let mut broker = Broker::new();
        assert!(broker.group_capacity_error(2).is_none());
        assert!(broker.group_capacity_error(0).is_none());

        broker
            .active_goals
            .insert("g1".to_owned(), Arc::new(AtomicBool::new(false)));
        assert!(broker.group_capacity_error(2).is_none());

        broker
            .active_workflows
            .insert("w1".to_owned(), Arc::new(AtomicBool::new(false)));
        let err = broker.group_capacity_error(2).expect("capacity error");
        assert!(err.contains("2/2 concurrent goals/workflows"), "{err}");
        assert!(broker.group_capacity_error(0).is_some());
    }

    #[test]
    fn group_try_reserve_allows_one_parented_group_at_cap_one_and_blocks_second() {
        let broker = Arc::new(Mutex::new(Broker::new()));
        let flag1 = Arc::new(AtomicBool::new(false));
        let keys1 = group_cancel_keys(&Some("parent-run".to_owned()));
        assert_eq!(keys1.len(), 2);

        let g1 = ActiveGroupGuard::try_reserve(
            Arc::clone(&broker),
            GroupCancelKind::Workflow,
            keys1,
            flag1,
            1,
        )
        .expect("single parented group must fit under cap=1");

        let flag2 = Arc::new(AtomicBool::new(false));
        let err = ActiveGroupGuard::try_reserve(
            Arc::clone(&broker),
            GroupCancelKind::Goal,
            group_cancel_keys(&None),
            flag2,
            1,
        )
        .err()
        .expect("second group must be rejected under cap=1");
        assert!(err.contains("1/1 concurrent goals/workflows"), "{err}");

        drop(g1);
        assert!(broker.lock().unwrap().group_capacity_error(1).is_none());
    }

    #[test]
    fn active_run_try_reserve_existing_rejects_duplicate_and_overflow() {
        let broker = Arc::new(Mutex::new(Broker::new()));
        let g1 = ActiveRunGuard::try_reserve_existing(
            Arc::clone(&broker),
            "run-1".to_owned(),
            Arc::new(AtomicBool::new(false)),
            1,
        )
        .expect("first reservation succeeds");

        let dup = ActiveRunGuard::try_reserve_existing(
            Arc::clone(&broker),
            "run-1".to_owned(),
            Arc::new(AtomicBool::new(false)),
            4,
        )
        .err()
        .expect("duplicate active run rejected");
        assert!(dup.contains("already active"), "{dup}");

        let cap = ActiveRunGuard::try_reserve_existing(
            Arc::clone(&broker),
            "run-2".to_owned(),
            Arc::new(AtomicBool::new(false)),
            1,
        )
        .err()
        .expect("capacity overflow rejected");
        assert!(cap.contains("at capacity"), "{cap}");

        drop(g1);
        assert!(broker.lock().unwrap().active_runs.is_empty());
    }

    #[test]
    fn project_merge_guard_serializes_same_repo_only() {
        let broker = Arc::new(Mutex::new(Broker::new()));
        let g1 = ProjectMergeGuard::try_enter(&broker, Path::new("/tmp/repo-a")).unwrap();
        assert!(ProjectMergeGuard::try_enter(&broker, Path::new("/tmp/repo-a")).is_err());
        let g2 = ProjectMergeGuard::try_enter(&broker, Path::new("/tmp/repo-b")).unwrap();
        drop(g1);
        drop(g2);
        assert!(ProjectMergeGuard::try_enter(&broker, Path::new("/tmp/repo-a")).is_ok());
    }

    #[test]
    fn run_slot_reservation_is_atomic_and_released() {
        let broker = Arc::new(Mutex::new(Broker::new()));
        let a = RunSlotGuard::reserve(&broker, 2).unwrap();
        let _b = RunSlotGuard::reserve(&broker, 2).unwrap();
        let err = RunSlotGuard::reserve(&broker, 2).err().unwrap();
        assert_eq!(
            err,
            "daemon at capacity: 2/2 concurrent runs; retry later or cancel a run"
        );
        drop(a);
        assert!(RunSlotGuard::reserve(&broker, 2).is_ok());
    }
    use crate::adapter::AgentEvent;
    use uuid::Uuid;

    #[test]
    fn parses_client_requests() {
        let cases = [
            r#"{"cmd":"ping"}"#,
            r#"{"cmd":"snapshot","limit":20}"#,
            r#"{"cmd":"get_events","run_id":"abc"}"#,
            r#"{"cmd":"get_diff","run_id":"abc"}"#,
            r#"{"cmd":"start","project_root":"/tmp/repo","prompt":"hi","provider":"claude","watchdog":null,"no_review":true,"auto_merge":false}"#,
            r#"{"cmd":"start","project_root":"/tmp/repo","prompt":"hi","provider":"claude","watchdog":null,"no_review":true,"auto_merge":false,"parent_run_id":"p1","role_name":"alpha","isolated_worktree":true}"#,
            r#"{"cmd":"fork","run_id":"abc"}"#,
            r#"{"cmd":"search","query":"theme","limit":10}"#,
            r#"{"cmd":"rename","run_id":"abc","name":"Kestrel"}"#,
            r#"{"cmd":"run_workflow","project_root":"/tmp/repo","workflow_name":"egm","task":"Add auth"}"#,
            r#"{"cmd":"retry_workflow_step","run_id":"abc","step_id":"vote_b"}"#,
            r#"{"cmd":"run_goal","project_root":"/tmp/repo","goal":"Finish auth","verify_command":"cargo test","max_iterations":5}"#,
            r#"{"cmd":"run_goal","project_root":"/tmp/repo","goal":"Finish auth","allow_no_verify":true,"max_iterations":3,"parent_run_id":"p1","provider":"agy","model":"gemini-4-neon-high"}"#,
            r#"{"cmd":"get_todos","run_id":"abc"}"#,
            r#"{"cmd":"search_memory","project_root":"/tmp/repo","query":"oauth","limit":10}"#,
            r#"{"cmd":"add_memory","project_root":"/tmp/repo","kind":"decision","title":"Use PKCE","body":"CLI cannot store secrets","tags":["auth"],"pinned":true}"#,
            r#"{"cmd":"capture_handoff","run_id":"abc"}"#,
            r#"{"cmd":"get_quota","refresh":true}"#,
            r#"{"cmd":"follow","run_id":"abc","prompt":"next","no_review":false}"#,
            r#"{"cmd":"merge","run_id":"abc"}"#,
            r#"{"cmd":"merge","run_id":"abc","squash":true}"#,
            r#"{"cmd":"merge_queue","squash":true}"#,
            r#"{"cmd":"merge_selected","squash":false,"run_ids":["r1","r2"]}"#,
            r#"{"cmd":"merge_queue_preview"}"#,
            r#"{"cmd":"compact","run_id":"abc"}"#,
            r#"{"cmd":"rewind","run_id":"abc","steps":2}"#,
            r#"{"cmd":"rewind","run_id":"abc","steps":2,"revert_files":false}"#,
            r#"{"cmd":"list_checkpoints","run_id":"abc"}"#,
            r#"{"cmd":"cancel","run_id":"abc"}"#,
            r#"{"cmd":"delete_run","run_id":"abc"}"#,
            r#"{"cmd":"approve","request_id":"req-1","approved":true}"#,
            r#"{"cmd":"set_permission_mode","mode":"ask"}"#,
            r#"{"cmd":"set_role_model","role":"hunter","provider":"claude-oauth","model":"claude-sonnet-5-5"}"#,
        ];
        for raw in cases {
            let parsed: ClientRequest = serde_json::from_str(raw).expect("parse ClientRequest");
            let reencoded = serde_json::to_string(&parsed).expect("serialize ClientRequest");
            let reparsed: ClientRequest =
                serde_json::from_str(&reencoded).expect("roundtrip ClientRequest");
            assert_eq!(parsed, reparsed);
        }
    }

    #[test]
    fn rewind_request_defaults_to_reverting_files() {
        let legacy: ClientRequest =
            serde_json::from_str(r#"{"cmd":"rewind","run_id":"abc","steps":2}"#)
                .expect("parse legacy rewind");
        match legacy {
            ClientRequest::Rewind {
                steps,
                revert_files,
                ..
            } => {
                assert_eq!(steps, 2);
                assert!(revert_files, "legacy requests default to reverting files");
            }
            other => panic!("expected Rewind, got {other:?}"),
        }

        let chat_only: ClientRequest = serde_json::from_str(
            r#"{"cmd":"rewind","run_id":"abc","steps":2,"revert_files":false}"#,
        )
        .expect("parse chat-only rewind");
        match chat_only {
            ClientRequest::Rewind { revert_files, .. } => assert!(!revert_files),
            other => panic!("expected Rewind, got {other:?}"),
        }
    }

    #[test]
    fn start_request_effort_is_optional_in_both_directions() {
        let base = r#"{"cmd":"start","project_root":"/tmp/repo","prompt":"hi","provider":null,"watchdog":null,"no_review":true,"auto_merge":false"#;
        for (extra, expected) in [
            ("}", None),
            (r#","effort":null}"#, None),
            (r#","effort":"xhigh"}"#, Some(EffortLevel::XHigh)),
        ] {
            let parsed: ClientRequest = serde_json::from_str(&format!("{base}{extra}")).unwrap();
            match parsed {
                ClientRequest::Start { effort, .. } => assert_eq!(effort, expected, "{extra}"),
                other => panic!("expected Start, got {other:?}"),
            }
        }
        // An older daemon sees `effort` as an unknown field, which requests tolerate.
        let future = format!(r#"{base},"not_yet_invented":1}}"#);
        assert!(serde_json::from_str::<ClientRequest>(&future).is_ok());
    }

    #[test]
    fn start_request_model_is_optional() {
        let legacy = r#"{"cmd":"start","project_root":"/tmp/repo","prompt":"hi","provider":"claude","watchdog":null,"no_review":true,"auto_merge":false}"#;
        let parsed: ClientRequest = serde_json::from_str(legacy).expect("parse legacy start");
        match parsed {
            ClientRequest::Start { model, .. } => assert_eq!(model, None),
            other => panic!("expected Start, got {other:?}"),
        }

        let with_model = r#"{"cmd":"start","project_root":"/tmp/repo","prompt":"hi","provider":"claude","watchdog":null,"no_review":true,"auto_merge":false,"model":"claude-opus-5-5"}"#;
        let parsed: ClientRequest = serde_json::from_str(with_model).expect("parse start model");
        match parsed {
            ClientRequest::Start { model, .. } => {
                assert_eq!(model.as_deref(), Some("claude-opus-5-5"))
            }
            other => panic!("expected Start, got {other:?}"),
        }

        let with_soul = r#"{"cmd":"start","project_root":"/tmp/repo","prompt":"hi","provider":"claude","watchdog":null,"no_review":true,"auto_merge":false,"role_name":"visual-designer","soul":"mentor"}"#;
        let parsed: ClientRequest = serde_json::from_str(with_soul).expect("parse start soul");
        match parsed {
            ClientRequest::Start {
                role_name, soul, ..
            } => {
                assert_eq!(role_name.as_deref(), Some("visual-designer"));
                assert_eq!(soul.as_deref(), Some("mentor"));
            }
            other => panic!("expected Start, got {other:?}"),
        }
    }

    #[test]
    fn start_options_apply_role_default_soul_explicit_soul_and_permission_profile() {
        let dir = std::env::temp_dir().join(format!("dingo-start-soul-{}", uuid::Uuid::new_v4()));
        let data_dir = dir.join("data");
        let project = dir.join("project");
        let roles_dir = project.join(".dingo/roles");
        let souls_dir = project.join(".dingo/souls");
        std::fs::create_dir_all(&roles_dir).unwrap();
        std::fs::create_dir_all(&souls_dir).unwrap();
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::write(
            roles_dir.join("visual-designer.md"),
            "---\nname: visual-designer\ndescription: Visual UI specialist\ninstructions: Design accessible interfaces.\nskills: [impeccable, frontend-design]\ndefault_soul: mentor\npermission: read-only\n---\n\nPolish layout and contrast.\n",
        )
        .unwrap();
        std::fs::write(
            souls_dir.join("polish.md"),
            "---\nlabel: Polish\ntagline: Pixel-tight details\ntriggers: [polish]\nrisk: bold\n---\n\nInspect every visual detail before editing.\n",
        )
        .unwrap();
        let broker = Arc::new(Mutex::new(Broker::new()));

        let (options, _, _) = prepare_start_run_options(
            &data_dir,
            &broker,
            project.clone(),
            "polish the UI".into(),
            None,
            None,
            true,
            false,
            None,
            Some("visual-designer".into()),
            false,
            None,
            None,
        )
        .expect("prepare default soul options");
        let instructions = options.role_instructions.expect("role instructions");
        assert!(instructions.contains("[SOUL: Mentor (mentor)]"));
        assert!(instructions.contains("Polish layout and contrast."));
        assert!(instructions.contains("impeccable, frontend-design"));
        assert_eq!(options.permission_policy.mode, PermissionMode::ReadOnly);

        let (options, _, _) = prepare_start_run_options(
            &data_dir,
            &broker,
            project.clone(),
            "polish the UI".into(),
            None,
            None,
            true,
            false,
            None,
            Some("visual-designer".into()),
            false,
            None,
            Some("polish".into()),
        )
        .expect("prepare explicit soul options");
        let instructions = options.role_instructions.expect("role instructions");
        assert!(instructions.contains("[SOUL: Polish (polish)]"));
        assert!(instructions.contains("Inspect every visual detail before editing."));
        assert!(!instructions.contains("[SOUL: Mentor (mentor)]"));

        let err = prepare_start_run_options(
            &data_dir,
            &broker,
            project,
            "polish the UI".into(),
            None,
            None,
            true,
            false,
            None,
            Some("visual-designer".into()),
            false,
            None,
            Some("missing-soul".into()),
        )
        .expect_err("missing soul must fail");
        assert!(err.contains("soul 'missing-soul' not found"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn start_options_default_to_alpha_role_and_accept_pack_names() {
        let dir = std::env::temp_dir().join(format!("dingo-start-role-{}", uuid::Uuid::new_v4()));
        let data_dir = dir.join("data");
        let project = dir.join("project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&data_dir).unwrap();
        let broker = Arc::new(Mutex::new(Broker::new()));

        let (options, _, _) = prepare_start_run_options(
            &data_dir,
            &broker,
            project.clone(),
            "delegate work".into(),
            None,
            None,
            true,
            false,
            None,
            None,
            false,
            None,
            None,
        )
        .expect("prepare default role options");
        assert_eq!(options.role_name, "alpha");

        let (options, _, _) = prepare_start_run_options(
            &data_dir,
            &broker,
            project,
            "implement".into(),
            None,
            None,
            true,
            false,
            None,
            Some("Hunter".into()),
            false,
            None,
            None,
        )
        .expect("prepare pack-name role options");
        assert_eq!(options.role_name, "hunter");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn model_override_prefers_non_empty() {
        assert_eq!(
            apply_model_override(Some("resolved".to_owned()), Some("explicit")),
            Some("explicit".to_owned())
        );
        assert_eq!(
            apply_model_override(Some("resolved".to_owned()), Some("  ")),
            Some("resolved".to_owned())
        );
        assert_eq!(
            apply_model_override(Some("resolved".to_owned()), None),
            Some("resolved".to_owned())
        );
        assert_eq!(
            apply_model_override(None, Some("explicit")),
            Some("explicit".to_owned())
        );
        assert_eq!(apply_model_override(None, None), None);
    }

    #[test]
    fn progress_round_trips_through_json() {
        let items = vec![
            RunProgress::RunStarted {
                run_id: "r1".to_owned(),
                parent_run_id: Some("p1".to_owned()),
                role_name: "hunter".to_owned(),
                provider: ProviderId::CLAUDE,
                watchdog: Some(ProviderId::OPENCODE),
                prompt: "hello".to_owned(),
                name: Some("Atlas".to_owned()),
                exec_dir: Some(PathBuf::from("/tmp/wt")),
                worktree_path: Some(PathBuf::from("/tmp/wt")),
            },
            RunProgress::StatusChanged {
                status: RunStatus::Running,
                attempt: 1,
                max_attempts: 3,
            },
            RunProgress::WorktreeCreated {
                path: PathBuf::from("/tmp/wt"),
                branch: "dingo/r1".to_owned(),
            },
            RunProgress::Agent {
                role: "hunter".to_owned(),
                event: AgentEvent::TextDelta {
                    text: "OK".to_owned(),
                },
            },
            RunProgress::ReviewOutcome {
                approved: true,
                feedback: None,
            },
        ];

        for item in items {
            let json = serde_json::to_string(&item).expect("serialize RunProgress");
            let parsed: RunProgress = serde_json::from_str(&json).expect("deserialize RunProgress");
            assert_eq!(parsed, item);
        }
    }

    #[test]
    fn serializes_server_messages() {
        let msgs = vec![
            ServerMessage::Pong,
            ServerMessage::Snapshot {
                runs: Vec::new(),
                active_run_ids: vec!["r1".to_owned()],
            },
            ServerMessage::Diff {
                run_id: "r1".to_owned(),
                diff: "+line".to_owned(),
            },
            ServerMessage::Merged {
                run_id: "r1".to_owned(),
                message: "ok".to_owned(),
            },
            ServerMessage::Compacted {
                run_id: "r1".to_owned(),
                summary: "summary".to_owned(),
            },
            ServerMessage::Cancelled {
                run_id: "r1".to_owned(),
            },
            ServerMessage::Deleted {
                run_id: "r1".to_owned(),
                name: "Atlas".to_owned(),
                stays: None,
            },
            ServerMessage::ApprovalRequested {
                request: ApprovalRequest {
                    request_id: "req-1".to_owned(),
                    run_id: "r1".to_owned(),
                    tool_name: "bash".to_owned(),
                    summary: "bash: git push".to_owned(),
                    input_preview: r#"{"command":"git push"}"#.to_owned(),
                    input_json: String::new(),
                },
            },
            ServerMessage::ApprovalResolved {
                request_id: "req-1".to_owned(),
                approved: false,
            },
            ServerMessage::PermissionModeChanged {
                mode: PermissionMode::ReadOnly,
            },
            ServerMessage::MergeQueueCompleted {
                summary: "Merge queue: merged=1".to_owned(),
            },
            ServerMessage::Rewound {
                run_id: "r1".to_owned(),
                commit_sha: "abc12345".to_owned(),
                label: "turn 1".to_owned(),
            },
            ServerMessage::RoleModelChanged {
                role: "hunter".to_owned(),
                provider: Some(ProviderId::CLAUDE),
                model: Some("claude-opus-5-5".to_owned()),
            },
            ServerMessage::SearchResults {
                query: "dark".to_owned(),
                runs: Vec::new(),
            },
            ServerMessage::Forked {
                source_run_id: "r1".to_owned(),
                new_run: RunRecord {
                    routing: None,
                    bot_id: None,
                    bot_revision_id: None,
                    project_id: None,
                    trigger: None,
                    id: "r2".to_owned(),
                    parent_run_id: None,
                    role_name: "alpha".to_owned(),
                    project_root: PathBuf::from("/tmp/p"),
                    prompt: "fork".to_owned(),
                    provider: ProviderId::OPENCODE,
                    watchdog: None,
                    status: RunStatus::ReadyForMerge,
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
                    created_at_ms: 0,
                    updated_at_ms: 0,
                    summary: None,
                    error: None,
                    worktree_path: None,
                    branch_name: None,
                    base_branch: None,
                    name: Some("Atlas".to_owned()),
                },
            },
            ServerMessage::Renamed {
                run_id: "r1".to_owned(),
                name: "Valkyrie".to_owned(),
            },
            ServerMessage::WorkflowCompleted {
                workflow_name: "egm".to_owned(),
                succeeded: true,
                summary: "4/4 ok".to_owned(),
            },
            ServerMessage::GoalIteration {
                parent_run_id: Some("p1".to_owned()),
                goal: "Finish auth".to_owned(),
                iteration: 1,
                max_iterations: 5,
                run_id: "r1".to_owned(),
                callsign: "Echo".to_owned(),
                status: RunStatus::Completed,
                verify_passed: true,
                remaining_todos: 1,
                made_progress: true,
                summary: Some("Implemented step 1".to_owned()),
                verify_error: None,
            },
            ServerMessage::GoalCompleted {
                parent_run_id: Some("p1".to_owned()),
                goal: "Finish auth".to_owned(),
                succeeded: true,
                stop_reason: "verified and all checklist items completed".to_owned(),
                iterations: 2,
            },
            ServerMessage::Todos {
                run_id: "r1".to_owned(),
                items: Vec::new(),
            },
            ServerMessage::Checkpoints {
                run_id: "r1".to_owned(),
                items: vec![CheckpointRecord {
                    id: 7,
                    run_id: "r1".to_owned(),
                    turn_seq: 2,
                    ref_name: "refs/dingo/checkpoints/r1/2".to_owned(),
                    commit_sha: "0123456789abcdef".to_owned(),
                    label: "turn 2".to_owned(),
                    created_at_ms: 1_700_000_000_000,
                    exec_dir: None,
                    end_sha: None,
                    problem: None,
                }],
            },
            ServerMessage::Memories {
                query: Some("oauth".to_owned()),
                entries: Vec::new(),
            },
            ServerMessage::MemorySaved {
                entry: MemoryEntry {
                    bot_id: None,
                    source: "human".to_owned(),
                    id: 1,
                    project_root: PathBuf::from("/tmp/p"),
                    run_id: Some("r1".to_owned()),
                    kind: MemoryKind::Observation,
                    title: "Saved note".to_owned(),
                    body: "Details".to_owned(),
                    tags: vec!["tag".to_owned()],
                    files: Vec::new(),
                    pinned: false,
                    created_at_ms: 0,
                    updated_at_ms: 0,
                },
            },
            ServerMessage::Quota {
                snapshot: QuotaSnapshot {
                    fetched_at_ms: 123,
                    providers: Vec::new(),
                },
            },
            ServerMessage::Usage {
                scope: UsageScope::Today,
                rows: Vec::new(),
            },
            ServerMessage::Error {
                message: "boom".to_owned(),
            },
        ];

        for msg in msgs {
            let json = serde_json::to_string(&msg).expect("serialize ServerMessage");
            let parsed: ServerMessage =
                serde_json::from_str(&json).expect("deserialize ServerMessage");
            assert_eq!(parsed, msg);
        }
    }

    #[test]
    fn cache_hit_pct_math() {
        assert_eq!(compute_cache_hit_pct(0, 0, 0), None);
        assert_eq!(compute_cache_hit_pct(100, 0, 0), Some(0));
        assert_eq!(compute_cache_hit_pct(2, 52714, 326), Some(99));
        assert_eq!(compute_cache_hit_pct(50, 50, 0), Some(50));
        assert_eq!(compute_cache_hit_pct(0, 100, 0), Some(100));
    }

    #[test]
    fn loopback_server_ping_and_snapshot() {
        let short_id = Uuid::new_v4().to_string()[..8].to_owned();
        let dir = std::env::temp_dir().join(format!("dg-{short_id}"));
        fs::create_dir_all(&dir).expect("create short socket dir");
        let _ = SqliteStore::open(&dir.join("state.db")).expect("init db");

        let sock = socket_path(&dir);
        let listener = LocalListener::bind(&sock).expect("bind local socket");
        let server_dir = dir.clone();
        let handle = thread::spawn(move || serve_listener(listener, server_dir, Some(1)));

        let mut stream = LocalStream::connect(&sock).expect("connect to loopback socket");
        let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));

        writeln!(stream, r#"{{"cmd":"ping"}}"#).expect("send ping");
        stream.flush().expect("flush ping");
        let mut line = String::new();
        reader.read_line(&mut line).expect("read pong");
        let pong: ServerMessage = serde_json::from_str(&line).expect("parse pong");
        assert_eq!(pong, ServerMessage::Pong);

        line.clear();
        writeln!(stream, r#"{{"cmd":"version"}}"#).expect("send version");
        stream.flush().expect("flush version");
        reader.read_line(&mut line).expect("read version");
        let version: ServerMessage = serde_json::from_str(&line).expect("parse version");
        assert!(matches!(
            version,
            ServerMessage::Version { ref build_id, pid, active_runs: 0, .. }
                if !build_id.is_empty() && pid == std::process::id()
        ));

        line.clear();
        writeln!(stream, r#"{{"cmd":"snapshot","limit":10}}"#).expect("send snapshot");
        stream.flush().expect("flush snapshot");
        reader.read_line(&mut line).expect("read snapshot");
        let snap: ServerMessage = serde_json::from_str(&line).expect("parse snapshot");
        assert!(matches!(snap, ServerMessage::Snapshot { .. }));

        let _ = stream.shutdown(std::net::Shutdown::Both);
        drop(reader);
        drop(stream);
        handle
            .join()
            .expect("join server thread")
            .expect("server exited cleanly");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn execute_delete_keeps_a_worktree_shared_with_a_very_old_run() {
        let dir = std::env::temp_dir().join(format!("dg-del-shared-{}", Uuid::new_v4()));
        let repo = dir.join("repo");
        let data = dir.join("data");
        fs::create_dir_all(&repo).expect("create repo dir");
        fs::create_dir_all(&data).expect("create data dir");
        for args in [
            &["init", "-q", "-b", "main"][..],
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
            &["worktree", "add", "-q", "-b", "dingo/shared", "../wt"],
        ] {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?}");
        }
        let worktree = dir.join("wt");

        let store = SqliteStore::open(&data.join("state.db")).expect("open sqlite store");
        let conn = rusqlite::Connection::open(data.join("state.db")).expect("open raw");
        conn.execute(
            "WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 10001)
             INSERT INTO runs (id, project_root, prompt, provider, status, merge_policy, created_at_ms, updated_at_ms)
             SELECT printf('run-%05d', i), ?1, 'p', 'claude', 'completed', 'manual_approval', i, i FROM n",
            [repo.to_string_lossy()],
        )
        .expect("insert runs");
        let (oldest, newest) = ("run-00000", "run-10001");
        for id in [oldest, newest] {
            store
                .set_worktree(id, &worktree, "dingo/shared", "main")
                .expect("set worktree");
        }

        let broker = Arc::new(Mutex::new(Broker::new()));
        execute_delete(&data, &broker, newest, true).expect("delete newest");
        assert!(worktree.exists(), "the oldest run still uses the worktree");
        execute_delete(&data, &broker, oldest, true).expect("delete oldest");
        assert!(!worktree.exists(), "nothing uses the worktree any more");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn execute_delete_waits_for_a_child_working_in_the_worktree() {
        let root = std::env::temp_dir().join(format!("dg-del-child-{}", Uuid::new_v4()));
        let data = root.join("data");
        let store = SqliteStore::open(&data.join("state.db")).expect("store");
        let repo = add_queued_project(&root, "parent", &store);
        let worktree = root.join("wt-parent");
        // A child shares its parent's worktree but does not own it.
        let mut child = sample_run("child", &repo);
        child.parent_run_id = Some("parent".to_owned());
        child.status = RunStatus::Running;
        child.worktree_path = None;
        child.branch_name = None;
        child.base_branch = None;
        store.insert_run(&child).expect("insert child");

        let broker = Arc::new(Mutex::new(Broker::new()));
        for moment in ["starting", "working"] {
            let err = execute_delete(&data, &broker, "parent", true).expect_err(moment);
            assert!(err.contains("child"), "{moment}: {err}");
            assert!(worktree.exists(), "{moment}");
            store
                .set_last_exec_dir("child", &worktree)
                .expect("set exec dir");
        }

        store
            .transition_run_status("child", RunStatus::Cancelled, None, None)
            .expect("finish child");
        execute_delete(&data, &broker, "parent", true).expect("delete parent");
        assert!(!worktree.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_child_that_never_started_does_not_keep_its_parent() {
        let root = std::env::temp_dir().join(format!("dg-del-queued-{}", Uuid::new_v4()));
        let data = root.join("data");
        let store = SqliteStore::open(&data.join("state.db")).expect("store");
        let repo = add_queued_project(&root, "parent", &store);
        let mut child = sample_run("child", &repo);
        child.parent_run_id = Some("parent".to_owned());
        child.status = RunStatus::Queued;
        child.worktree_path = None;
        child.branch_name = None;
        child.base_branch = None;
        let mut queued_at = |updated_at_ms: i64| {
            let _ = store.delete_run("child");
            child.updated_at_ms = updated_at_ms;
            store.insert_run(&child).expect("insert child");
        };
        let long_ago = now_ms() - 10 * 60 * 1000;
        let broker = Arc::new(Mutex::new(Broker::new()));

        queued_at(now_ms());
        let err = execute_delete(&data, &broker, "parent", true).expect_err("it may still start");
        assert!(err.contains("child"), "{err}");

        // It waits for a worktree in a live process, which the computer kept asleep.
        queued_at(long_ago);
        store
            .set_run_pid("child", Some(std::process::id()))
            .expect("set pid");
        rusqlite::Connection::open(data.join("state.db"))
            .and_then(|conn| {
                conn.execute(
                    "UPDATE runs SET updated_at_ms = ?1, heartbeat_at_ms = ?1 WHERE id = 'child'",
                    [long_ago],
                )
            })
            .expect("backdate");
        execute_delete(&data, &broker, "parent", true).expect_err("a live process has it");

        queued_at(long_ago);
        execute_delete(&data, &broker, "parent", true).expect("delete parent");
        assert!(!root.join("wt-parent").exists());
        let child = store.get_run("child").expect("get").expect("child");
        assert_eq!(child.status, RunStatus::Failed);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn execute_delete_removes_finished_run_and_blocks_active_run() {
        let dir = std::env::temp_dir().join(format!("dg-del-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("create temp data dir");
        let store = SqliteStore::open(&dir.join("state.db")).expect("open sqlite store");

        let active_run = RunRecord {
            routing: None,
            bot_id: None,
            bot_revision_id: None,
            project_id: None,
            trigger: None,
            id: "active-run-1".to_owned(),
            parent_run_id: None,
            role_name: "alpha".to_owned(),
            project_root: dir.clone(),
            prompt: "running job".to_owned(),
            provider: ProviderId::CLAUDE,
            watchdog: None,
            status: RunStatus::Running,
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
            summary: None,
            error: None,
            worktree_path: None,
            branch_name: None,
            base_branch: None,
            name: Some("Falcon".to_owned()),
        };
        let done_run = RunRecord {
            routing: None,
            id: "done-run-2".to_owned(),
            status: RunStatus::Completed,
            name: Some("Otter".to_owned()),
            ..active_run.clone()
        };
        store.insert_run(&active_run).expect("insert active run");
        store.insert_run(&done_run).expect("insert done run");

        let broker = Arc::new(Mutex::new(Broker::new()));
        broker
            .lock()
            .expect("lock broker")
            .active_runs
            .insert(active_run.id.clone());

        let err = execute_delete(&dir, &broker, "Falcon", false).expect_err("active run must fail");
        assert!(err.contains("active"), "unexpected error: {err}");
        assert!(store
            .get_run(&active_run.id)
            .expect("get active run")
            .is_some());

        execute_delete(&dir, &broker, "Otter", false).expect("delete finished run");
        assert!(store
            .get_run(&done_run.id)
            .expect("get deleted run")
            .is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn disconnect_releases_writer_without_a_broadcast() {
        let broker = Arc::new(Mutex::new(Broker::new()));
        let (tx, rx) = mpsc::sync_channel(2);
        let writer = ClientWriter { tx: Arc::new(tx) };
        let mut guard = ClientConnectionGuard::try_enter(&broker, 1).unwrap();
        guard.writer = Some(writer.clone());
        broker.lock().unwrap().add_client(writer);
        drop(guard);
        assert!(broker.lock().unwrap().clients.is_empty());
        assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }

    #[test]
    fn broadcast_drops_full_slow_client_without_blocking() {
        let (slow_tx, _slow_rx) = mpsc::sync_channel::<String>(1);
        let (fast_tx, fast_rx) = mpsc::sync_channel::<String>(16);

        let mut broker = Broker::new();
        broker.add_client(ClientWriter {
            tx: Arc::new(slow_tx),
        });
        broker.add_client(ClientWriter {
            tx: Arc::new(fast_tx),
        });

        broker.broadcast(&ServerMessage::Pong);
        broker.broadcast(&ServerMessage::Pong);

        assert_eq!(broker.clients.len(), 1, "full slow client must be dropped");
        assert!(fast_rx.try_recv().is_ok());
        assert!(fast_rx.try_recv().is_ok());
    }

    #[test]
    fn pending_approval_is_replayed_to_late_client_and_waits_for_decision() {
        let broker = Arc::new(Mutex::new(Broker::new()));
        let cancel = Arc::new(AtomicBool::new(false));
        let dir = std::env::temp_dir().join(format!("dingo-approve-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let handler = make_approval_handler(dir.clone(), Arc::clone(&broker), Arc::clone(&cancel));
        let req = ApprovalRequest {
            request_id: "req-late".to_owned(),
            run_id: "run-1".to_owned(),
            tool_name: "bash".to_owned(),
            summary: "run ls".to_owned(),
            input_preview: "ls".to_owned(),
            input_json: r#"{"command":"ls"}"#.to_owned(),
        };
        // A probe client only serves as a sync point: it receives the broadcast once the
        // prompt is registered. The client under test attaches afterwards.
        let (probe_tx, probe_rx) = mpsc::sync_channel::<String>(8);
        broker.lock().unwrap().add_client(ClientWriter {
            tx: Arc::new(probe_tx),
        });
        let provider = thread::spawn(move || handler(req));
        probe_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            !provider.is_finished(),
            "handler must keep waiting without a decision"
        );
        let store = SqliteStore::open(&dir.join("state.db")).unwrap();
        let recorded = store.list_runtime_requests(Some("run-1"), true).unwrap();
        assert_eq!(recorded.len(), 1, "recorded before a client sees it");

        // A client attaching afterwards still receives the unanswered prompt.
        let (tx, rx) = mpsc::sync_channel::<String>(8);
        broker
            .lock()
            .unwrap()
            .add_client(ClientWriter { tx: Arc::new(tx) });
        let line = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let env: ServerEnvelope = serde_json::from_str(line.trim()).unwrap();
        assert!(matches!(
            env.message,
            ServerMessage::ApprovalRequested { ref request } if request.request_id == "req-late"
        ));

        execute_approve(&dir, &broker, "req-late", true).unwrap();
        assert!(
            provider.join().unwrap(),
            "approval must be delivered to the waiting run"
        );
        assert!(broker.lock().unwrap().pending_approvals.is_empty());
        let persisted = store
            .list_runtime_requests(Some("run-1"), true)
            .expect("list persisted requests");
        assert_eq!(persisted.len(), 1);
        assert_eq!(persisted[0].status, RuntimeRequestStatus::Approved);
    }

    #[test]
    fn pending_command_cannot_be_approved_after_a_policy_change() {
        let broker = Arc::new(Mutex::new(Broker::new()));
        let dir = std::env::temp_dir().join(format!("dingo-approve-policy-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        for mode in [Some(PermissionMode::ReadOnly), None] {
            let (tx, rx) = mpsc::channel();
            {
                let mut b = broker.lock().unwrap();
                b.permission_mode_override = mode;
                if mode.is_none() {
                    b.disabled_tools_override.push("bash".into());
                }
                b.pending_approvals.insert(
                    "pending".into(),
                    PendingApproval {
                        tx,
                        request: ApprovalRequest {
                            request_id: "pending".into(),
                            run_id: "run".into(),
                            tool_name: "bash".into(),
                            summary: "Codex command".into(),
                            input_preview: "docker ps".into(),
                            input_json: r#"{"command":"docker ps"}"#.into(),
                        },
                    },
                );
            }
            assert!(execute_approve(&dir, &broker, "pending", true).is_err());
            assert!(!rx.recv_timeout(Duration::from_secs(1)).unwrap());
        }
    }

    #[test]
    fn a_session_mode_override_cannot_approve_a_write_for_a_read_only_role() {
        let dir = std::env::temp_dir().join(format!("dingo-approve-role-{}", Uuid::new_v4()));
        let project = dir.join("repo");
        std::fs::create_dir_all(project.join(".dingo/roles")).unwrap();
        std::fs::write(
            project.join(".dingo/roles/auditor.md"),
            "---\nname: auditor\npermission: read-only\n---\n\nAudit.\n",
        )
        .unwrap();
        let store = SqliteStore::open(&dir.join("state.db")).unwrap();
        let mut broker = Broker::new();
        broker.permission_mode_override = Some(PermissionMode::Auto);
        for (role, permitted) in [("auditor", false), ("hunter", true)] {
            let mut run = sample_run(role, &project);
            run.role_name = role.to_owned();
            store.insert_run(&run).unwrap();
            let request = ApprovalRequest {
                request_id: "req".to_owned(),
                run_id: role.to_owned(),
                tool_name: "write".to_owned(),
                summary: "write a.txt".to_owned(),
                input_preview: "a.txt".to_owned(),
                input_json: r#"{"path":"a.txt","content":"x"}"#.to_owned(),
            };
            let scope = ApprovalScope::load(&dir, role);
            assert_eq!(
                broker.permits_approval(&scope, &request),
                permitted,
                "{role}"
            );
        }
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pending_approval_is_denied_when_run_is_cancelled() {
        let broker = Arc::new(Mutex::new(Broker::new()));
        let cancel = Arc::new(AtomicBool::new(false));
        let dir = std::env::temp_dir().join(format!("dingo-approve-cancel-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let handler = make_approval_handler(dir, Arc::clone(&broker), Arc::clone(&cancel));
        let req = ApprovalRequest {
            request_id: "req-cancel".to_owned(),
            run_id: "run-1".to_owned(),
            tool_name: "bash".to_owned(),
            summary: "run ls".to_owned(),
            input_preview: "ls".to_owned(),
            input_json: r#"{"command":"ls"}"#.to_owned(),
        };
        let (probe_tx, probe_rx) = mpsc::sync_channel::<String>(8);
        broker.lock().unwrap().add_client(ClientWriter {
            tx: Arc::new(probe_tx),
        });
        let provider = thread::spawn(move || handler(req));
        probe_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        cancel.store(true, Ordering::Relaxed);
        assert!(!provider.join().unwrap());
        assert!(broker.lock().unwrap().pending_approvals.is_empty());
    }

    #[test]
    fn active_op_guard_marks_broker_busy_until_dropped() {
        let broker = Arc::new(Mutex::new(Broker::new()));
        assert!(!broker.lock().unwrap().is_busy());
        {
            let _guard = ActiveOpGuard::try_enter(&broker).expect("free op slot");
            assert!(broker.lock().unwrap().is_busy());
            assert_eq!(broker.lock().unwrap().busy_count(), 1);
        }
        assert!(!broker.lock().unwrap().is_busy());
    }

    #[test]
    fn op_capacity_refuses_after_the_ceiling_and_releases_on_drop() {
        let broker = Arc::new(Mutex::new(Broker::new()));
        broker.lock().unwrap().active_ops = MAX_CONCURRENT_OPS - 1;

        let guard = match ActiveOpGuard::try_enter(&broker) {
            Ok(guard) => guard,
            Err(err) => panic!("one slot should be free: {err}"),
        };
        assert_eq!(broker.lock().unwrap().active_ops, MAX_CONCURRENT_OPS);

        let err = match ActiveOpGuard::try_enter(&broker) {
            Ok(_) => panic!("must refuse at the ceiling"),
            Err(err) => err,
        };
        assert!(err.contains("concurrent operations"), "{err}");
        assert_eq!(broker.lock().unwrap().active_ops, MAX_CONCURRENT_OPS);

        drop(guard);
        assert_eq!(broker.lock().unwrap().active_ops, MAX_CONCURRENT_OPS - 1);
    }

    #[test]
    fn spawn_goal_run_rejects_missing_verify_command_without_flag() {
        let dir = std::env::temp_dir().join(format!("dingo-goal-srv-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("mkdir");
        let broker = Arc::new(Mutex::new(Broker::new()));
        let err = spawn_goal_run(
            &dir,
            &broker,
            dir.clone(),
            "Finish backlog".to_owned(),
            None,
            false,
            Some(3),
            None,
            None,
            None,
        )
        .expect_err("goal without verify command must fail fast");
        assert!(err.contains("--verify"));
        assert!(err.contains("--allow-no-verify"));
        assert!(!broker.lock().unwrap().is_busy());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_answer_reaches_the_inbox_of_the_run_that_asked_once() {
        let dir = std::env::temp_dir().join(format!("dingo-answer-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("mkdir");
        let store = SqliteStore::open(&dir.join("state.db")).expect("open store");
        store.insert_run(&sample_run("asker", &dir)).unwrap();
        let question = serde_json::json!({"title":"Publish now?","recommended":"no","reversible":false,
            "options":[{"id":"yes","label":"Publish"},{"id":"no","label":"Hold"}]});
        let features = crate::features::Features::default();
        store
            .decision_tool("asker", "ask_user", question, &features, 1)
            .unwrap();
        let reply: crate::store::decisions::DecisionReply =
            serde_json::from_str(r#"{"action":"answer","options":["yes"]}"#).unwrap();
        store.reply_decision(1, &reply, 2).unwrap();
        // The run is busy, so the answer waits in its inbox for the next step.
        let broker = Arc::new(Mutex::new(Broker::new()));
        broker.lock().unwrap().active_runs.insert("asker".into());
        send_decisions(&dir, &broker);
        send_decisions(&dir, &broker);
        let inbox = crate::inbox::load_inbox(&dir, "asker").unwrap();
        assert_eq!(inbox.messages.len(), 1);
        assert!(inbox.messages[0].body.contains("chose: Publish"));
        assert!(inbox.messages[0].wake_on_restart);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn child_terminal_notice_wakes_idle_parent_without_polling() {
        let dir = std::env::temp_dir().join(format!("dingo-wake-parent-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("mkdir");
        let store = SqliteStore::open(&dir.join("state.db")).expect("open store");
        let parent = sample_run("parent-wake", &dir);
        store.insert_run(&parent).expect("insert parent");
        let mut child = sample_run("child-wake", &dir);
        child.parent_run_id = Some(parent.id.clone());
        child.status = RunStatus::Completed;
        store.insert_run(&child).expect("insert child");

        let notice = crate::parent_notify::notify_parent_of_child_terminal(&store, &dir, &child)
            .expect("notify")
            .expect("notice enqueued");
        assert_eq!(notice.run_id, parent.id);
        assert!(notice.wake_on_restart);

        let broker = Arc::new(Mutex::new(Broker::new()));
        let calls = std::cell::RefCell::new(Vec::new());
        let woke = wake_run_with_pending_notices_with(
            &dir,
            &broker,
            &parent.id,
            |_, _, run_id, prompt, no_review| {
                calls
                    .borrow_mut()
                    .push((run_id.to_owned(), prompt, no_review));
                Ok(())
            },
        )
        .expect("wake");
        assert!(woke);
        assert_eq!(
            calls.into_inner(),
            vec![(parent.id.clone(), String::new(), false)]
        );
        // The inbox stays durable until continue_run drains it into the wake turn.
        assert_eq!(
            crate::inbox::load_inbox(&dir, &parent.id)
                .expect("inbox")
                .messages
                .len(),
            1
        );
        assert!(store
            .list_events(&parent.id)
            .expect("events")
            .iter()
            .any(|event| event.role == "system"
                && matches!(&event.event, AgentEvent::TextDelta { text } if text.contains(&child.id))));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wake_skips_active_or_non_wakeable_parents() {
        let dir = std::env::temp_dir().join(format!("dingo-wake-skip-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("mkdir");
        let store = SqliteStore::open(&dir.join("state.db")).expect("open store");
        let parent = sample_run("parent-active", &dir);
        store.insert_run(&parent).expect("insert parent");
        crate::inbox::enqueue_message(
            &dir,
            &parent.id,
            "child-completed-skip",
            crate::inbox::DeliveryLane::Steer,
            "notice",
            true,
            now_ms(),
        )
        .expect("enqueue");

        let broker = Arc::new(Mutex::new(Broker::new()));
        broker.lock().unwrap().active_runs.insert(parent.id.clone());
        let calls = std::cell::Cell::new(0u32);
        let woke =
            wake_run_with_pending_notices_with(&dir, &broker, &parent.id, |_, _, _, _, _| {
                calls.set(calls.get() + 1);
                Ok(())
            })
            .expect("active skip");
        assert!(!woke);
        assert_eq!(calls.get(), 0);

        broker.lock().unwrap().active_runs.remove(&parent.id);
        let mut cancelled = parent.clone();
        cancelled.id = "parent-cancelled".to_owned();
        cancelled.status = RunStatus::Cancelled;
        store.insert_run(&cancelled).expect("insert cancelled");
        crate::inbox::enqueue_message(
            &dir,
            &cancelled.id,
            "child-completed-cancelled",
            crate::inbox::DeliveryLane::Steer,
            "notice",
            true,
            now_ms(),
        )
        .expect("enqueue cancelled");
        let woke =
            wake_run_with_pending_notices_with(&dir, &broker, &cancelled.id, |_, _, _, _, _| {
                calls.set(calls.get() + 1);
                Ok(())
            })
            .expect("cancelled skip");
        assert!(!woke);
        assert_eq!(calls.get(), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_session_that_was_cut_off_goes_on_once() {
        let dir = std::env::temp_dir().join(format!("dingo-resume-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let store = SqliteStore::open(&dir.join("state.db")).unwrap();
        let add = |id: &str, change: &dyn Fn(&mut RunRecord)| {
            let mut run = sample_run(id, &dir);
            run.status = RunStatus::Running;
            change(&mut run);
            store.insert_run(&run).unwrap();
            store.touch_run_heartbeat(id).unwrap();
        };
        add("lead", &|_| {});
        add("child", &|run| run.parent_run_id = Some("lead".into()));
        add("room", &|run| run.trigger = Some("room".into()));
        add("step", &|run| run.trigger = Some("workflow".into()));
        add("cancelled", &|run| run.status = RunStatus::Cancelled);
        add("just-stopped", &|_| {});
        store.note_cancel("just-stopped").unwrap();
        add("own-error", &|run| {
            run.status = RunStatus::Failed;
            run.error = Some("usage limit".into());
        });
        add("idle-lead", &|run| run.status = RunStatus::Completed);
        add("its-child", &|run| {
            run.parent_run_id = Some("idle-lead".into())
        });
        let waiting = || crate::inbox::list_wake_on_restart_runs(&dir).unwrap();

        store.recover_stale_runs(None).unwrap();
        resume_interrupted_runs(&store, &dir, now_ms() + 2 * RESUME_WITHIN_MS);
        assert_eq!(waiting().len(), 0, "too long ago");
        resume_interrupted_runs(&store, &dir, now_ms());
        let mut woken = waiting();
        woken.sort();
        assert_eq!(woken, ["idle-lead", "lead"]);
        crate::inbox::drain_steer_messages(&dir, "idle-lead").unwrap();
        let notice = crate::inbox::load_inbox(&dir, "lead").unwrap().messages[0]
            .body
            .clone();
        assert!(notice.contains("child"), "{notice}");

        // The session starts although it ended as failed, and gets its notice.
        let broker = Arc::new(Mutex::new(Broker::new()));
        let started = std::cell::Cell::new(0);
        let start = |_: &Path, _: &Arc<Mutex<Broker>>, _: &str, _: String, _: bool| {
            started.set(started.get() + 1);
            Ok(())
        };
        assert!(wake_run_with_pending_notices_with(&dir, &broker, "lead", start).unwrap());
        assert_eq!(started.get(), 1);
        crate::inbox::drain_steer_messages(&dir, "lead").unwrap();

        // Cut off again before the user wrote anything: it may be what stops Dingo.
        resume_interrupted_runs(&store, &dir, now_ms());
        assert_eq!(waiting().len(), 0);
        let seq = store.next_event_seq("lead").unwrap();
        let text = "go on".to_owned();
        store
            .append_event("lead", seq, "user", &AgentEvent::TextDelta { text })
            .unwrap();
        resume_interrupted_runs(&store, &dir, now_ms());
        assert_eq!(waiting(), ["lead"]);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A lead and its subagent that were at work when Dingo went away.
    fn cut_off_pair() -> (PathBuf, SqliteStore) {
        let dir = std::env::temp_dir().join(format!("dingo-resume-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let store = SqliteStore::open(&dir.join("state.db")).unwrap();
        for (id, parent) in [("lead", None), ("child", Some("lead"))] {
            let mut run = sample_run(id, &dir);
            run.status = RunStatus::Running;
            run.parent_run_id = parent.map(str::to_owned);
            run.trigger = Some(parent.map_or("user", |_| "subagent").to_owned());
            run.session_id = Some(format!("session-{id}"));
            store.insert_run(&run).unwrap();
            cut_off(&store, &dir, id);
        }
        (dir, store)
    }

    fn cut_off(store: &SqliteStore, dir: &Path, id: &str) {
        store.note_turn(id, true).unwrap();
        store.set_last_exec_dir(id, dir).unwrap();
        store.touch_run_heartbeat(id).unwrap();
    }

    fn status_of(store: &SqliteStore, id: &str) -> RunStatus {
        store.get_run(id).unwrap().unwrap().status
    }

    #[test]
    fn a_subagent_that_was_cut_off_goes_on_by_itself_and_only_once() {
        let (dir, store) = cut_off_pair();
        store.recover_stale_runs(None).unwrap();
        resume_interrupted_runs(&store, &dir, now_ms());
        assert_eq!(status_of(&store, "child"), RunStatus::Waiting);
        // The lead goes on too, and must not start the same work again.
        let told = crate::inbox::load_inbox(&dir, "lead").unwrap().messages;
        assert_eq!(told.len(), 1);
        let told = &told[0].body;
        assert!(told.contains("go on by themselves, in their own"), "{told}");
        assert!(!told.contains("stopped too"), "{told}");

        // Another start of Dingo before it could go on is no second try.
        store.recover_stale_runs(None).unwrap();
        resume_interrupted_runs(&store, &dir, now_ms());
        assert_eq!(store.resumes("child").unwrap(), (true, 1));

        let broker = Arc::new(Mutex::new(Broker::new()));
        let started = std::cell::RefCell::new(Vec::new());
        let start = |id: &str| {
            started.borrow_mut().push(id.to_owned());
            broker.lock().unwrap().active_runs.insert(id.to_owned());
            Ok(())
        };
        let later = now_ms() + 1;
        resume_waiting_runs_with(&dir, &broker, later, start).unwrap();
        resume_waiting_runs_with(&dir, &broker, later, start).unwrap();
        assert_eq!(*started.borrow(), ["child"], "the work starts once");
        let heard = crate::inbox::drain_steer_messages(&dir, "child").unwrap();
        assert_eq!(heard.len(), 1);
        assert!(heard[0].body.contains("look before you repeat"));
        assert!(!heard[0].body.contains("The task:"), "its session knows it");
        let child = store.get_run("child").unwrap().unwrap();
        assert_eq!(child.session_id.as_deref(), Some("session-child"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_full_daemon_keeps_a_waiting_run_and_a_broken_one_tells_the_lead() {
        let (dir, store) = cut_off_pair();
        store.recover_stale_runs(None).unwrap();
        resume_interrupted_runs(&store, &dir, now_ms());
        crate::inbox::drain_steer_messages(&dir, "lead").unwrap();
        let broker = Arc::new(Mutex::new(Broker::new()));
        let later = now_ms() + 1;
        let full = |_: &str| Err("daemon at capacity (4/4)".to_owned());
        resume_waiting_runs_with(&dir, &broker, later, full).unwrap();
        resume_waiting_runs_with(&dir, &broker, later, full).unwrap();
        assert_eq!(status_of(&store, "child"), RunStatus::Waiting);
        let messages = crate::inbox::load_inbox(&dir, "child").unwrap().messages;
        assert_eq!(messages.len(), 1);

        let broken = |_: &str| Err("the settings cannot be read".to_owned());
        resume_waiting_runs_with(&dir, &broker, later, broken).unwrap();
        assert_eq!(status_of(&store, "child"), RunStatus::Failed);
        let told = crate::inbox::load_inbox(&dir, "lead").unwrap().messages;
        assert!(told[0].body.contains("settings cannot be read"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_subagent_that_keeps_being_cut_off_ends_and_its_lead_hears_why() {
        let (dir, store) = cut_off_pair();
        let messages = || crate::inbox::load_inbox(&dir, "lead").unwrap().messages;
        for _ in 0..MAX_RESUMES {
            store.recover_stale_runs(None).unwrap();
            resume_interrupted_runs(&store, &dir, now_ms());
            assert_eq!(status_of(&store, "child"), RunStatus::Waiting);
            store
                .transition_run_status("child", RunStatus::Running, None, None)
                .unwrap();
            cut_off(&store, &dir, "child");
        }
        crate::inbox::drain_steer_messages(&dir, "lead").unwrap();
        store.recover_stale_runs(None).unwrap();
        resume_interrupted_runs(&store, &dir, now_ms());
        assert_eq!(status_of(&store, "child"), RunStatus::Failed);
        assert_eq!(messages().len(), 1);
        assert!(messages()[0].body.contains("each of the 3 times"));
        resume_interrupted_runs(&store, &dir, now_ms());
        assert_eq!(messages().len(), 1, "it hears it once");

        // Work that came to its end gives a run its tries back.
        for status in [
            RunStatus::Running,
            RunStatus::Verifying,
            RunStatus::Completed,
        ] {
            store
                .transition_run_status("child", status, None, None)
                .unwrap();
        }
        assert_eq!(store.resumes("child").unwrap(), (true, 0));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn what_somebody_stopped_never_goes_on() {
        type Stop = fn(&SqliteStore, &Path);
        let stops: [(&str, Stop); 6] = [
            ("the user stopped it", |store, _| {
                store.note_cancel("child").unwrap()
            }),
            ("Alpha stopped it", |store, _| {
                store.note_stopped_by("child", StoppedBy::Alpha).unwrap()
            }),
            ("the user stopped its lead", |store, _| {
                store.note_cancel("lead").unwrap()
            }),
            ("a workflow led it", |store, _| {
                store.note_turn("child", false).unwrap()
            }),
            ("its lead is gone", |store, _| {
                store.delete_run_rows("lead").unwrap();
            }),
            ("its folder is gone", |store, dir| {
                store.set_last_exec_dir("child", &dir.join("no")).unwrap()
            }),
        ];
        for (why, stop) in stops {
            let (dir, store) = cut_off_pair();
            stop(&store, &dir);
            store.recover_stale_runs(None).unwrap();
            resume_interrupted_runs(&store, &dir, now_ms());
            assert_eq!(status_of(&store, "child"), RunStatus::Failed, "{why}");
            assert!(store.runs_to_resume(i64::MAX).unwrap().is_empty(), "{why}");
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn a_used_up_subscription_lets_a_session_go_on_when_it_resets() {
        let (dir, store) = cut_off_pair();
        let text = "and check the links".to_owned();
        store
            .append_event("lead", 1, "user", &AgentEvent::TextDelta { text })
            .unwrap();
        let reset = now_ms() + 3_600_000;
        assert!(store.wait_until("lead", reset, Some("limit")).unwrap());
        // The wait belongs to the database, so a new daemon finds it. What else the session gets
        // in the meantime does not start it early.
        store.recover_stale_runs(None).unwrap();
        resume_interrupted_runs(&store, &dir, now_ms());
        let broker = Arc::new(Mutex::new(Broker::new()));
        let child = store.get_run("child").unwrap().unwrap();
        assert_eq!(child.status, RunStatus::Waiting);
        crate::inbox::enqueue_message(
            &dir,
            "lead",
            "note",
            crate::inbox::DeliveryLane::Steer,
            "a subagent is done",
            true,
            1,
        )
        .unwrap();
        let never = |_: &Path, _: &Arc<Mutex<Broker>>, _: &str, _: String, _: bool| {
            panic!("the limit still holds")
        };
        assert!(!wake_run_with_pending_notices_with(&dir, &broker, "lead", never).unwrap());

        let started = std::cell::RefCell::new(Vec::new());
        let start = |id: &str| {
            started.borrow_mut().push(id.to_owned());
            Ok(())
        };
        resume_waiting_runs_with(&dir, &broker, reset - 1, start).unwrap();
        assert!(!started.borrow().contains(&"lead".to_owned()));
        started.borrow_mut().clear();
        store.stop_waiting("child", StoppedBy::User).unwrap();
        resume_waiting_runs_with(&dir, &broker, reset + 2 * 60_000, start).unwrap();
        assert_eq!(*started.borrow(), ["lead"]);
        let messages = crate::inbox::load_inbox(&dir, "lead").unwrap().messages;
        assert!(messages.iter().any(|m| m.body.contains("check the links")));
        let _ = fs::remove_dir_all(&dir);
    }

    /// The files of the user are not the copy that the run worked in.
    #[test]
    fn an_undone_message_does_not_come_back_when_the_limit_resets() {
        let (dir, store) = cut_off_pair();
        let text = "delete the old reports".to_owned();
        store
            .append_event("lead", 1, "user", &AgentEvent::TextDelta { text })
            .unwrap();
        assert!(store.wait_until("lead", 1, Some("limit")).unwrap());
        // The daemon was full when its time came, so the message to go on is still there.
        let broker = Arc::new(Mutex::new(Broker::new()));
        let full = |_: &str| Err("daemon at capacity (4/4)".to_owned());
        resume_waiting_runs_with(&dir, &broker, now_ms(), full).unwrap();
        let waiting = |id: &str| crate::inbox::load_inbox(&dir, id).unwrap().messages;
        assert!(waiting("lead")[0].body.contains("delete the old reports"));

        let lead = store.get_run("lead").unwrap().unwrap();
        let last = store.list_events("lead").unwrap().last().unwrap().seq;
        let undone = crate::rewind::Messages::find(&store, &lead, last, last, &[]).unwrap();
        undone.take_back(&store, &lead, false).unwrap();
        assert_eq!(status_of(&store, "lead"), RunStatus::Cancelled);
        assert!(store.runs_to_resume(i64::MAX).unwrap().is_empty());
        assert!(waiting("lead").is_empty(), "{:?}", waiting("lead"));
        let lead = store.get_run("lead").unwrap().unwrap();
        assert!(!resume_message(&store, &lead).contains("delete the old reports"));
        let _ = fs::remove_dir_all(&dir);
    }

    /// The turn stops by itself once it is asked to, and nothing is lost when a step fails.
    #[test]
    fn a_message_is_taken_back_while_the_agent_works() {
        let (dir, store) = cut_off_pair();
        let say = |role: &str, text: &str| {
            let text = text.to_owned();
            store
                .append_event("lead", 0, role, &AgentEvent::TextDelta { text })
                .unwrap();
        };
        say("user", "delete the old reports");
        let asked = store.list_events("lead").unwrap().last().unwrap().seq;
        let broker = Arc::new(Mutex::new(Broker::new()));
        let work = || {
            let stop = Arc::new(AtomicBool::new(false));
            let turn = ActiveRunGuard::try_reserve_existing(
                Arc::clone(&broker),
                "lead".to_owned(),
                Arc::clone(&stop),
                usize::MAX,
            )
            .unwrap();
            thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(5));
                }
                drop(turn);
            })
        };
        let said = || {
            let (_, active) = crate::engine::active_transcript(store.list_events("lead").unwrap());
            active.iter().any(|e| e.seq == asked)
        };
        let ask = |before_seq, prompt: Option<&str>| {
            let ask = TakeBack {
                run_id: "lead".to_owned(),
                before_seq,
                seen_seq: asked,
                own: Vec::new(),
                restore_files: false,
                prompt: prompt.map(UserText::from),
                no_review: true,
            };
            execute_take_back(&dir, &broker, &ask)
        };

        // A request that cannot work stops nobody.
        let turn = work();
        let err = ask(asked + 40, None).unwrap_err();
        assert_eq!(err, "This message is no longer in the chat.");
        assert!(!turn.is_finished());

        say("hunter", "said since the user looked");
        let (_, marker, _) = ask(asked, None).unwrap();
        turn.join().unwrap();
        assert!(!said());
        assert!(broker.lock().unwrap().active_runs.is_empty());

        // The same for the way back.
        let turn = work();
        execute_bring_back(&dir, &broker, "lead", marker.unwrap()).unwrap();
        turn.join().unwrap();
        assert!(said());

        let _ = fs::remove_dir_all(&dir);
    }

    /// Whether the new turn cannot be prepared or ends before its message is in the chat, and
    /// whether or not the files were to be put back: the old messages are there.
    #[test]
    fn messages_are_not_lost_when_the_new_one_cannot_start() {
        for (restore_files, ends_early) in
            [(false, false), (true, false), (false, true), (true, true)]
        {
            let (dir, store) = cut_off_pair();
            let repo = dir.join("files");
            fs::create_dir(&repo).unwrap();
            init_test_repo(&repo);
            let file = repo.join("report.txt");
            fs::write(&file, "before").unwrap();
            let run = store.get_run("child").unwrap().unwrap();
            let writes = crate::rewind::Writes::UserCheckout;
            // The prompt of the run is the first message.
            let turn = crate::rewind::TurnRecorder::start(&store, &repo, &run.id, Some(2), writes);
            let text = "delete the old reports".to_owned();
            store
                .append_event("child", 0, "user", &AgentEvent::TextDelta { text })
                .unwrap();
            let asked = store.list_events("child").unwrap().last().unwrap().seq;
            fs::write(&file, "after").unwrap();
            drop(turn.expect("record the turn"));
            store.stop_waiting("child", StoppedBy::User).unwrap();

            let db = rusqlite::Connection::open(dir.join("state.db")).unwrap();
            if ends_early {
                // The lead works in a worktree that the subagent is not in.
                let copy = dir.join("copy");
                fs::create_dir(&copy).unwrap();
                db.execute(
                    "UPDATE runs SET worktree_path = ?1 WHERE id = 'lead'",
                    [copy.display().to_string()],
                )
                .unwrap();
            } else {
                db.execute("UPDATE runs SET bot_id = 'nobody' WHERE id = 'child'", [])
                    .unwrap();
            }
            let broker = Arc::new(Mutex::new(Broker::new()));
            let ask = TakeBack {
                run_id: "child".to_owned(),
                before_seq: asked,
                seen_seq: asked,
                own: Vec::new(),
                restore_files,
                prompt: Some("keep them".to_owned().into()),
                no_review: true,
            };
            let case = format!("files: {restore_files}, early end: {ends_early}");
            let err = execute_take_back(&dir, &broker, &ask).expect_err(&case);
            assert_eq!(
                err.contains("stay undone"),
                restore_files && ends_early,
                "{err}"
            );
            let (_, active) = crate::engine::active_transcript(store.list_events("child").unwrap());
            assert!(active.iter().any(|e| e.seq == asked), "{case}: {err}");
            let run = store.get_run("child").unwrap().unwrap();
            assert_eq!(run.session_id.as_deref(), Some("session-child"), "{case}");
            // Nothing was touched when the turn could not even be prepared.
            let left = fs::read_to_string(&file).unwrap();
            let undone = restore_files && ends_early;
            assert_eq!(left, if undone { "before" } else { "after" }, "{case}");
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn a_waiting_run_never_goes_on_in_another_folder() {
        for is_there in [false, true] {
            let (dir, store) = cut_off_pair();
            let copy = dir.join("copy");
            if is_there {
                fs::create_dir_all(&copy).unwrap();
            }
            // Its worktree is no longer on record, so the project would be the next best folder.
            for id in ["lead", "child"] {
                store.clear_worktree(id).unwrap();
            }
            store.set_last_exec_dir("child", &copy).unwrap();
            assert!(store.wait_until("child", 1, Some("limit")).unwrap());
            store
                .update_run_status("lead", RunStatus::Completed, None, None)
                .unwrap();
            let broker = Arc::new(Mutex::new(Broker::new()));
            // Its notice would start a turn of the lead.
            broker.lock().unwrap().active_runs.insert("lead".into());
            resume_waiting_runs(&dir, &broker);
            let deadline = Instant::now() + Duration::from_secs(20);
            while !status_of(&store, "child").is_terminal() {
                assert!(Instant::now() < deadline, "{is_there}");
                thread::sleep(Duration::from_millis(20));
            }
            let child = store.get_run("child").unwrap().unwrap();
            assert_eq!(child.status, RunStatus::Failed);
            let error = child.error.unwrap();
            assert!(error.contains("folder"), "{error}");
            assert_eq!(child.session_id.as_deref(), Some("session-child"));
            // The notice follows the status.
            let told = || crate::inbox::load_inbox(&dir, "lead").unwrap().messages;
            while !told().iter().any(|m| m.body.contains(&error)) {
                assert!(Instant::now() < deadline, "{:?}", told());
                thread::sleep(Duration::from_millis(20));
            }
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn a_session_is_not_merged_while_a_subagent_waits_in_its_copy() {
        let (dir, store) = cut_off_pair();
        let lead = store.get_run("lead").unwrap().unwrap();
        let copy = lead.worktree_path.clone().unwrap();
        let objection = || crate::diff_review::merge_objection(&dir, &lead);
        store.set_last_exec_dir("child", &copy).unwrap();
        assert_eq!(objection(), None);
        assert!(store.wait_until("child", i64::MAX, Some("limit")).unwrap());
        assert!(objection().unwrap().contains("waits"));
        store.stop_waiting("child", StoppedBy::User).unwrap();
        assert_eq!(objection(), None);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Every way to stop a lead whose subagent, and the subagent of that one, wait for a limit.
    #[test]
    fn stopping_a_lead_stops_the_subagents_that_wait() {
        for lead_status in [RunStatus::Running, RunStatus::Waiting, RunStatus::Completed] {
            let (dir, store) = cut_off_pair();
            let mut below = sample_run("below", &dir);
            below.status = RunStatus::Running;
            below.parent_run_id = Some("child".to_owned());
            store.insert_run(&below).unwrap();
            cut_off(&store, &dir, "below");
            let reset = now_ms() + 3_600_000;
            assert!(store.wait_until("below", reset, Some("limit")).unwrap());
            assert!(store.wait_until("child", reset, Some("limit")).unwrap());
            let broker = Arc::new(Mutex::new(Broker::new()));
            let flag = Arc::new(AtomicBool::new(false));
            match lead_status {
                RunStatus::Waiting => {
                    assert!(store.wait_until("lead", reset, Some("limit")).unwrap());
                }
                RunStatus::Running => {
                    let mut b = broker.lock().unwrap();
                    b.active_cancels.insert("lead".into(), Arc::clone(&flag));
                    b.active_runs.insert("lead".into());
                }
                _ => store
                    .update_run_status("lead", RunStatus::Completed, None, None)
                    .unwrap(),
            }

            execute_cancel(&dir, &broker, "lead").unwrap();
            for id in ["child", "below"] {
                let run = store.get_run(id).unwrap().unwrap();
                assert_eq!(run.status, RunStatus::Cancelled, "{lead_status:?} {id}");
                assert_eq!(run.end.unwrap().stopped_by, StoppedBy::User);
            }
            // The news about them starts no turn of a lead that the user has just stopped.
            let woken = crate::inbox::list_wake_on_restart_runs(&dir).unwrap();
            assert!(!woken.contains(&"lead".to_owned()), "{lead_status:?}");

            // The user goes on with the lead. That brings none of them back.
            store
                .update_run_status("lead", RunStatus::Running, None, None)
                .unwrap();
            let never = |id: &str| panic!("{id} starts again");
            resume_waiting_runs_with(&dir, &broker, i64::MAX, never).unwrap();
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn a_subagent_of_a_stopped_lead_neither_waits_nor_starts() {
        let (dir, store) = cut_off_pair();
        let reset = now_ms() + 3_600_000;
        // The lead has not noticed yet that the user stopped it.
        store.note_cancel("lead").unwrap();
        assert!(!store.wait_until("child", reset, Some("limit")).unwrap());

        // A run that waits already, whose lead was stopped where nobody looked for it.
        store
            .update_run_status("lead", RunStatus::Completed, None, None)
            .unwrap();
        assert!(store.wait_until("child", reset, Some("limit")).unwrap());
        store
            .update_run_status("lead", RunStatus::Cancelled, None, None)
            .unwrap();
        let broker = Arc::new(Mutex::new(Broker::new()));
        let never = |id: &str| panic!("{id} starts again");
        resume_waiting_runs_with(&dir, &broker, i64::MAX, never).unwrap();
        assert_eq!(status_of(&store, "child"), RunStatus::Cancelled);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_waiting_run_can_be_stopped_and_stays_stopped() {
        let (dir, store) = cut_off_pair();
        store.recover_stale_runs(None).unwrap();
        resume_interrupted_runs(&store, &dir, now_ms());
        let broker = Arc::new(Mutex::new(Broker::new()));
        execute_cancel(&dir, &broker, "child").unwrap();
        let child = store.get_run("child").unwrap().unwrap();
        assert_eq!(child.status, RunStatus::Cancelled);
        assert_eq!(child.end.unwrap().stopped_by, StoppedBy::User);
        assert_eq!(child.waits_until_ms, None);
        assert!(store.runs_to_resume(i64::MAX).unwrap().is_empty());
        assert!(execute_cancel(&dir, &broker, "child").is_err());
        store.recover_stale_runs(None).unwrap();
        resume_interrupted_runs(&store, &dir, now_ms());
        assert_eq!(status_of(&store, "child"), RunStatus::Cancelled);
        let _ = fs::remove_dir_all(&dir);
    }

    fn sample_run(id: &str, project_root: &Path) -> RunRecord {
        RunRecord {
            routing: None,
            bot_id: None,
            bot_revision_id: None,
            project_id: None,
            trigger: None,
            id: id.to_owned(),
            parent_run_id: None,
            role_name: "hunter".to_owned(),
            project_root: project_root.to_path_buf(),
            prompt: "do work".to_owned(),
            provider: ProviderId::CLAUDE,
            watchdog: None,
            status: RunStatus::Completed,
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
            created_at_ms: 0,
            updated_at_ms: 0,
            summary: None,
            error: None,
            worktree_path: Some(PathBuf::from("/tmp/wt")),
            branch_name: Some("dingo/branch".to_owned()),
            base_branch: Some("main".to_owned()),
            name: Some(id.to_owned()),
        }
    }

    fn test_git(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            // A merge makes a commit too, and a new computer does not know who that is.
            .args(["-c", "user.name=dingo", "-c", "user.email=dingo@local"])
            .args(args)
            .current_dir(dir)
            .output()
            .expect("spawn git");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    fn init_test_repo(root: &Path) {
        fs::create_dir_all(root).expect("mkdir repo");
        test_git(root, &["init", "-q"]);
        test_git(root, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        fs::write(root.join("README.md"), "initial\n").expect("write readme");
        test_git(root, &["add", "README.md"]);
        test_git(
            root,
            &[
                "-c",
                "user.name=dingo",
                "-c",
                "user.email=dingo@local",
                "commit",
                "-q",
                "-m",
                "initial",
            ],
        );
    }

    fn add_test_worktree(repo: &Path, worktree: &Path, branch: &str) {
        if let Some(parent) = worktree.parent() {
            fs::create_dir_all(parent).expect("mkdir worktree parent");
        }
        let worktree_str = worktree.to_string_lossy().into_owned();
        test_git(
            repo,
            &["worktree", "add", "-q", "-b", branch, &worktree_str],
        );
    }

    fn commit_test_file(worktree: &Path, name: &str, content: &str) {
        fs::write(worktree.join(name), content).expect("write file");
        test_git(worktree, &["add", name]);
        test_git(
            worktree,
            &[
                "-c",
                "user.name=dingo",
                "-c",
                "user.email=dingo@local",
                "commit",
                "-q",
                "-m",
                "change",
            ],
        );
    }

    fn queueable_run(
        id: &str,
        project_root: &Path,
        worktree_path: &Path,
        branch: &str,
        base: &str,
    ) -> RunRecord {
        let mut run = sample_run(id, project_root);
        run.status = RunStatus::ReadyForMerge;
        run.worktree_path = Some(worktree_path.to_path_buf());
        run.branch_name = Some(branch.to_owned());
        run.base_branch = Some(base.to_owned());
        run
    }

    #[test]
    fn session_routing_survives_restart_without_touching_sibling_or_live_session() {
        let dir = std::env::temp_dir().join(format!("dg-route-{}", Uuid::new_v4()));
        let db = dir.join("state.db");
        let broker = Arc::new(Mutex::new(Broker::new()));
        {
            let store = SqliteStore::open(&db).unwrap();
            let mut a = sample_run("a", &dir);
            a.provider = ProviderId::OPENCODE;
            a.session_id = Some("old-session".into());
            a.status = RunStatus::Running;
            store.insert_run(&a).unwrap();
            let mut b = sample_run("b", &dir);
            b.routing = Some(RoleModelConfig {
                provider: Some(ProviderId::CLAUDE),
                model: Some("other".into()),
                effort: None,
            });
            store.insert_run(&b).unwrap();
            update_run_routing(&dir, &broker, "a", |r| r.effort = Some(EffortLevel::High)).unwrap();
            update_run_routing(&dir, &broker, "a", |r| {
                r.provider = Some(ProviderId::CODEX);
                r.model = Some("gpt-6.3-astra".into());
            })
            .unwrap();
        }
        drop(broker);
        let store = SqliteStore::open(&db).unwrap();
        let a = store.get_run("a").unwrap().unwrap();
        assert_eq!(a.provider, ProviderId::OPENCODE);
        assert_eq!(a.session_id.as_deref(), Some("old-session"));
        assert_eq!(a.status, RunStatus::Running);
        assert!(store.list_events("a").unwrap().is_empty());
        assert_eq!(
            follow_routing(&a),
            (
                ProviderId::CODEX,
                Some("gpt-6.3-astra".into()),
                Some(EffortLevel::High)
            )
        );
        let b = store.get_run("b").unwrap().unwrap();
        assert_eq!(
            follow_routing(&b),
            (ProviderId::CLAUDE, Some("other".into()), None)
        );
        store.update_routing("a", |r| r.effort = None).unwrap();
        assert_eq!(
            follow_routing(&store.get_run("a").unwrap().unwrap()),
            (ProviderId::CODEX, Some("gpt-6.3-astra".into()), None)
        );
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn legacy_session_keeps_its_provider_instead_of_project_default() {
        let mut run = sample_run("legacy", Path::new("/tmp"));
        run.provider = ProviderId::CODEX;
        assert_eq!(follow_routing(&run), (ProviderId::CODEX, None, None));
    }

    #[test]
    fn client_envelope_roundtrip_and_legacy_compat() {
        // A raw legacy ClientRequest must still parse, with no correlation metadata.
        let legacy: ClientEnvelope = serde_json::from_str(r#"{"cmd":"ping"}"#).unwrap();
        assert_eq!(legacy.req_id, None);
        assert_eq!(legacy.protocol_version, None);
        assert_eq!(legacy.request, ClientRequest::Ping);

        let env = ClientEnvelope {
            req_id: Some("req-42".to_owned()),
            protocol_version: Some(PROTOCOL_VERSION),
            request: ClientRequest::GetEventsAfter {
                run_id: "abc".to_owned(),
                after_seq: 7,
            },
        };
        let json = serde_json::to_string(&env).unwrap();
        let parsed: ClientEnvelope = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, env);

        // The same line still deserializes as a bare ClientRequest for legacy daemons.
        let raw: ClientRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(
            raw,
            ClientRequest::GetEventsAfter {
                run_id: "abc".to_owned(),
                after_seq: 7,
            }
        );
    }

    #[test]
    fn server_envelope_roundtrip_and_legacy_compat() {
        // A raw legacy ServerMessage parses into an envelope with the default version.
        let legacy: ServerEnvelope = serde_json::from_str(r#"{"type":"pong"}"#).unwrap();
        assert_eq!(legacy.req_id, None);
        assert_eq!(legacy.protocol_version, PROTOCOL_VERSION);
        assert_eq!(legacy.schema_version, crate::adapter::EVENT_SCHEMA_VERSION);
        assert_eq!(legacy.message, ServerMessage::Pong);

        let env = ServerEnvelope {
            req_id: Some("req-7".to_owned()),
            protocol_version: PROTOCOL_VERSION,
            schema_version: default_event_schema_version(),
            message: ServerMessage::Started {
                run_id: "r1".to_owned(),
            },
        };
        let json = serde_json::to_string(&env).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            value["schema_version"],
            serde_json::json!(crate::adapter::EVENT_SCHEMA_VERSION)
        );
        assert_eq!(
            value["protocol_version"],
            serde_json::json!(PROTOCOL_VERSION)
        );

        // Legacy ServerMessage parsers read the flat JSON and ignore envelope metadata.
        let legacy_msg: ServerMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(
            legacy_msg,
            ServerMessage::Started {
                run_id: "r1".to_owned(),
            }
        );

        let parsed: ServerEnvelope = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, env);
    }

    #[test]
    fn broadcast_lines_carry_schema_version() {
        let (tx, rx) = mpsc::sync_channel::<String>(4);
        let mut broker = Broker::new();
        broker.add_client(ClientWriter { tx: Arc::new(tx) });

        broker.broadcast(&ServerMessage::Pong);

        let line = rx.try_recv().expect("broadcast line");
        let value: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(
            value["schema_version"],
            serde_json::json!(crate::adapter::EVENT_SCHEMA_VERSION)
        );
        assert_eq!(value["type"], serde_json::json!("pong"));
    }

    #[test]
    fn version_message_carries_protocol_version_without_duplicate_keys() {
        let (tx, rx) = mpsc::sync_channel::<String>(4);
        let mut writer = ClientWriter { tx: Arc::new(tx) };
        send_reply(
            &mut writer,
            Some("req-v"),
            &ServerMessage::Version {
                build_id: "b1".to_owned(),
                pid: 7,
                active_runs: 0,
                protocol_version: PROTOCOL_VERSION,
            },
        );
        let line = rx.recv().unwrap();
        // Exactly one `protocol_version` key: parseable both as envelope and message.
        let env: ServerEnvelope = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(env.req_id.as_deref(), Some("req-v"));
        assert_eq!(env.protocol_version, PROTOCOL_VERSION);
        let msg: ServerMessage = serde_json::from_str(line.trim()).unwrap();
        match msg {
            ServerMessage::Version {
                protocol_version, ..
            } => assert_eq!(protocol_version, PROTOCOL_VERSION),
            other => panic!("expected Version, got {other:?}"),
        }
    }

    #[test]
    fn started_reply_echoes_req_id() {
        let (tx, rx) = mpsc::sync_channel::<String>(4);
        let mut writer = ClientWriter { tx: Arc::new(tx) };
        send_reply(
            &mut writer,
            Some("req-99"),
            &ServerMessage::Started {
                run_id: "run-1".to_owned(),
            },
        );
        let line = rx.recv().unwrap();
        let env: ServerEnvelope = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(env.req_id.as_deref(), Some("req-99"));
        assert_eq!(env.protocol_version, PROTOCOL_VERSION);
        assert_eq!(
            env.message,
            ServerMessage::Started {
                run_id: "run-1".to_owned(),
            }
        );
    }

    #[test]
    fn shutdown_if_idle_rejects_when_busy() {
        let broker = Arc::new(Mutex::new(Broker::new()));

        let (reply, idle) = shutdown_if_idle_response(&broker);
        assert!(idle);
        assert_eq!(reply, ServerMessage::Pong);

        broker.lock().unwrap().active_ops = 1;
        let (reply, idle) = shutdown_if_idle_response(&broker);
        assert!(!idle, "busy daemon must refuse idle shutdown");
        match reply {
            ServerMessage::Error { message } => assert!(message.contains("busy")),
            other => panic!("expected Error, got {other:?}"),
        }
    }

    #[test]
    fn settings_choose_how_full_a_model_gets_before_a_session_is_shortened() {
        let dir = std::env::temp_dir().join(format!("dg-compact-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let at = |configured| compact_percent(&dir, &dir, configured);
        assert_eq!(at(80), 80);
        let chosen = r#"{"everywhere":{"compact":{"options":{"percent":"50"}}}}"#;
        fs::write(dir.join("features.json"), chosen).unwrap();
        assert_eq!((at(80), at(30)), (50, 50));
        // What the first trial build stored here means nothing any more.
        let old = r#"{"everywhere":{"compact":{"options":{"tokens":"150000"}}}}"#;
        fs::write(dir.join("features.json"), old).unwrap();
        assert_eq!(at(80), 80);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_compact_threshold_clamps_and_broadcasts() {
        let broker = Arc::new(Mutex::new(Broker::new()));
        let (tx, rx) = mpsc::sync_channel::<String>(8);
        broker
            .lock()
            .unwrap()
            .add_client(ClientWriter { tx: Arc::new(tx) });

        assert_eq!(apply_compact_threshold(&broker, 100), 95);
        assert_eq!(broker.lock().unwrap().compact_threshold_override, Some(95));
        let line = rx.recv().unwrap();
        let env: ServerEnvelope = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(
            env.message,
            ServerMessage::CompactThresholdChanged { threshold_pct: 95 }
        );

        assert_eq!(apply_compact_threshold(&broker, 3), 10);
        assert_eq!(broker.lock().unwrap().compact_threshold_override, Some(10));
        let line = rx.recv().unwrap();
        let env: ServerEnvelope = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(
            env.message,
            ServerMessage::CompactThresholdChanged { threshold_pct: 10 }
        );
    }

    #[test]
    fn merge_queue_groups_runs_by_project() {
        let a1 = sample_run("a1", Path::new("/tmp/proj-a"));
        let b1 = sample_run("b1", Path::new("/tmp/proj-b"));
        let a2 = sample_run("a2", Path::new("/tmp/proj-a"));

        let grouped = group_runs_by_project(vec![a1, b1, a2]);
        assert_eq!(grouped.len(), 2, "runs must split into two project groups");

        let a_ids: Vec<&str> = grouped[Path::new("/tmp/proj-a")]
            .iter()
            .map(|r| r.id.as_str())
            .collect();
        assert_eq!(
            a_ids,
            vec!["a1", "a2"],
            "insertion order preserved per project"
        );
        assert_eq!(grouped[Path::new("/tmp/proj-b")][0].id, "b1");

        let keys: Vec<PathBuf> = grouped.keys().cloned().collect();
        assert_eq!(
            keys,
            vec![PathBuf::from("/tmp/proj-a"), PathBuf::from("/tmp/proj-b")],
            "BTreeMap gives deterministic project ordering"
        );
    }

    #[test]
    fn merge_queue_approved_ids_only_keep_selected_runs() {
        let pool = vec![
            sample_run("a1", Path::new("/tmp/proj-a")),
            sample_run("b1", Path::new("/tmp/proj-b")),
            sample_run("a2", Path::new("/tmp/proj-a")),
        ];

        let approved = vec!["b1".to_owned(), "a2".to_owned()];
        let selected = select_approved_merge_runs(pool.clone(), Some(&approved)).expect("select");
        let ids: Vec<&str> = selected.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["b1", "a2"],
            "only approved runs survive, in queue order"
        );

        let none: Vec<String> = Vec::new();
        assert!(select_approved_merge_runs(pool.clone(), Some(&none)).is_err());
        assert_eq!(
            select_approved_merge_runs(pool, None)
                .expect("legacy")
                .len(),
            3
        );
    }

    #[test]
    fn merge_queue_rejects_stale_or_unknown_ids_entirely() {
        let pool = vec![sample_run("a1", Path::new("/tmp/proj-a"))];
        let approved = vec!["a1".to_owned(), "gone".to_owned()];
        let err = select_approved_merge_runs(pool, Some(&approved)).expect_err("reject");
        assert!(err.contains("gone"), "the rejected id must be named: {err}");
    }

    #[test]
    fn merge_queue_preview_lists_branch_base_and_verification() {
        let root = std::env::temp_dir().join(format!("dingo-mq-preview-{}", uuid::Uuid::new_v4()));
        let repo = root.join("repo");
        init_test_repo(&repo);
        let worktree = root.join("wt-feature");
        add_test_worktree(&repo, &worktree, "dingo/feature");
        commit_test_file(&worktree, "feature.txt", "feature\n");

        let dir = root.join("data");
        fs::create_dir_all(&dir).expect("mkdir");
        let store = SqliteStore::open(&dir.join("state.db")).expect("store");

        let mut ready = queueable_run("ready-1", &repo, &worktree, "dingo/feature", "main");
        ready.status = RunStatus::ReadyForMerge;
        store.insert_run(&ready).expect("insert ready");

        let mut active = sample_run("active-1", &repo);
        active.status = RunStatus::Running;
        store.insert_run(&active).expect("insert active");

        store
            .record_verification(
                &ready.id,
                &VerificationResult {
                    command: "cargo test".to_owned(),
                    exit_code: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                    passed: true,
                    not_run: false,
                },
            )
            .expect("record verification");

        let broker = Arc::new(Mutex::new(Broker::new()));
        let candidates = collect_merge_candidates(&dir, &broker).expect("preview");
        assert_eq!(candidates.len(), 1, "only the mergeable run is listed");
        let candidate = &candidates[0];
        assert_eq!(candidate.run_id, "ready-1");
        assert_eq!(candidate.branch_name, "dingo/feature");
        assert_eq!(candidate.base_branch, "main");
        assert_eq!(candidate.project_root, repo);
        assert_eq!(candidate.status, RunStatus::ReadyForMerge);
        let verification = candidate.last_verification.as_ref().expect("verification");
        assert_eq!(verification.command, "cargo test");
        assert!(verification.passed);
        let _ = fs::remove_dir_all(&root);
    }

    /// A repo under `root` with one branch that is ready to merge, recorded in `store`.
    fn add_queued_project(root: &Path, name: &str, store: &SqliteStore) -> PathBuf {
        let repo = root.join(name);
        init_test_repo(&repo);
        let worktree = root.join(format!("wt-{name}"));
        add_test_worktree(&repo, &worktree, "dingo/feature");
        commit_test_file(&worktree, "feature.txt", "feature\n");
        let run = queueable_run(name, &repo, &worktree, "dingo/feature", "main");
        store.insert_run(&run).expect("insert run");
        repo
    }

    #[test]
    fn merge_queue_preview_says_which_checks_will_not_run() {
        let root = std::env::temp_dir().join(format!("dingo-mq-blocked-{}", Uuid::new_v4()));
        let store = SqliteStore::open(&root.join("data/state.db")).expect("store");
        for (name, config) in [
            ("unapproved", "[verify]\ncommands = [\"make evil\"]\n"),
            ("broken", "[verify\n"),
            ("plain", ""),
        ] {
            let repo = add_queued_project(&root, name, &store);
            fs::create_dir_all(repo.join(".dingo")).expect("mkdir");
            fs::write(repo.join(".dingo/config.toml"), config).expect("config");
        }

        let broker = Arc::new(Mutex::new(Broker::new()));
        let candidates = collect_merge_candidates(&root.join("data"), &broker).expect("preview");
        let preview = |name: &str| {
            let found = candidates.iter().find(|c| c.run_id == name);
            serde_json::to_value(found.expect("candidate")).expect("wire format")
        };
        let unapproved = preview("unapproved");
        assert_eq!(unapproved["verify_commands"], serde_json::json!([]));
        let reason = unapproved["verify_blocked"].as_str().expect("reason");
        assert!(reason.contains("dingo trust approve config"), "{reason}");
        assert!(preview("broken")["verify_blocked"].is_string());
        assert!(preview("plain")["verify_blocked"].is_null());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn daemon_merge_queue_merges_past_a_blocked_project_and_names_it() {
        let root = std::env::temp_dir().join(format!("dingo-mq-past-{}", Uuid::new_v4()));
        let data_dir = root.join("data");
        let store = SqliteStore::open(&data_dir.join("state.db")).expect("store");
        let blocked = add_queued_project(&root, "a-blocked", &store);
        let good = add_queued_project(&root, "b-good", &store);
        fs::create_dir_all(blocked.join(".dingo")).expect("mkdir");
        fs::write(
            blocked.join(".dingo/config.toml"),
            "[verify]\ncommands = [\"true\"]\n",
        )
        .expect("config");

        let broker = Arc::new(Mutex::new(Broker::new()));
        let (tx, rx) = mpsc::sync_channel::<String>(8);
        broker
            .lock()
            .unwrap()
            .add_client(ClientWriter { tx: Arc::new(tx) });
        execute_merge_queue(&data_dir, &broker, false, None).expect("the queue runs");

        assert!(good.join("feature.txt").exists());
        assert!(!blocked.join("feature.txt").exists());
        let status = |id: &str| store.get_run(id).unwrap().unwrap().status;
        assert_eq!(status("b-good"), RunStatus::Completed);
        assert_eq!(status("a-blocked"), RunStatus::ReadyForMerge);
        let reply: ServerEnvelope = serde_json::from_str(&rx.recv().unwrap()).unwrap();
        let ServerMessage::MergeQueueCompleted { summary } = reply.message else {
            panic!("unexpected reply {reply:?}");
        };
        assert!(summary.contains("merged=1"), "{summary}");
        assert!(summary.contains("not_verified=1"), "{summary}");
        assert!(
            summary.contains(blocked.to_str().expect("utf-8 path")),
            "{summary}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn merge_queue_preview_filters_ghost_and_empty_branches() {
        let root = std::env::temp_dir().join(format!("dingo-mq-ghost-{}", uuid::Uuid::new_v4()));
        let repo = root.join("repo");
        init_test_repo(&repo);

        let wt_real = root.join("wt-real");
        add_test_worktree(&repo, &wt_real, "dingo/real");
        commit_test_file(&wt_real, "real.txt", "real work\n");

        // Clean branch with zero commits ahead of main.
        let wt_empty = root.join("wt-empty");
        add_test_worktree(&repo, &wt_empty, "dingo/empty");

        // Branch that existed when the run was recorded, then was deleted.
        test_git(&repo, &["branch", "dingo/deleted"]);
        test_git(&repo, &["branch", "-D", "dingo/deleted"]);
        let wt_deleted = root.join("wt-deleted");

        // Repository whose project_root directory was removed after the run.
        let gone_repo = root.join("gone-repo");
        init_test_repo(&gone_repo);
        let wt_gone = root.join("wt-gone");
        add_test_worktree(&gone_repo, &wt_gone, "dingo/gone");
        commit_test_file(&wt_gone, "gone.txt", "gone\n");
        fs::remove_dir_all(&gone_repo).expect("remove project root");

        // Branch whose base ref cannot be resolved must be skipped safely.
        let wt_bad_base = root.join("wt-bad-base");
        add_test_worktree(&repo, &wt_bad_base, "dingo/bad-base");
        commit_test_file(&wt_bad_base, "bad-base.txt", "work\n");

        let dir = root.join("data");
        fs::create_dir_all(&dir).expect("mkdir");
        let store = SqliteStore::open(&dir.join("state.db")).expect("store");

        let runs = [
            queueable_run("real-1", &repo, &wt_real, "dingo/real", "main"),
            queueable_run("empty-1", &repo, &wt_empty, "dingo/empty", "main"),
            queueable_run("deleted-1", &repo, &wt_deleted, "dingo/deleted", "main"),
            queueable_run("gone-repo-1", &gone_repo, &wt_gone, "dingo/gone", "main"),
            queueable_run(
                "bad-base-1",
                &repo,
                &wt_bad_base,
                "dingo/bad-base",
                "missing-base",
            ),
        ];
        for run in &runs {
            store.insert_run(run).expect("insert run");
        }

        assert_eq!(merge_run_git_state(&runs[0]), MergeRunGitState::Eligible);
        assert_eq!(
            merge_run_git_state(&runs[1]),
            MergeRunGitState::AlreadyMerged
        );
        assert_eq!(
            merge_run_git_state(&runs[2]),
            MergeRunGitState::MissingBranch
        );
        assert_eq!(
            merge_run_git_state(&runs[3]),
            MergeRunGitState::MissingProjectRoot
        );
        assert_eq!(
            merge_run_git_state(&runs[4]),
            MergeRunGitState::MissingBaseBranch
        );

        let broker = Arc::new(Mutex::new(Broker::new()));
        let candidates = collect_merge_candidates(&dir, &broker).expect("preview");
        let ids: Vec<&str> = candidates.iter().map(|c| c.run_id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["real-1"],
            "ghost, missing-repo, empty, and bad-base branches must not appear in MergeQueuePreview"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_run_merged_by_hand_is_done_and_the_others_still_wait() {
        let root = std::env::temp_dir().join(format!("dingo-mq-hand-{}", uuid::Uuid::new_v4()));
        let repo = root.join("repo");
        init_test_repo(&repo);
        // The project had another branch open when the agents started.
        test_git(&repo, &["branch", "old"]);
        let mut runs = Vec::new();
        for id in ["merged", "dirty", "waits", "taken", "busy"] {
            let (worktree, branch) = (root.join(id), format!("dingo/{id}"));
            add_test_worktree(&repo, &worktree, &branch);
            commit_test_file(&worktree, &format!("{id}.txt"), id);
            runs.push(queueable_run(id, &repo, &worktree, &branch, "old"));
        }
        for id in ["merged", "dirty", "busy"] {
            test_git(&repo, &["merge", "--no-edit", &format!("dingo/{id}")]);
        }
        fs::write(root.join("dirty").join("more.txt"), "not committed").unwrap();

        // The session took the work of `taken` into its own branch, which is not in main.
        let session = root.join("session");
        add_test_worktree(&repo, &session, "dingo/session");
        test_git(&session, &["merge", "--no-edit", "dingo/taken"]);
        let mut lead = queueable_run("lead", &repo, &session, "dingo/session", "old");
        lead.status = RunStatus::Completed;
        runs[3].parent_run_id = Some(lead.id.clone());

        let dir = root.join("data");
        fs::create_dir_all(&dir).unwrap();
        let store = SqliteStore::open(&dir.join("state.db")).unwrap();
        store.insert_run(&lead).unwrap();
        for run in &runs {
            store.insert_run(run).unwrap();
        }
        let broker = Arc::new(Mutex::new(Broker::new()));
        broker.lock().unwrap().active_runs.insert("busy".to_owned());

        assert_eq!(finish_merged_runs(&dir, &broker), 2);
        let get = |id: &str| store.get_run(id).unwrap().unwrap();
        for id in ["merged", "taken"] {
            assert_eq!(get(id).status, RunStatus::Completed, "{id}");
            assert!(get(id).worktree_path.is_some(), "{id} keeps its folder");
        }
        for id in ["dirty", "waits", "busy"] {
            assert_eq!(get(id).status, RunStatus::ReadyForMerge, "{id}");
        }
        assert_eq!(finish_merged_runs(&dir, &broker), 0);
        let offered = eligible_merge_runs(&store, &HashSet::new()).unwrap();
        assert!(offered.iter().all(|run| run.id != "merged"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_subagent_whose_session_is_deleted_keeps_only_its_own_commits() {
        let root = std::env::temp_dir().join(format!("dingo-del-lead-{}", uuid::Uuid::new_v4()));
        let (repo, dir) = (root.join("repo"), root.join("data"));
        init_test_repo(&repo);
        fs::create_dir_all(&dir).unwrap();
        let (session, own) = (root.join("session"), root.join("own"));
        add_test_worktree(&repo, &session, "dingo/session");
        commit_test_file(&session, "session.txt", "not merged");
        add_test_worktree(&session, &own, "dingo/own");
        commit_test_file(&own, "own.txt", "own");
        let store = SqliteStore::open(&dir.join("state.db")).unwrap();
        for (id, folder, base) in [
            ("session", &session, "main"),
            ("own", &own, "dingo/session"),
        ] {
            let branch = format!("dingo/{id}");
            let run = queueable_run(id, &repo, folder, &branch, base);
            store.insert_run(&run).unwrap();
        }
        let start = test_git(&repo, &["rev-parse", "dingo/session"]);

        let broker = Arc::new(Mutex::new(Broker::new()));
        execute_delete(&dir, &broker, "session", true).unwrap();
        let run = store.get_run("own").unwrap().unwrap();
        assert_eq!(run.base_branch, Some(start.clone()));
        let diff = diff_worktree_branch(&repo, &start, "dingo/own", true).unwrap();
        assert!(
            diff.contains("own.txt") && !diff.contains("session.txt"),
            "{diff}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// Dingo forgets the branch of a session that was merged by hand, but the branch stays. Work
    /// merged into it from then on would reach nobody.
    #[test]
    fn a_subagent_of_a_session_merged_by_hand_goes_where_the_session_went() {
        let root = std::env::temp_dir().join(format!("dingo-mq-orphan-{}", uuid::Uuid::new_v4()));
        let (repo, dir) = (root.join("repo"), root.join("data"));
        init_test_repo(&repo);
        fs::create_dir_all(&dir).unwrap();
        let store = SqliteStore::open(&dir.join("state.db")).unwrap();
        // `child` went into the session too, but what it started has not.
        let mut from = (repo.clone(), "main".to_owned());
        for id in ["session", "child", "grandchild"] {
            let (folder, branch) = (root.join(id), format!("dingo/{id}"));
            add_test_worktree(&from.0, &folder, &branch);
            commit_test_file(&folder, &format!("{id}.txt"), id);
            let run = queueable_run(id, &repo, &folder, &branch, &from.1);
            store.insert_run(&run).unwrap();
            from = (folder, branch);
        }
        let other = root.join("other");
        add_test_worktree(&root.join("session"), &other, "dingo/other");
        commit_test_file(&other, "other.txt", "other");
        let run = queueable_run("other", &repo, &other, "dingo/other", "dingo/session");
        store.insert_run(&run).unwrap();
        test_git(&root.join("session"), &["merge", "-q", "dingo/child"]);
        test_git(&repo, &["merge", "-q", "dingo/session"]);

        let broker = Arc::new(Mutex::new(Broker::new()));
        execute_merge_queue(&dir, &broker, false, None).unwrap();
        for id in ["other", "grandchild"] {
            let run = store.get_run(id).unwrap().unwrap();
            assert_eq!(run.branch_name, None, "{id} is merged");
            assert!(repo.join(format!("{id}.txt")).exists(), "{id}");
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_session_that_gets_more_work_after_a_merge_by_hand_is_offered_again() {
        let root = std::env::temp_dir().join(format!("dingo-mq-again-{}", uuid::Uuid::new_v4()));
        let (repo, dir) = (root.join("repo"), root.join("data"));
        init_test_repo(&repo);
        fs::create_dir_all(&dir).unwrap();
        let store = SqliteStore::open(&dir.join("state.db")).unwrap();
        let (session, own) = (root.join("session"), root.join("own"));
        add_test_worktree(&repo, &session, "dingo/session");
        commit_test_file(&session, "session.txt", "session");
        add_test_worktree(&session, &own, "dingo/own");
        commit_test_file(&own, "own.txt", "own");
        for (id, folder, base) in [
            ("session", &session, "main"),
            ("own", &own, "dingo/session"),
        ] {
            let run = queueable_run(id, &repo, folder, &format!("dingo/{id}"), base);
            store.insert_run(&run).unwrap();
        }
        test_git(&repo, &["merge", "-q", "dingo/session"]);
        let broker = Arc::new(Mutex::new(Broker::new()));
        finish_merged_runs(&dir, &broker);
        let merged = execute_merge(&dir, &broker, "own", false);
        assert!(matches!(merged, ServerMessage::Merged { .. }), "{merged:?}");
        let offered = eligible_merge_runs(&store, &HashSet::new()).unwrap();
        let offered: Vec<_> = offered.iter().map(|run| run.id.as_str()).collect();
        assert_eq!(offered, ["session"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn merge_queue_keeps_dirty_worktree_with_zero_branch_commits() {
        let root = std::env::temp_dir().join(format!("dingo-mq-dirty-{}", uuid::Uuid::new_v4()));
        let repo = root.join("repo");
        init_test_repo(&repo);
        let wt = root.join("wt-dirty");
        add_test_worktree(&repo, &wt, "dingo/dirty");
        fs::write(wt.join("uncommitted.txt"), "work in progress\n").expect("write dirty file");

        let run = queueable_run("dirty-1", &repo, &wt, "dingo/dirty", "main");
        assert_eq!(merge_run_git_state(&run), MergeRunGitState::Eligible);

        let dir = root.join("data");
        fs::create_dir_all(&dir).expect("mkdir");
        let store = SqliteStore::open(&dir.join("state.db")).expect("store");
        store.insert_run(&run).expect("insert run");
        let broker = Arc::new(Mutex::new(Broker::new()));
        let candidates = collect_merge_candidates(&dir, &broker).expect("preview");
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].run_id, "dirty-1");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn merge_queue_reconciles_stale_records_and_merges_real_branch() {
        let root = std::env::temp_dir().join(format!("dingo-mq-run-{}", uuid::Uuid::new_v4()));
        let repo = root.join("repo");
        init_test_repo(&repo);

        let wt_real = root.join("wt-real");
        add_test_worktree(&repo, &wt_real, "dingo/real");
        commit_test_file(&wt_real, "merged.txt", "merged\n");

        let wt_empty = root.join("wt-empty");
        add_test_worktree(&repo, &wt_empty, "dingo/empty");

        test_git(&repo, &["branch", "dingo/deleted"]);
        test_git(&repo, &["branch", "-D", "dingo/deleted"]);
        let wt_deleted = root.join("wt-deleted");

        let gone_repo = root.join("gone-repo");
        init_test_repo(&gone_repo);
        let wt_gone = root.join("wt-gone");
        add_test_worktree(&gone_repo, &wt_gone, "dingo/gone");
        commit_test_file(&wt_gone, "gone.txt", "gone\n");
        fs::remove_dir_all(&gone_repo).expect("remove project root");

        let dir = root.join("data");
        fs::create_dir_all(&dir).expect("mkdir");
        let store = SqliteStore::open(&dir.join("state.db")).expect("store");
        for run in [
            queueable_run("real-1", &repo, &wt_real, "dingo/real", "main"),
            queueable_run("empty-1", &repo, &wt_empty, "dingo/empty", "main"),
            queueable_run("deleted-1", &repo, &wt_deleted, "dingo/deleted", "main"),
            queueable_run("gone-repo-1", &gone_repo, &wt_gone, "dingo/gone", "main"),
        ] {
            store.insert_run(&run).expect("insert run");
        }

        let broker = Arc::new(Mutex::new(Broker::new()));
        execute_merge_queue(&dir, &broker, false, Some(vec!["real-1".to_owned()]))
            .expect("merge queue should merge the real branch");

        assert_eq!(
            fs::read_to_string(repo.join("merged.txt")).expect("read merged file"),
            "merged\n"
        );
        assert!(
            !git_succeeds(
                &repo,
                &["show-ref", "--verify", "--quiet", "refs/heads/dingo/real"]
            ),
            "merged branch must be deleted"
        );

        let runs = store.list_runs(100).expect("list runs");
        let merged = runs
            .iter()
            .find(|r| r.id == "real-1")
            .expect("merged run record");
        assert_eq!(merged.status, RunStatus::Completed);
        assert!(merged.worktree_path.is_none());
        assert!(merged.branch_name.is_none());
        assert!(merged.base_branch.is_none());
        for stale_id in ["empty-1", "deleted-1", "gone-repo-1"] {
            let stale = runs
                .iter()
                .find(|r| r.id == stale_id)
                .unwrap_or_else(|| panic!("missing run {stale_id}"));
            assert!(
                stale.branch_name.is_none() && stale.worktree_path.is_none(),
                "stale record {stale_id} must be reconciled"
            );
            assert_eq!(stale.status, RunStatus::Completed, "{stale_id}");
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn merge_queue_verifies_inside_the_users_sandbox() {
        const ROOT: &str = "DINGO_TEST_MERGE_SANDBOX_ROOT";
        let Some(root) = std::env::var_os(ROOT).map(PathBuf::from) else {
            // The user's settings come from the home directory, so run again with one of our
            // own. Temporary directories stay writable in the sandbox; the build output is not.
            let exe = std::env::current_exe().expect("test binary path");
            let root = exe.with_file_name(format!("dingo-mq-sandbox-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(root.join(".dingo")).expect("create home");
            let status = std::process::Command::new(exe)
                .args([
                    "--exact",
                    "server::tests::merge_queue_verifies_inside_the_users_sandbox",
                ])
                .env("HOME", &root)
                .env(ROOT, &root)
                .status()
                .expect("run child test");
            let _ = fs::remove_dir_all(&root);
            assert!(status.success(), "child test failed: {status:?}");
            return;
        };

        let repo = root.join("repo");
        init_test_repo(&repo);
        let marker = root.join("verified");
        fs::create_dir_all(repo.join(".dingo")).expect("create .dingo");
        commit_test_file(
            &repo,
            ".dingo/config.toml",
            &format!("[verify]\ncommands = [\"touch '{}'\"]\n", marker.display()),
        );
        let worktree = root.join("worktree");
        add_test_worktree(&repo, &worktree, "dingo/work");
        commit_test_file(&worktree, "work.txt", "work\n");
        let data = root.join("data");
        fs::create_dir_all(&data).expect("create data dir");
        crate::trust::approve_project_file(&data, crate::trust::TrustKind::Config, &repo, None, 1)
            .expect("approve config");
        let store = SqliteStore::open(&data.join("state.db")).expect("store");
        store
            .insert_run(&queueable_run(
                "run-1",
                &repo,
                &worktree,
                "dingo/work",
                "main",
            ))
            .expect("insert run");
        let broker = Arc::new(Mutex::new(Broker::new()));

        let user_config = root.join(".dingo/config.toml");
        fs::write(&user_config, "[defaults]\nsandbox = \"read_only\"\n").expect("user config");
        let _ = execute_merge_queue(&data, &broker, false, None);
        assert!(!marker.exists(), "verification left the user's sandbox");
        assert!(!repo.join("work.txt").exists(), "unverified work merged");

        fs::remove_file(&user_config).expect("remove user config");
        execute_merge_queue(&data, &broker, false, None).expect("merge");
        assert!(marker.exists() && repo.join("work.txt").exists());
    }

    #[test]
    fn a_project_can_keep_alpha_from_working_itself() {
        let dir = std::env::temp_dir().join(format!("dingo-scope-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(dir.join(".dingo")).expect("create project");
        let store = SqliteStore::open(&dir.join("state.db")).expect("store");
        let mut run = queueable_run("scope-1", &dir, &dir, "dingo/scope", "main");
        run.role_name = "alpha".to_owned();
        store.insert_run(&run).expect("insert run");
        let delegate_only = || ApprovalScope::load(&dir, "scope-1").actor.delegate_only;

        assert!(!delegate_only());
        let config = "[defaults]\nalpha_solo = false\n";
        fs::write(dir.join(".dingo/config.toml"), config).expect("write config");
        assert!(delegate_only());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn quota_refresh_guard_resets_on_drop_and_panic() {
        let broker = Arc::new(Mutex::new(Broker::new()));

        broker.lock().unwrap().quota_refresh_in_flight = true;
        {
            let _guard = QuotaRefreshGuard::new(Arc::clone(&broker));
        }
        assert!(
            !broker.lock().unwrap().quota_refresh_in_flight,
            "guard drop must clear the in-flight flag"
        );

        broker.lock().unwrap().quota_refresh_in_flight = true;
        let panic_broker = Arc::clone(&broker);
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _guard = QuotaRefreshGuard::new(panic_broker);
            panic!("simulated refresh panic");
        }));
        assert!(res.is_err());
        assert!(
            !broker.lock().unwrap().quota_refresh_in_flight,
            "guard drop during unwind must clear the in-flight flag"
        );
    }

    #[test]
    fn goal_and_workflow_cancel_flags_wire_into_execute_cancel() {
        let dir = std::env::temp_dir().join(format!("dingo-cancel-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("mkdir");
        let broker = Arc::new(Mutex::new(Broker::new()));

        // Cancelling by parent run id must cancel the whole goal loop.
        let goal_flag = Arc::new(AtomicBool::new(false));
        let goal_guard = ActiveGroupGuard::new(
            Arc::clone(&broker),
            GroupCancelKind::Goal,
            vec!["parent-goal".to_owned(), "op-goal".to_owned()],
            Arc::clone(&goal_flag),
        );
        assert!(broker
            .lock()
            .unwrap()
            .active_goals
            .contains_key("parent-goal"));
        execute_cancel(&dir, &broker, "parent-goal").expect("cancel goal by parent id");
        assert!(goal_flag.load(Ordering::Relaxed));
        drop(goal_guard);
        assert!(broker.lock().unwrap().active_goals.is_empty());

        // An active iteration run shares the goal flag, so cancelling the
        // iteration cancels the entire goal loop too.
        let iter_goal_flag = Arc::new(AtomicBool::new(false));
        let iter_guard = ActiveGroupGuard::new(
            Arc::clone(&broker),
            GroupCancelKind::Goal,
            vec!["parent-goal-2".to_owned(), "op-goal-2".to_owned()],
            Arc::clone(&iter_goal_flag),
        );
        broker
            .lock()
            .unwrap()
            .active_cancels
            .insert("iter-run".to_owned(), Arc::clone(&iter_goal_flag));
        execute_cancel(&dir, &broker, "iter-run").expect("cancel goal by iteration run id");
        assert!(iter_goal_flag.load(Ordering::Relaxed));
        broker.lock().unwrap().active_cancels.remove("iter-run");
        drop(iter_guard);

        // Workflow cancel flags are wired the same way, keyed by op id.
        let wf_flag = Arc::new(AtomicBool::new(false));
        let wf_guard = ActiveGroupGuard::new(
            Arc::clone(&broker),
            GroupCancelKind::Workflow,
            vec!["op-wf".to_owned()],
            Arc::clone(&wf_flag),
        );
        execute_cancel(&dir, &broker, "op-wf").expect("cancel workflow by op id");
        assert!(wf_flag.load(Ordering::Relaxed));
        drop(wf_guard);
        assert!(broker.lock().unwrap().active_workflows.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    /// A daemon with a lead, its subagent, one below that, and the session of somebody else.
    /// Every subagent ends the way a real one does when its flag is set.
    struct Pack {
        dir: PathBuf,
        store: SqliteStore,
        flags: HashMap<&'static str, Arc<AtomicBool>>,
        _tools: crate::session_tools::Registration,
    }

    impl Pack {
        fn new() -> Self {
            let short = Uuid::new_v4().to_string()[..8].to_owned();
            let dir = std::env::temp_dir().join(format!("dg-pack-{short}"));
            fs::create_dir_all(&dir).expect("mkdir");
            let store = SqliteStore::open(&dir.join("state.db")).expect("store");
            let broker = Arc::new(Mutex::new(Broker::new()));
            let mut flags = HashMap::new();
            for (id, parent) in [
                ("lead", None),
                ("child", Some("lead")),
                ("below", Some("child")),
                ("stranger", None),
                ("foreign", Some("stranger")),
            ] {
                let mut run = sample_run(id, &dir);
                run.parent_run_id = parent.map(str::to_owned);
                run.status = RunStatus::Running;
                store.insert_run(&run).expect("insert run");
                let flag = Arc::new(AtomicBool::new(false));
                let mut b = broker.lock().unwrap();
                b.active_runs.insert(id.to_owned());
                b.active_cancels.insert(id.to_owned(), Arc::clone(&flag));
                drop(b);
                let (ends, data) = (Arc::clone(&flag), dir.clone());
                thread::spawn(move || {
                    while !ends.load(Ordering::Relaxed) && data.exists() {
                        thread::sleep(Duration::from_millis(5));
                    }
                    let Ok(store) = SqliteStore::open(&data.join("state.db")) else {
                        return;
                    };
                    let _ = store.update_run_status(id, RunStatus::Cancelled, None, None);
                    let _ = crate::parent_notify::notify_parent_for_run(&store, &data, id);
                });
                flags.insert(id, flag);
            }
            let listener = LocalListener::bind(socket_path(&dir)).expect("bind");
            let data = dir.clone();
            thread::spawn(move || {
                while let Ok(stream) = listener.accept() {
                    let writer = spawn_client_writer(stream.try_clone().expect("clone"));
                    handle_client(stream, writer, &data, &broker);
                }
            });
            let ctx = crate::tools::ToolRunContext {
                run_id: "lead".to_owned(),
                data_dir: dir.clone(),
                project_root: dir.clone(),
                read_only: false,
                max_tool_calls: 0,
                cancel_flag: None,
                permission_policy: Default::default(),
                approval_handler: Some(Arc::new(|_| false)),
                actor: ActorContext::alpha(),
            };
            let tools = crate::session_tools::register(&ctx, &dir).expect("session tools");
            Self {
                dir,
                store,
                flags,
                _tools: tools,
            }
        }

        fn call(&self, tool: &str, input: serde_json::Value) -> Result<String, String> {
            crate::session_tools::call(&self._tools.0, tool, &input, &Default::default())
        }

        fn stopped(&self, id: &str) -> bool {
            self.flags[id].load(Ordering::Relaxed)
        }

        fn inbox(&self, id: &str) -> Vec<crate::inbox::InboxMessage> {
            crate::inbox::load_inbox(&self.dir, id).unwrap().messages
        }
    }

    impl Drop for Pack {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn a_lead_writes_to_its_own_working_subagents_only() {
        let pack = Pack::new();
        let write = |id: &str| {
            let input = serde_json::json!({ "run_id": id, "message": "Leave the tests alone." });
            pack.call("message_subagent", input)
        };
        for id in ["child", "below"] {
            write(id).unwrap_or_else(|err| panic!("{id}: {err}"));
            let heard = crate::inbox::take_from_user(&pack.dir, id);
            assert_eq!(heard.len(), 1, "{id} hears it while it works");
            assert!(heard[0].body.contains("Leave the tests alone."));
            assert!(
                heard[0].wake_on_restart,
                "it is not lost at the end of the turn"
            );
        }
        for id in ["foreign", "stranger", "lead", "nobody"] {
            let err = write(id).expect_err(id);
            assert!(
                err.contains("not a subagent of this session"),
                "{id}: {err}"
            );
            assert!(pack.inbox(id).is_empty(), "{id}");
        }

        pack.store
            .update_run_status("child", RunStatus::Completed, Some("done"), None)
            .unwrap();
        let err = write("child").expect_err("it has ended");
        assert!(err.contains("completed"), "{err}");
        assert!(pack.inbox("child").is_empty());
    }

    #[test]
    fn a_lead_stops_its_own_subagents_only_and_hears_of_it_once() {
        let pack = Pack::new();
        let stop = |id: &str| pack.call("stop_subagent", serde_json::json!({ "run_id": id }));
        for id in ["foreign", "stranger", "lead", "nobody"] {
            let err = stop(id).expect_err(id);
            assert!(
                err.contains("not a subagent of this session"),
                "{id}: {err}"
            );
        }
        for id in ["foreign", "stranger", "lead"] {
            assert!(!pack.stopped(id), "{id}");
        }

        // The run between hears that its own subagent is gone, since nobody else tells it.
        let answer = stop("below").expect("stop one further down");
        assert!(answer.contains("cancelled"), "{answer}");
        let deadline = Instant::now() + Duration::from_secs(5);
        while pack.inbox("child").is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(pack.inbox("child").len(), 1);

        assert!(!pack.stopped("child"));
        let answer = stop("child").expect("stop");
        assert!(pack.stopped("child"));
        let end = pack.store.get_run("child").unwrap().unwrap().end.unwrap();
        assert_eq!(end.stopped_by, StoppedBy::Alpha);
        assert!(answer.contains("cancelled"), "{answer}");
        // Its own end may come after the answer.
        thread::sleep(Duration::from_millis(100));
        crate::parent_notify::notify_parent_for_run(&pack.store, &pack.dir, "child").unwrap();
        assert!(pack.inbox("lead").is_empty(), "{:?}", pack.inbox("lead"));

        let again = stop("child").expect("one that has ended");
        assert!(again.contains("cancelled"), "{again}");
    }

    /// The answers of an API model that says these one after the other.
    #[cfg(unix)]
    fn says(texts: &[&str]) -> (String, thread::JoinHandle<Vec<String>>) {
        let answer = |text: &&str| {
            let message = serde_json::json!({ "message": { "content": text } });
            (200, serde_json::json!({ "choices": [message] }).to_string())
        };
        crate::native::tests::server(texts.iter().map(answer).collect())
    }

    #[cfg(unix)]
    #[test]
    fn a_workflow_of_alpha_runs_with_the_models_of_its_steps_and_reports_once() {
        let name =
            "server::tests::a_workflow_of_alpha_runs_with_the_models_of_its_steps_and_reports_once";
        let Some(_home) = crate::test_home::enter(name) else {
            return;
        };
        let pack = Pack::new();
        let (address, asked) = says(&["first idea", "the verdict", "first again", "last word"]);
        let endpoint = |id: &str, model: &str| {
            let endpoint = crate::store::endpoints::Endpoint {
                id: id.to_owned(),
                base_url: format!("{address}/v1"),
                model: model.to_owned(),
            };
            pack.store.save_endpoint(&endpoint).expect("endpoint");
            endpoint.route()
        };
        let of_step = endpoint("one", "step-model");
        let scout = RoleModelConfig {
            provider: Some(ProviderId::OPENAI),
            model: Some(endpoint("two", "role-model")),
            effort: None,
        };
        save_persisted_role_overrides(&pack.dir, &HashMap::from([("scout".to_owned(), scout)]))
            .expect("routing");
        let folder = pack.dir.join(".dingo/workflows");
        fs::create_dir_all(&folder).expect("mkdir");
        let file = format!(
            r#"
            name = "duo"
            description = "An idea and a verdict"
            [[steps]]
            id = "idea"
            role = "scout"
            prompt_template = "{{task}}"
            model = "{of_step}"
            [[steps]]
            id = "verdict"
            role = "scout"
            prompt_template = "{{prev_outputs}}"
            depends_on = ["idea"]
            "#
        );
        fs::write(folder.join("duo.toml"), file).expect("workflow");

        let start = || -> serde_json::Value {
            let input = serde_json::json!({ "name": "duo", "task": "Rank them" });
            let answer = pack.call("run_workflow", input).expect("start");
            serde_json::from_str(&answer).expect("JSON")
        };
        let started = start();
        assert_eq!(started["steps"][0]["model"], of_step.as_str());
        assert!(started["next"].as_str().unwrap().contains("wait_subagent"));
        let id = started["workflow_run_id"].clone();
        let input = serde_json::json!({ "run_id": id, "timeout_secs": 30 });
        let ended = pack.call("wait_subagent", input).expect("wait");
        assert!(
            ended.contains("completed") && ended.contains("the verdict"),
            "{ended}"
        );
        thread::sleep(Duration::from_millis(200));
        assert!(
            !pack
                .inbox("lead")
                .iter()
                .any(|message| message.wake_on_restart),
            "a result that was waited for starts no other turn: {:?}",
            pack.inbox("lead")
        );

        let id = start()["workflow_run_id"].as_str().unwrap().to_owned();
        let deadline = Instant::now() + Duration::from_secs(30);
        let has_ended = |message: &crate::inbox::InboxMessage| message.id.ends_with(&id);
        while !pack.inbox("lead").iter().any(has_ended) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        let told = pack.inbox("lead");
        assert_eq!(told.len(), 1, "one notice, not one per step: {told:?}");
        assert!(told[0].body.contains("last word"), "{}", told[0].body);

        let models: Vec<_> = asked
            .join()
            .unwrap()
            .iter()
            .map(|request| {
                let body = request.split_once("\r\n\r\n").unwrap().1;
                let body: serde_json::Value = serde_json::from_str(body).unwrap();
                body["model"].as_str().unwrap().to_owned()
            })
            .collect();
        assert_eq!(
            models,
            ["step-model", "role-model", "step-model", "role-model"]
        );
        // A step that has ended is not woken by the next one, which would ask the model again.
        thread::sleep(Duration::from_millis(300));
        let runs = pack.store.list_runs(100).expect("runs");
        for step in runs.iter().filter(|run| run.role_name == "scout") {
            assert_eq!(step.status, RunStatus::Completed, "{step:?}");
            assert!(pack.inbox(&step.id).is_empty(), "{}", step.id);
        }
    }

    /// A project under `home` with an approved every-minute job, and its data directory
    /// holding one finished run.
    #[cfg(unix)]
    fn project_with_job(home: &Path) -> (PathBuf, PathBuf, SqliteStore) {
        let (repo, data) = (home.join("repo"), home.join("data"));
        init_test_repo(&repo);
        fs::create_dir_all(repo.join(".dingo/workflows")).expect("create .dingo");
        fs::write(
            repo.join(".dingo/schedules.toml"),
            "[[job]]\nname = \"tick\"\ncron = \"* * * * *\"\nprompt = \"scheduled\"\nprovider = \"opencode\"\n",
        )
        .expect("write schedules");
        fs::write(
            repo.join(".dingo/workflows/solo.toml"),
            "name = \"solo\"\ndescription = \"\"\n[[steps]]\nid = \"only\"\nrole = \"hunter\"\nprovider = \"opencode\"\nprompt_template = \"{task}\"\n",
        )
        .expect("write workflow");
        fs::create_dir_all(&data).expect("create data dir");
        crate::trust::approve_project_file(
            &data,
            crate::trust::TrustKind::Schedules,
            &repo,
            None,
            1,
        )
        .expect("approve schedules");
        let store = SqliteStore::open(&data.join("state.db")).expect("store");
        let mut run = sample_run("parent", &repo);
        run.provider = ProviderId::OPENCODE;
        run.worktree_path = None;
        run.branch_name = None;
        store.insert_run(&run).expect("insert run");
        (repo, data, store)
    }

    #[cfg(unix)]
    #[test]
    fn a_broken_user_setting_refuses_follow_ups_goals_and_workflows() {
        let name = "server::tests::a_broken_user_setting_refuses_follow_ups_goals_and_workflows";
        let Some(home) = crate::test_home::enter(name) else {
            return;
        };
        let (repo, data, _store) = project_with_job(&home);
        let broker = Arc::new(Mutex::new(Broker::new()));
        let start_all = || {
            let verify = Some("true".to_owned());
            let opencode = Some(ProviderId::OPENCODE);
            let (goal, solo) = ("g".to_owned(), Some("solo".to_owned()));
            [
                spawn_follow_run(&data, &broker, "parent", "more".into(), true).map(drop),
                spawn_goal_run(
                    &data,
                    &broker,
                    repo.clone(),
                    goal,
                    verify,
                    false,
                    Some(1),
                    None,
                    opencode,
                    None,
                ),
                spawn_workflow_run(
                    &data,
                    &broker,
                    repo.clone(),
                    solo,
                    "t".to_owned(),
                    None,
                    &[],
                ),
            ]
        };
        let settings = home.join(".dingo/permissions.toml");
        fs::write(&settings, "mode = \"aks\"\n").expect("break settings");
        for result in start_all() {
            let err = result.expect_err("started without the user's rules");
            assert!(err.contains("permissions.toml"), "{err}");
        }
        assert!(!home.join("opencode.log").exists(), "a provider started");
        fs::remove_file(&settings).expect("fix settings");
        for result in start_all() {
            result.expect("starts once the settings work");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_refused_scheduled_job_starts_once_when_the_settings_work_again() {
        let name =
            "server::tests::a_refused_scheduled_job_starts_once_when_the_settings_work_again";
        let Some(home) = crate::test_home::enter(name) else {
            return;
        };
        let (_repo, data, store) = project_with_job(&home);
        let broker = Arc::new(Mutex::new(Broker::new()));
        let minute = 1_800_000_000;
        crate::schedule::write_last_check(&data, minute - 30).expect("checkpoint");
        let settings = home.join(".dingo/permissions.toml");
        fs::write(&settings, "mode = \"aks\"\n").expect("break settings");
        for tick in 0..4 {
            assert_eq!(run_scheduler_tick(&data, &broker, minute + tick), 0);
        }
        fs::remove_file(&settings).expect("fix settings");
        assert_eq!(
            run_scheduler_tick(&data, &broker, minute + 10),
            1,
            "the refused job was lost"
        );
        assert_eq!(run_scheduler_tick(&data, &broker, minute + 20), 0);
        let started = store.list_runs(10).expect("runs");
        let started = started.iter().filter(|run| run.prompt == "scheduled");
        assert_eq!(started.count(), 1);
    }

    /// Makes the job of [`project_with_job`] use a role with its own worktree, in a repo where
    /// git cannot check one out, as when `git-lfs` is missing.
    #[cfg(unix)]
    fn break_worktrees_of_job(repo: &Path, data: &Path) {
        let schedule = repo.join(".dingo/schedules.toml");
        let jobs = fs::read_to_string(&schedule).expect("read schedules");
        fs::write(&schedule, format!("{jobs}role = \"hunter\"\n")).expect("write schedules");
        let kind = crate::trust::TrustKind::Schedules;
        crate::trust::approve_project_file(data, kind, repo, None, 1).expect("approve schedules");
        fs::write(repo.join(".gitattributes"), "*.txt filter=broken\n").expect("write attributes");
        fs::write(repo.join("big.txt"), "big\n").expect("write file");
        for args in [
            &["config", "filter.broken.clean", "cat"][..],
            &["config", "filter.broken.smudge", "exit 1"],
            &["config", "filter.broken.required", "true"],
            &["add", "-A"],
            &["commit", "-qm", "filter"],
        ] {
            let done = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@local"])
                .args(args)
                .current_dir(repo)
                .status();
            assert!(done.expect("git").success(), "git {args:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_scheduled_job_whose_run_failed_waits_for_its_next_due_time() {
        let name = "server::tests::a_scheduled_job_whose_run_failed_waits_for_its_next_due_time";
        let Some(home) = crate::test_home::enter(name) else {
            return;
        };
        let (repo, data, store) = project_with_job(&home);
        break_worktrees_of_job(&repo, &data);
        let broker = Arc::new(Mutex::new(Broker::new()));
        let minute = 1_800_000_000;
        crate::schedule::write_last_check(&data, minute - 30).expect("checkpoint");
        let failed_runs = || {
            let runs = store.list_runs(100).expect("runs");
            let scheduled: Vec<_> = runs.iter().filter(|r| r.prompt == "scheduled").collect();
            assert!(scheduled.iter().all(|r| r.status == RunStatus::Failed));
            scheduled.len()
        };
        for tick in [0, 10, 20, 30] {
            assert_eq!(run_scheduler_tick(&data, &broker, minute + tick), 0);
        }
        assert_eq!(failed_runs(), 1, "one failed run for one due time");
        let on_record = crate::schedule::refused_jobs(&data);
        assert_eq!(on_record.len(), 1, "{on_record:?}");
        assert!(!on_record[0].retry, "{on_record:?}");

        run_scheduler_tick(&data, &broker, minute + 60);
        assert_eq!(failed_runs(), 2, "the job is due again");
        assert_eq!(crate::schedule::refused_jobs(&data).len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_busy_project_does_not_hide_the_schedule_of_another() {
        let name = "server::tests::a_busy_project_does_not_hide_the_schedule_of_another";
        let Some(home) = crate::test_home::enter(name) else {
            return;
        };
        let (_repo, data, store) = project_with_job(&home);
        for n in 0..250 {
            let mut run = sample_run(&format!("busy-{n}"), &home.join("busy"));
            run.created_at_ms += 1_000 + n;
            store.insert_run(&run).expect("insert run");
        }
        let broker = Arc::new(Mutex::new(Broker::new()));
        let minute = 1_800_000_000;
        crate::schedule::write_last_check(&data, minute - 30).expect("checkpoint");
        assert_eq!(run_scheduler_tick(&data, &broker, minute), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_parent_that_cannot_be_woken_says_so_once_and_keeps_the_notice() {
        let name = "server::tests::a_parent_that_cannot_be_woken_says_so_once_and_keeps_the_notice";
        let Some(home) = crate::test_home::enter(name) else {
            return;
        };
        let (repo, data, store) = project_with_job(&home);
        let mut child = sample_run("child", &repo);
        child.parent_run_id = Some("parent".to_owned());
        store.insert_run(&child).expect("insert child");
        crate::parent_notify::notify_parent_of_child_terminal(&store, &data, &child)
            .expect("notify")
            .expect("notice enqueued");
        fs::write(home.join(".dingo/permissions.toml"), "mode = \"aks\"\n").expect("settings");
        let broker = Arc::new(Mutex::new(Broker::new()));
        for _ in 0..2 {
            wake_after_run_finished(&data, &broker, "child", Some("parent"), false);
        }
        let events = store.list_events("parent").expect("events");
        let warnings: Vec<_> = events
            .iter()
            .filter(|event| event.role == "system")
            .filter_map(|event| match &event.event {
                AgentEvent::TextDelta { text } => text.strip_prefix("[warning] "),
                _ => None,
            })
            .collect();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("permissions.toml"), "{warnings:?}");
        let inbox = crate::inbox::load_inbox(&data, "parent").expect("inbox");
        assert_eq!(
            inbox.messages.len(),
            1,
            "the notice waits for the next turn"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_call_refused_over_broken_settings_does_not_blame_the_user() {
        let name = "server::tests::a_call_refused_over_broken_settings_does_not_blame_the_user";
        let Some(home) = crate::test_home::enter(name) else {
            return;
        };
        let (repo, data, _store) = project_with_job(&home);
        let broker = Arc::new(Mutex::new(Broker::new()));
        let handler = make_approval_handler(data.clone(), broker, Arc::default());
        let _run = crate::tools::enter_run_context(crate::tools::ToolRunContext {
            run_id: "parent".to_owned(),
            data_dir: data,
            project_root: repo.clone(),
            read_only: false,
            max_tool_calls: 10,
            cancel_flag: None,
            permission_policy: crate::permissions::PermissionPolicy {
                mode: crate::permissions::PermissionMode::Ask,
                ..Default::default()
            },
            approval_handler: Some(handler),
            actor: ActorContext::user(),
        });
        fs::write(home.join(".dingo/permissions.toml"), "mode = \"aks\"\n").expect("settings");
        let input = serde_json::json!({ "path": "new.txt", "content": "x" });
        let out = crate::tools::execute_tool(&repo, "write", &input);
        assert!(out.is_error && !repo.join("new.txt").exists());
        assert!(!out.output.contains("by user"), "{}", out.output);
        assert!(out.output.contains("permissions.toml"), "{}", out.output);
    }

    #[test]
    fn idle_learning_waits_while_the_daemon_is_busy() {
        let dir = std::env::temp_dir().join(format!("dingo-idle-learn-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("mkdir");
        let broker = Arc::new(Mutex::new(Broker::new()));

        broker.lock().unwrap().active_runs.insert("run".to_owned());
        assert!(spawn_idle_learning(&dir, &broker, 0).is_none());

        broker.lock().unwrap().active_runs.clear();
        spawn_idle_learning(&dir, &broker, 0)
            .expect("an idle daemon starts a scan")
            .join()
            .expect("scan thread");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn idle_learning_skips_missing_folders_and_bot_workspaces() {
        let dir = std::env::temp_dir().join(format!("dingo-idle-roots-{}", Uuid::new_v4()));
        let data_dir = dir.join("data");
        let project = dir.join("project");
        let bot = data_dir.join("bots").join("scout").join("workspace");
        for root in [&project, &bot] {
            fs::create_dir_all(root).expect("mkdir");
        }
        let store = SqliteStore::open(&data_dir.join("state.db")).expect("store");
        for (id, root) in [
            ("a", project.as_path()),
            ("b", project.as_path()),
            ("c", bot.as_path()),
            ("d", dir.join("gone").as_path()),
        ] {
            store.insert_run(&sample_run(id, root)).expect("insert");
        }
        assert_eq!(discover_learning_projects(&data_dir, &store), vec![project]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "macos")]
    mod private_project_permission {
        use super::*;
        use crate::private_run::tests::{Desk, REAL};
        use crate::store::profiles::{Binding, BotChange, Profile, Revision};

        fn restricted_alpha(projects: Vec<PathBuf>, archived: bool) -> Revision {
            Revision {
                id: 1,
                bot_id: "alpha".into(),
                version: 1,
                author: "user".into(),
                status: "active".into(),
                profile: Profile {
                    name: "Alpha".into(),
                    role: "alpha".into(),
                    avatar: String::new(),
                    color: String::new(),
                    instructions: String::new(),
                    soul: String::new(),
                    skills: Vec::new(),
                    routing: Default::default(),
                    ask: false,
                    read_only: false,
                    projects: projects
                        .into_iter()
                        .map(|root| Binding {
                            root,
                            instructions: String::new(),
                            skills: Vec::new(),
                        })
                        .collect(),
                    archived,
                },
                created_at_ms: 0,
            }
        }

        fn save_restricted_alpha(store: &SqliteStore, roots: &[PathBuf]) {
            let revision = store.bot_snapshot("alpha", None).unwrap();
            let mut profile = revision.profile;
            profile.projects = roots
                .iter()
                .cloned()
                .map(|root| Binding {
                    root,
                    instructions: String::new(),
                    skills: Vec::new(),
                })
                .collect();
            store
                .change_bot(
                    &ActorContext::user(),
                    BotChange::Save {
                        id: "alpha".into(),
                        base: Some(revision.id),
                        profile: Box::new(profile),
                    },
                )
                .unwrap();
        }

        fn alpha_run(id: &str, root: &Path, trigger: &str) -> RunRecord {
            let mut run = sample_run(id, root);
            run.role_name = "alpha".into();
            run.bot_id = Some("alpha".into());
            run.trigger = Some(trigger.into());
            run
        }

        #[test]
        fn restricted_alpha_checks_the_real_folder_of_a_private_workspace() {
            let desk = Desk::new();
            let data = desk.path("home/data");
            let work = desk.work();
            let real = desk.path(REAL);
            let other = desk.path("project");

            let allowed = restricted_alpha(vec![real.clone()], false);
            allowed
                .check_workspace(Some(&data), &work, false)
                .expect("allowed real folder");
            allowed
                .check_workspace(Some(&data), &work, true)
                .expect("allowed real folder with a bot chat trigger");
            allowed
                .check_project(&work)
                .expect("allowed real folder without explicit data dir");

            let copy_allowed = restricted_alpha(vec![work.clone()], false);
            let err = copy_allowed
                .check_workspace(Some(&data), &work, false)
                .expect_err("the masked copy must not be the allowed folder");
            assert!(
                err.to_string().ends_with("project not enabled for bot"),
                "{err}"
            );
            assert!(copy_allowed
                .check_workspace(Some(&data), &work, true)
                .is_err());
            assert!(copy_allowed.check_project(&work).is_err());

            let denied = restricted_alpha(vec![other.clone()], false);
            let err = denied
                .check_workspace(Some(&data), &work, false)
                .expect_err("another project is not allowed");
            assert!(!err.to_string().contains(REAL), "{err}");
            assert!(denied.check_workspace(Some(&data), &work, true).is_err());
            assert!(denied.check_project(&work).is_err());
        }

        #[test]
        fn restricted_alpha_keeps_normal_sessions_and_refuses_invalid_records() {
            let desk = Desk::new();
            let data = desk.path("home/data");
            let work = desk.work();
            let real = desk.path(REAL);
            let project = desk.path("project");

            let allowed = restricted_alpha(vec![real.clone()], false);
            allowed
                .check_workspace(Some(&data), &real, false)
                .expect("normal allowed project");
            assert!(allowed
                .check_workspace(Some(&data), &project, false)
                .is_err());

            let chat = data.join("bots/alpha/workspace");
            fs::create_dir_all(&chat).unwrap();
            allowed
                .check_workspace(Some(&data), &chat, true)
                .expect("normal bot chat workspace keeps its existing allowance");
            assert!(allowed.check_workspace(Some(&data), &chat, false).is_err());

            let record = data.join("private-vault/sessions/s1.json");
            fs::write(&record, "{").unwrap();
            for allow_chat in [false, true] {
                let err = allowed
                    .check_workspace(Some(&data), &work, allow_chat)
                    .expect_err("a damaged record cannot pass");
                let msg = err.to_string();
                assert!(!msg.contains(REAL), "{msg}");
                assert!(!msg.contains(&real.display().to_string()), "{msg}");
                assert!(!msg.contains(&work.display().to_string()), "{msg}");
            }
            assert!(allowed.check_project(&work).is_err());

            fs::remove_file(&record).unwrap();
            assert!(allowed.check_workspace(Some(&data), &work, false).is_err());
            assert!(allowed.check_workspace(Some(&data), &work, true).is_err());
            assert!(allowed.check_project(&work).is_err());
        }

        #[test]
        fn identity_and_follow_up_checks_use_the_private_real_folder() {
            let desk = Desk::new();
            let work = desk.work();
            let real = desk.path(REAL);
            let project = desk.path("project");

            save_restricted_alpha(&desk.store, std::slice::from_ref(&real));
            let mut allowed = alpha_run("private-allowed", &work, "user");
            desk.store
                .pin_identity(&mut allowed)
                .expect("allowed private run");
            desk.store.insert_run(&allowed).unwrap();
            desk.store
                .begin_bot_turn(&mut allowed, true)
                .expect("allowed private turn");

            let mut allowed_chat = alpha_run("private-chat-allowed", &work, "bot_chat");
            desk.store
                .pin_identity(&mut allowed_chat)
                .expect("allowed private bot chat still checks its real folder");

            save_restricted_alpha(&desk.store, &[project]);
            let mut denied = alpha_run("private-denied", &work, "user");
            let err = desk.store.pin_identity(&mut denied).unwrap_err();
            assert!(!err.to_string().contains(REAL), "{err}");
            let mut denied_chat = alpha_run("private-chat-denied", &work, "bot_chat");
            assert!(desk.store.pin_identity(&mut denied_chat).is_err());
            let mut denied_turn = alpha_run("private-turn-denied", &work, "user");
            denied_turn.bot_revision_id = Some(allowed.bot_revision_id.unwrap());
            assert!(desk.store.begin_bot_turn(&mut denied_turn, false).is_err());

            let archived = restricted_alpha(vec![real], true);
            assert!(archived
                .check_workspace(Some(&desk.path("home/data")), &work, true)
                .is_err());
        }
    }
}
