//! Orchestration run lifecycle state machine and execution engine.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use regex::Regex;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::actor::{ActorContext, Capability};
use crate::adapter::{
    adapter_for_with_timeouts, AdapterError, AdapterRequest, AgentEvent, CliAdapter, ProviderId,
};
use crate::build_dirs::BuildDirs;
use crate::commit_message::{
    ask_for_commit_title, build_commit_message, parse_commit_title,
    without_answers as without_commit_answers,
};
use crate::config::{
    clamp_auto_compact_threshold_pct, discover_roles, format_roles_catalog, load_project_context,
    resolve_context_window_for_model, resolve_provider_default_model, ProjectConfig,
    RoleModelConfig, VerifyConfig,
};
use crate::conflicts::WriteConflictRegistry;
use crate::hooks::{load_for_run, run_hooks_in_worktree, HookEvent, HooksConfig};
use crate::mcp::{discover_runnable_mcp_servers_with, format_mcp_catalog};
use crate::permissions::{ApprovalCallback, ApprovalRequest, EffectClass, PermissionPolicy};
use crate::private_chat::UserText;
use crate::private_run::{check_switch, is_private_run, Place, Start};
use crate::process::{run_command_capture, RunCommandOptions};
use crate::quota::{collect_quota_snapshot, is_provider_exhausted, QuotaSnapshot};
use crate::rewind::{TurnRecorder, Writes};
use crate::skills::{
    discover_skills, format_prioritized_skills_prompt, load_project_skill_preferences,
};
use crate::stacked::Stacked;
use crate::store::{decided, now_ms, RunRecord, SqliteStore, StoreError, StoredEvent};
use crate::tools::{enter_run_context, ToolRunContext};
use crate::turn_context::{Heard, Listener, TurnContext};
use crate::workflows::{discover_workflows, format_workflows_catalog};
use crate::workspace::{
    create_worktree, detect_git_repo, diff_worktree_branch, find_git_repo, merge_worktree_branch,
    recent_commit_titles, reconstruct_worktree_handle, run_git, run_git_with_identity,
    run_verification_commands_with_options_in_project, stage_changes, start_from_worktree,
    uncommitted_file_count, GitRepoInfo, MergePolicy, NoRepo, VerificationResult, WorkspaceError,
    WorktreeHandle,
};
use crate::worktree_setup::{
    copy_included_files, run_setup_command, setup_not_approved, NotInCopy,
};

const MAX_REVIEW_DIFF_BYTES: usize = 24 * 1024;
const MAX_REVIEW_PROVIDER_OUTPUT_BYTES: usize = 4 * 1024;
const MAX_COMPACT_BYTES: usize = 3 * 1024;

/// Default staleness threshold (milliseconds) before a stuck direct CLI run is recovered as failed.
pub const DEFAULT_STALE_HEARTBEAT_MS: i64 = 60_000;
const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);

const DEFAULT_ADAPTER_MAX_RETRIES: u32 = 2;
#[cfg(not(test))]
const DEFAULT_BACKOFF_BASE_MS: u64 = 1_000;
#[cfg(test)]
const DEFAULT_BACKOFF_BASE_MS: u64 = 5;
#[cfg(not(test))]
const DEFAULT_BACKOFF_CAP_MS: u64 = 30_000;
#[cfg(test)]
const DEFAULT_BACKOFF_CAP_MS: u64 = 50;

fn default_provider_role() -> String {
    "hunter".to_owned()
}

/// Lifecycle state for a single orchestration run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Queued,
    Running,
    Verifying,
    Reviewing,
    /// The turn broke off, and Dingo starts the next one by itself when its time comes.
    Waiting,
    ReadyForMerge,
    Completed,
    Failed,
    Cancelled,
}

impl RunStatus {
    /// Returns the canonical snake_case representation for persistence.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Verifying => "verifying",
            Self::Reviewing => "reviewing",
            Self::Waiting => "waiting",
            Self::ReadyForMerge => "ready_for_merge",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    /// Returns `true` when transitioning from `self` to `next` is valid.
    pub const fn can_transition_to(self, next: Self) -> bool {
        matches!(
            (self, next),
            (Self::Queued, Self::Running | Self::Failed | Self::Cancelled)
                | (
                    Self::Running,
                    Self::Verifying | Self::Waiting | Self::Failed | Self::Cancelled
                )
                | (Self::Failed, Self::Waiting)
                | (
                    Self::Verifying,
                    Self::Reviewing
                        | Self::ReadyForMerge
                        | Self::Completed
                        | Self::Running
                        | Self::Failed
                        | Self::Cancelled,
                )
                | (
                    Self::Reviewing,
                    Self::ReadyForMerge
                        | Self::Completed
                        | Self::Running
                        | Self::Failed
                        | Self::Cancelled,
                )
                | (
                    Self::Waiting,
                    Self::Running | Self::Failed | Self::Cancelled,
                )
                | (
                    Self::ReadyForMerge,
                    Self::Running | Self::Completed | Self::Failed | Self::Cancelled,
                )
                | (
                    Self::Completed | Self::Failed | Self::Cancelled,
                    Self::Running,
                )
        )
    }

    /// Validates and performs a lifecycle transition, returning the new status.
    ///
    /// Same-state transitions are rejected; callers that want idempotence must check first.
    pub const fn transition_to(self, next: Self) -> Result<Self, InvalidRunTransition> {
        if self.can_transition_to(next) {
            Ok(next)
        } else {
            Err(InvalidRunTransition {
                from: self,
                to: next,
            })
        }
    }

    /// Whether the run still works on its task or goes on with it later, so that its session and
    /// its folder have to stay.
    pub const fn is_unfinished(self) -> bool {
        match self {
            Self::Queued | Self::Running | Self::Verifying | Self::Reviewing | Self::Waiting => {
                true
            }
            Self::ReadyForMerge | Self::Completed | Self::Failed | Self::Cancelled => false,
        }
    }

    /// Returns `true` if the run has reached a terminal state.
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

/// Error returned when a [`RunStatus`] transition is not allowed by the lifecycle.
#[derive(Debug, Clone, Copy, Error, PartialEq, Eq)]
#[error("invalid run status transition from {from:?} to {to:?}")]
pub struct InvalidRunTransition {
    pub from: RunStatus,
    pub to: RunStatus,
}

/// Error returned when parsing an unknown [`RunStatus`] string.
#[derive(Debug, Error, PartialEq, Eq)]
#[error("invalid run status '{0}'")]
pub struct ParseRunStatusError(String);

impl FromStr for RunStatus {
    type Err = ParseRunStatusError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "queued" => Ok(Self::Queued),
            "running" => Ok(Self::Running),
            "verifying" => Ok(Self::Verifying),
            "reviewing" => Ok(Self::Reviewing),
            "waiting" => Ok(Self::Waiting),
            "ready_for_merge" => Ok(Self::ReadyForMerge),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            "cancelled" => Ok(Self::Cancelled),
            other => Err(ParseRunStatusError(other.to_owned())),
        }
    }
}

/// Outcome parsed from a Watchdog agent's response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewVerdict {
    Approve,
    Reject(String),
}

/// JSON Schema (`additionalProperties: false`) for structured Watchdog verdicts.
pub const REVIEW_VERDICT_JSON_SCHEMA: &str = r#"{
  "type": "object",
  "additionalProperties": false,
  "required": ["verdict"],
  "properties": {
    "verdict": { "type": "string", "enum": ["APPROVE", "REJECT"] },
    "reason": { "type": "string" },
    "issues": { "type": "array", "items": { "type": "string" } },
    "decisions": { "type": "array", "items": { "type": "string" } }
  }
}"#;

/// Strict structured review payload validated with `deny_unknown_fields` (`additionalProperties: false`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StructuredReviewVerdict {
    pub verdict: String,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub issues: Vec<String>,
    /// Read by [`crate::store::decided`]. Whatever stands here, the verdict holds.
    #[serde(default)]
    pub decisions: serde_json::Value,
}

/// Validates and converts a strict JSON [`StructuredReviewVerdict`] payload.
pub fn parse_structured_review_verdict(raw_json: &str) -> Result<ReviewVerdict, String> {
    let parsed: StructuredReviewVerdict = serde_json::from_str(raw_json.trim())
        .map_err(|e| format!("invalid structured review verdict JSON: {e}"))?;
    match parsed.verdict.trim().to_ascii_uppercase().as_str() {
        "APPROVE" | "APPROVED" => Ok(ReviewVerdict::Approve),
        "REJECT" | "REJECTED" => {
            let reason = parsed
                .reason
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .or_else(|| {
                    if parsed.issues.is_empty() {
                        None
                    } else {
                        Some(parsed.issues.join("; "))
                    }
                })
                .unwrap_or_else(|| "watchdog rejected changes".to_owned());
            Ok(ReviewVerdict::Reject(reason))
        }
        other => Err(format!(
            "invalid structured review verdict value '{other}' (expected APPROVE or REJECT)"
        )),
    }
}

pub(crate) fn extract_verdict_json_candidate(output: &str) -> Option<&str> {
    let trimmed = output.trim();
    if trimmed.starts_with('{') && trimmed.ends_with('}') && trimmed.contains("\"verdict\"") {
        return Some(trimmed);
    }
    // Look for the last fenced ```json ... ``` or ``` ... ``` block containing `"verdict"`.
    let mut best: Option<&str> = None;
    let mut rest = output;
    while let Some(fence_start) = rest.find("```") {
        let after_fence = &rest[fence_start + 3..];
        let Some(nl) = after_fence.find('\n') else {
            break;
        };
        let lang = after_fence[..nl].trim();
        let body_start = &after_fence[nl + 1..];
        let Some(fence_end) = body_start.find("```") else {
            break;
        };
        let block = body_start[..fence_end].trim();
        if (lang.is_empty() || lang.eq_ignore_ascii_case("json"))
            && block.starts_with('{')
            && block.ends_with('}')
            && block.contains("\"verdict\"")
        {
            best = Some(block);
        }
        rest = &body_start[fence_end + 3..];
    }
    best
}

/// Parses either a strict JSON [`StructuredReviewVerdict`] (`additionalProperties: false`)
/// or `VERDICT: APPROVE(D)` / `VERDICT: REJECT(ED)[: - — <reason>]` from Watchdog output.
pub fn parse_review_verdict(output: &str) -> ReviewVerdict {
    let output = &decided::without_decisions(output);
    if let Some(json_candidate) = extract_verdict_json_candidate(output) {
        return match parse_structured_review_verdict(json_candidate) {
            Ok(verdict) => verdict,
            Err(err) => ReviewVerdict::Reject(err),
        };
    }

    static VERDICT_RE: OnceLock<Regex> = OnceLock::new();
    let re = VERDICT_RE.get_or_init(|| {
        Regex::new(
            r"(?i)^\s*(?:[>#*\-_`]+\s*)*verdict(?:\s*[*_`]*\s*[:\-—–]\s*[*_`]*\s*|\s+[*_`]*\s*)(approved?|reject(?:ed)?)\b(?:[*_`]*)(.*)$",
        )
        .expect("valid verdict regex")
    });

    for raw_line in output.lines().rev() {
        let Some(caps) = re.captures(raw_line) else {
            continue;
        };
        let decision = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        if decision.to_ascii_lowercase().starts_with("approve") {
            return ReviewVerdict::Approve;
        }
        let suffix = caps
            .get(2)
            .map(|m| m.as_str())
            .unwrap_or("")
            .trim_start_matches(|c: char| {
                matches!(c, ':' | '-' | '—' | '–' | '*' | '_' | '`' | ' ' | '\t')
            })
            .trim_end_matches(['*', '_', '`', ' ', '\t'])
            .trim();
        let reason = if suffix.is_empty() || suffix == "." || suffix == "!" {
            "watchdog rejected changes".to_owned()
        } else {
            suffix.to_owned()
        };
        return ReviewVerdict::Reject(reason);
    }

    ReviewVerdict::Reject(
        "watchdog did not emit an explicit VERDICT: APPROVE or VERDICT: REJECT".to_owned(),
    )
}

/// Live progress events emitted by [`execute_run`] and [`continue_run`] for CLI/TUI/daemon observers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RunProgress {
    RunStarted {
        run_id: String,
        #[serde(default)]
        parent_run_id: Option<String>,
        #[serde(default = "default_provider_role")]
        role_name: String,
        provider: ProviderId,
        watchdog: Option<ProviderId>,
        prompt: String,
        #[serde(default)]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exec_dir: Option<PathBuf>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        worktree_path: Option<PathBuf>,
    },
    StatusChanged {
        status: RunStatus,
        attempt: u32,
        max_attempts: u32,
    },
    WorktreeCreated {
        path: PathBuf,
        branch: String,
    },
    Agent {
        role: String,
        event: AgentEvent,
    },
    Verification(VerificationResult),
    ReviewOutcome {
        approved: bool,
        feedback: Option<String>,
    },
}

/// Parameters controlling a single orchestration run.
#[derive(Clone)]
pub struct RunOptions {
    pub actor: ActorContext,
    pub project_root: PathBuf,
    pub data_dir: PathBuf,
    pub parent_run_id: Option<String>,
    pub role_name: String,
    pub prompt: UserText,
    pub provider: ProviderId,
    pub watchdog: Option<ProviderId>,
    pub merge_policy: MergePolicy,
    pub isolated_worktree: bool,
    pub max_retries: u32,
    pub max_tool_calls: u32,
    pub verify: VerifyConfig,
    pub role_instructions: Option<String>,
    pub watchdog_instructions: Option<String>,
    pub cancel_flag: Option<Arc<AtomicBool>>,
    pub permission_policy: PermissionPolicy,
    pub approval_handler: Option<ApprovalCallback>,
}

impl std::fmt::Debug for RunOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunOptions")
            .field("project_root", &self.project_root)
            .field("data_dir", &self.data_dir)
            .field("parent_run_id", &self.parent_run_id)
            .field("role_name", &self.role_name)
            .field("provider", &self.provider)
            .field("watchdog", &self.watchdog)
            .field("isolated_worktree", &self.isolated_worktree)
            .field("permission_mode", &self.permission_policy.mode)
            .field("has_approval_handler", &self.approval_handler.is_some())
            .finish()
    }
}

/// Parameters controlling a follow-up continuation on an existing run.
#[derive(Clone)]
pub struct ContinueOptions {
    pub data_dir: PathBuf,
    pub follow_up_prompt: UserText,
    pub watchdog: Option<ProviderId>,
    pub max_retries: u32,
    pub max_tool_calls: u32,
    pub context_window_tokens: u64,
    pub auto_compact_threshold_pct: u8,
    pub verify: VerifyConfig,
    pub role_instructions: Option<String>,
    pub watchdog_instructions: Option<String>,
    pub cancel_flag: Option<Arc<AtomicBool>>,
    pub permission_policy: PermissionPolicy,
    pub approval_handler: Option<ApprovalCallback>,
}

impl std::fmt::Debug for ContinueOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContinueOptions")
            .field("data_dir", &self.data_dir)
            .field("watchdog", &self.watchdog)
            .field("permission_mode", &self.permission_policy.mode)
            .field("has_approval_handler", &self.approval_handler.is_some())
            .finish()
    }
}

/// Errors returned by [`execute_run`].
#[derive(Debug, Error)]
pub enum EngineError {
    #[error("persistence error: {0}")]
    Store(#[from] StoreError),

    #[error("adapter error: {0}")]
    Adapter(#[from] AdapterError),

    #[error(transparent)]
    Config(#[from] crate::config::ConfigError),

    #[error("workspace error: {0}")]
    Workspace(#[from] WorkspaceError),

    #[error("this run asked for a worktree of its own, which needs Git: {}, or start the run without one", .0.explain())]
    NoWorktree(NoRepo),

    #[error(
        "this run cannot go on by itself, since it no longer has the folder it worked in: {}",
        .0.display()
    )]
    FolderGone(PathBuf),

    /// The session has private folders that Dingo cannot keep closed for it.
    #[error("{0}")]
    PrivateFolders(String),

    #[error("invalid run status transition from {from:?} to {to:?}")]
    InvalidTransition { from: RunStatus, to: RunStatus },

    #[error(
        "refusing to run in {} because the session worktree {} is active (project root {})",
        actual.display(),
        expected.display(),
        project_root.display()
    )]
    WorktreeExecDirMismatch {
        project_root: PathBuf,
        expected: PathBuf,
        actual: PathBuf,
    },
}

/// Recovers direct CLI runs stuck in active non-terminal statuses (`running`, `verifying`,
/// `reviewing`) whose recorded OS process is no longer alive or whose heartbeat expired, and
/// `queued` runs that nothing will start any more.
pub fn recover_stale_direct_runs(store: &SqliteStore) -> Result<Vec<String>, StoreError> {
    let mut recovered = store.recover_stale_direct_runs(DEFAULT_STALE_HEARTBEAT_MS)?;
    recovered.extend(store.recover_unstarted_runs(DEFAULT_STALE_HEARTBEAT_MS)?);
    Ok(recovered)
}

/// RAII guard that records the executing process PID and refreshes `heartbeat_at_ms`
/// periodically while a direct CLI run is active, clearing `pid` on exit or panic.
struct RunHeartbeatGuard {
    store: SqliteStore,
    run_id: String,
    active: Arc<AtomicBool>,
    stop_tx: Option<mpsc::Sender<()>>,
    handle: Option<JoinHandle<()>>,
}

impl RunHeartbeatGuard {
    fn start(store: SqliteStore, run_id: String, interval: Duration) -> Self {
        let _ = store.set_run_pid(&run_id, Some(std::process::id()));
        let active = Arc::new(AtomicBool::new(true));
        let (stop_tx, stop_rx) = mpsc::channel();
        let store_bg = store.clone();
        let run_id_bg = run_id.clone();
        let active_bg = Arc::clone(&active);

        let handle = thread::Builder::new()
            .name("dingo-run-heartbeat".to_owned())
            .spawn(move || {
                while active_bg.load(Ordering::Relaxed) {
                    match stop_rx.recv_timeout(interval) {
                        Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if !active_bg.load(Ordering::Relaxed) {
                                break;
                            }
                            let _ = store_bg.touch_run_heartbeat(&run_id_bg);
                        }
                    }
                }
            })
            .ok();

        Self {
            store,
            run_id,
            active,
            stop_tx: Some(stop_tx),
            handle,
        }
    }
}

impl Drop for RunHeartbeatGuard {
    fn drop(&mut self) {
        self.active.store(false, Ordering::Relaxed);
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        let _ = self.store.set_run_pid(&self.run_id, None);
    }
}

/// Fires `SessionStart` on creation and `OnStop` on drop, then releases the run's write-conflict
/// claims, so claims never outlive the run regardless of how it exits.
struct RunLifecycleGuard {
    run_id: String,
    hooks: Option<HooksConfig>,
    project_root: PathBuf,
    exec_dir: PathBuf,
}

impl RunLifecycleGuard {
    fn start(
        _place: &Place,
        run_id: &str,
        agent_name: Option<&str>,
        project_root: &Path,
        exec_dir: &Path,
        data_dir: &Path,
    ) -> Self {
        let registry = WriteConflictRegistry::global();
        registry.register_run_label(run_id, agent_name.unwrap_or(run_id));
        let guard = Self {
            run_id: run_id.to_owned(),
            // The run already refused to start without the user's own hooks.
            hooks: load_for_run(project_root, data_dir).unwrap_or_default(),
            project_root: project_root.to_path_buf(),
            exec_dir: exec_dir.to_path_buf(),
        };
        guard.fire(HookEvent::SessionStart);
        guard
    }

    fn fire(&self, event: HookEvent) {
        let Some(cfg) = &self.hooks else {
            return;
        };
        let payload = serde_json::json!({
            "event": event.as_str(),
            "run_id": self.run_id,
            "cwd": self.exec_dir,
        });
        let decision = run_hooks_in_worktree(
            cfg,
            event,
            None,
            &payload.to_string(),
            &self.exec_dir,
            &BuildDirs::of(&self.project_root, &self.exec_dir),
        );
        if !decision.is_allow() {
            eprintln!("dingo: {event} hook for run {}: {decision}", self.run_id);
        }
    }
}

impl Drop for RunLifecycleGuard {
    fn drop(&mut self) {
        self.fire(HookEvent::OnStop);
        WriteConflictRegistry::global().release_run(&self.run_id);
    }
}

/// Computes the backoff delay for retry attempt `retry_idx` (0-based), respecting server-provided
/// `Retry-After` when present and capping at `cap_ms`.
fn compute_retry_delay(err: &AdapterError, retry_idx: u32, base_ms: u64, cap_ms: u64) -> Duration {
    let cap = Duration::from_millis(cap_ms);
    if let Some(retry_after) = err.retry_after() {
        return retry_after.min(cap);
    }
    let factor = 1u64.checked_shl(retry_idx.min(10)).unwrap_or(1024);
    let ms = base_ms.saturating_mul(factor).min(cap_ms);
    Duration::from_millis(ms)
}

/// Sleeps for `duration`, waking early if `cancel_flag` flips to `true`.
/// Returns `true` if cancelled.
fn sleep_with_cancel(duration: Duration, cancel_flag: Option<&Arc<AtomicBool>>) -> bool {
    if duration.is_zero() {
        return cancel_flag.is_some_and(|flag| flag.load(Ordering::Relaxed));
    }
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        if cancel_flag.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return true;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        thread::sleep(remaining.min(Duration::from_millis(50)));
    }
    cancel_flag.is_some_and(|flag| flag.load(Ordering::Relaxed))
}

/// Selects the next healthy, untried fallback agent from `fallback_providers`
/// (accepting `"<agent>"` or `"<agent>:<model>"` entries), skipping agents marked
/// exhausted in `quota_snapshot`.
pub fn select_fallback_provider(
    fallback_providers: &[String],
    tried: &HashSet<ProviderId>,
    quota_snapshot: Option<&QuotaSnapshot>,
) -> Option<(ProviderId, Option<String>)> {
    for raw in fallback_providers {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (provider_str, model_opt) = match trimmed.split_once(':') {
            Some((w, m)) => {
                let m = m.trim();
                (w.trim(), (!m.is_empty()).then(|| m.to_owned()))
            }
            None => (trimmed, None),
        };
        let Ok(kind) = ProviderId::from_str(provider_str) else {
            continue;
        };
        if tried.contains(&kind) {
            continue;
        }
        if let Some(snap) = quota_snapshot {
            if is_provider_exhausted(snap, kind) {
                continue;
            }
        }
        return Some((kind, model_opt));
    }
    None
}

fn next_approved_route(
    routes: &[String],
    tried: &HashSet<(ProviderId, Option<String>)>,
    quota: Option<&QuotaSnapshot>,
) -> Option<(ProviderId, Option<String>)> {
    routes
        .iter()
        .filter_map(|raw| {
            select_fallback_provider(std::slice::from_ref(raw), &HashSet::new(), quota)
        })
        .find(|pair| !tried.contains(pair))
}

type FallbackAdapterFactory<'a> = &'a dyn Fn(ProviderId, Option<&str>) -> Box<dyn CliAdapter>;

struct RunContext<'a> {
    /// Proves that somebody has looked whether the folders have to be closed.
    place: &'a Place,
    store: &'a SqliteStore,
    config: &'a ProjectConfig,
    run_id: &'a str,
    role_name: &'a str,
    data_dir: &'a Path,
    project_root: &'a Path,
    seq: i64,
    max_attempts: u32,
    max_tool_calls: u32,
    cancel_flag: Option<Arc<AtomicBool>>,
    permission_policy: &'a PermissionPolicy,
    approval_handler: Option<ApprovalCallback>,
    session_id: Option<String>,
    /// The CLI has cut its conversation during the last call.
    shortened: bool,
    cached_quota_snapshot: Option<QuotaSnapshot>,
    fetch_live_quota_for_fallback: bool,
    adapter_retry_max: u32,
    backoff_base_ms: u64,
    backoff_cap_ms: u64,
    fallback_adapter_factory: Option<FallbackAdapterFactory<'a>>,
    alpha_delegate_only: bool,
    actor: ActorContext,
    turn_end: TurnEnd<'a>,
    on_progress: &'a mut dyn FnMut(RunProgress),
}

/// What is left to do for a turn before its run may show an end status: what the user edits
/// once they see one is theirs.
#[derive(Default)]
struct TurnEnd<'a> {
    recorder: Option<TurnRecorder<'a>>,
    /// Directory to run the `on_finish` hooks in, unless the role has none.
    hook_dir: Option<PathBuf>,
    /// The hooks wait for the merge, when one follows.
    merges: bool,
    /// The results of a private session go to the folder of the user.
    brings_results: bool,
}

/// Roles whose runs must never mutate the repository (read-only tool enforcement).
fn is_read_only_role(role: &str) -> bool {
    matches!(crate::role_id_for_name(role).as_str(), "scout" | "adviser")
}

/// Roles that run in direct mode: no worktree, no review gate, single attempt.
pub(crate) fn is_direct_role(role: &str) -> bool {
    matches!(
        crate::role_id_for_name(role).as_str(),
        "alpha" | "scout" | "adviser"
    )
}

/// Fixed lock line prepended to compacted/resumed Alpha turns so the delegate-only
/// role boundary survives restarts and context compaction.
pub const ALPHA_DELEGATE_ONLY_LOCK: &str = "Role: Alpha — delegate-only";

/// Whether Alpha only hands out work in this project, because the user switched its own work off.
pub fn alpha_delegate_only_for(role: &str, config: &ProjectConfig) -> bool {
    crate::role_id_for_name(role) == "alpha" && !config.defaults.alpha_solo
}

/// What stands around the context that Dingo adds to a message.
pub(crate) const TURN_CONTEXT: (&str, &str) = ("<dingo-turn-context>", "</dingo-turn-context>");

/// How the notices begin that a session gets without a message of the user.
pub(crate) const NOTICE_HEAD: &str = "Subagent notification (at ";

/// Prepends the fixed delegate-only lock once.
pub fn alpha_lock_prompt(prompt: &str) -> String {
    if prompt.trim_start().starts_with(ALPHA_DELEGATE_ONLY_LOCK) {
        prompt.to_owned()
    } else {
        format!("{ALPHA_DELEGATE_ONLY_LOCK}\n\n{prompt}")
    }
}

/// Starts every system event that warns the user.
const WARNING_PREFIX: &str = "[warning] ";
const MAX_WARNING_CHARS: usize = 500;

/// `message` as the text of a warning event. Repositories and CLIs have a say in some
/// messages, so it is short whatever they put there.
fn warning(message: &str) -> String {
    crate::skipped::clip(&format!("{WARNING_PREFIX}{message}"), MAX_WARNING_CHARS)
}

/// The warnings a run already carries.
fn warnings_of(store: &SqliteStore, run_id: &str) -> Vec<String> {
    let events = store.list_events(run_id).unwrap_or_default();
    let warnings = events.into_iter().filter(StoredEvent::is_warning);
    warnings
        .filter_map(|event| match event.event {
            AgentEvent::TextDelta { text } => Some(text),
            _ => None,
        })
        .collect()
}

/// `messages` as warnings, without those the run already carries.
fn unsaid_warnings(store: &SqliteStore, run_id: &str, messages: Vec<String>) -> Vec<String> {
    let mut texts: Vec<String> = messages.iter().map(|m| warning(m)).collect();
    if !texts.is_empty() {
        let said = warnings_of(store, run_id);
        texts.retain(|text| !said.contains(text));
    }
    texts
}

/// Like [`unsaid_warnings`] for one message, and nothing either when the session that started
/// this run, or another subagent of it, has said it.
fn unsaid_in_session(store: &SqliteStore, run_id: &str, message: String) -> Vec<String> {
    let texts = unsaid_warnings(store, run_id, vec![message]);
    let Some(parent) = store
        .get_run(run_id)
        .ok()
        .flatten()
        .and_then(|run| run.parent_run_id)
    else {
        return texts;
    };
    let siblings = store.list_children(&parent).unwrap_or_default();
    let mut said = warnings_of(store, &parent);
    for sibling in siblings.iter().filter(|run| run.id != run_id) {
        said.extend(warnings_of(store, &sibling.id));
    }
    texts
        .into_iter()
        .filter(|text| !said.contains(text))
        .collect()
}

/// Records a warning on a run that is not executing, unless it already carries it, and
/// returns it for the clients that watch the run.
pub(crate) fn warn_idle_run(
    store: &SqliteStore,
    run_id: &str,
    message: &str,
) -> Option<RunProgress> {
    let text = unsaid_warnings(store, run_id, vec![message.to_owned()]).pop()?;
    let event = AgentEvent::TextDelta { text };
    let seq = store.next_event_seq(run_id).ok()?;
    store.append_event(run_id, seq, "system", &event).ok()?;
    Some(RunProgress::Agent {
        role: "system".to_owned(),
        event,
    })
}

impl StoredEvent {
    /// Whether this tells the user what Dingo refused or skipped. It is no part of the
    /// conversation, so digests of one leave it out.
    pub(crate) fn is_warning(&self) -> bool {
        self.role == "system"
            && matches!(&self.event, AgentEvent::TextDelta { text } if text.starts_with(WARNING_PREFIX))
    }
}

impl<'a> RunContext<'a> {
    fn is_cancelled(&self) -> bool {
        self.cancel_flag
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    }

    fn listener(&self, provider: ProviderId, session: &str) -> Listener {
        let run = self.store.get_run(self.run_id).ok().flatten();
        Listener {
            session: session.to_owned(),
            provider,
            model: run.and_then(|run| run.routing).and_then(|r| r.model),
        }
    }

    fn emit_system_notice(&mut self, text: String) {
        let event = AgentEvent::TextDelta { text };
        if self
            .store
            .append_event(self.run_id, self.seq, "system", &event)
            .is_ok()
        {
            self.seq += 1;
            (self.on_progress)(RunProgress::Agent {
                role: "system".to_owned(),
                event,
            });
        }
    }

    /// Tells the user something went differently than their files say. A run says each thing
    /// once, not on every turn.
    fn warn_about_skipped_files(&mut self, role_name: &str) {
        let mode = self.permission_policy.mode;
        let notices =
            crate::skipped::run_notices(self.project_root, self.data_dir, role_name, mode);
        for text in unsaid_warnings(self.store, self.run_id, notices) {
            self.emit_system_notice(text);
        }
    }

    /// Tells the user, once per run, that a private session did not get their pictures.
    fn warn_about_pictures(&mut self, prompt: &str) {
        if self.place.is_private() && crate::private_run::without_pictures(prompt).1 {
            let text = warning(crate::private_run::NO_PICTURES);
            for text in unsaid_warnings(self.store, self.run_id, vec![text]) {
                self.emit_system_notice(text);
            }
        }
    }

    /// Tells the user, once per run, that a run which normally works on a copy does not.
    fn warn_about_missing_worktree(&mut self, reason: &NoRepo, has_watchdog: bool) {
        let lead = "no separate copy for this run: ";
        let start = format!("{WARNING_PREFIX}{lead}");
        let mut said = warnings_of(self.store, self.run_id).into_iter();
        if said.any(|text| text.starts_with(&start)) {
            return;
        }
        let review = if has_watchdog {
            "the watchdog sees no diff"
        } else {
            "nothing reviews the changes"
        };
        self.emit_system_notice(warning(&format!(
            "{lead}{} to get one. Dingo works directly on the files in this folder, {review}, and undo cannot restore files.",
            reason.explain()
        )));
    }

    /// Passes on what a CLI told the user outside its answer. The text may differ on every
    /// turn, so a run shows the first one only.
    fn warn_from_cli(&mut self, source: &str, notices: &[String]) {
        if notices.is_empty() {
            return;
        }
        let lead = format!("{source} reported, shown once per run: ");
        let start = format!("{WARNING_PREFIX}{lead}");
        if !warnings_of(self.store, self.run_id)
            .iter()
            .any(|said| said.starts_with(&start))
        {
            self.emit_system_notice(warning(&format!("{lead}{}", notices.join(" "))));
        }
    }

    fn transition(
        &mut self,
        from: RunStatus,
        to: RunStatus,
        attempt: u32,
        summary: Option<&str>,
        error: Option<&str>,
    ) -> Result<RunStatus, EngineError> {
        from.transition_to(to)
            .map_err(|e| EngineError::InvalidTransition {
                from: e.from,
                to: e.to,
            })?;
        if to.is_terminal() || to == RunStatus::ReadyForMerge {
            self.close_turn(to);
        }
        // Goals and workflows raise the flag for a run without naming it.
        if to == RunStatus::Cancelled && self.is_cancelled() {
            let by = crate::store::ends::StoppedBy::User;
            let _ = self.store.note_stopped_by(self.run_id, by);
        }
        // Checked against the persisted status so a stale in-memory `from` can never overwrite
        // a status written elsewhere.
        self.store
            .transition_run_status(self.run_id, to, summary, error)?;
        (self.on_progress)(RunProgress::StatusChanged {
            status: to,
            attempt,
            max_attempts: self.max_attempts,
        });
        Ok(to)
    }

    /// Records how the agent ended, for the status that follows.
    fn note_end(&self, err: &AdapterError, cli: ProviderId, shown: &str) {
        let (code, signal) = match err {
            // The agents behind an API have the status of an answer in this place.
            AdapterError::ProcessFailed {
                exit_code, signal, ..
            } if cli.provider().program().is_some() => (*exit_code, *signal),
            _ => (None, None),
        };
        let said = match err {
            AdapterError::ProcessFailed { stderr, .. } if !stderr.trim().is_empty() => stderr,
            _ => shown,
        };
        let _ = self.store.note_end(self.run_id, code, signal, said);
        if matches!(err, AdapterError::TimedOut { .. }) {
            let by = crate::store::ends::StoppedBy::TimeLimit;
            let _ = self.store.note_stopped_by(self.run_id, by);
        }
    }

    /// Lets the run wait until its subscription works again. `false` when it cannot, and fails:
    /// nobody would start it again, or it has waited too often without finishing anything.
    fn wait_for_the_limit(&mut self, until_ms: i64, error: &str) -> Result<bool, EngineError> {
        // Somebody in a room waits for this answer now.
        let is_room = matches!(self.actor.trigger.as_deref(), Some("room" | "room_chat"));
        if self.is_cancelled() || is_room {
            return Ok(false);
        }
        let error = crate::security::redact_secrets(error);
        if !self.store.wait_until(self.run_id, until_ms, Some(&error))? {
            return Ok(false);
        }
        // The work is not finished, so its hooks wait for the turn that finishes it.
        self.turn_end.hook_dir = None;
        self.close_turn(RunStatus::Waiting);
        Ok(true)
    }

    /// Gets the decisions of a turn that went well on the list. A Watchdog has named them in its
    /// answer. A lead that changed files and recorded none is asked, once and before its turn is
    /// over. When the user writes meanwhile, the turn goes on with their message.
    fn list_decisions(
        &mut self,
        adapter: &dyn CliAdapter,
        params: &LoopParams<'_>,
        turn: &mut AgentPhaseResult,
        began_ms: i64,
    ) -> Result<(), EngineError> {
        // Other sessions of the project read the list.
        if self.place.is_private() {
            return Ok(());
        }
        let role = crate::role_id_for_name(params.primary_role);
        let is_watchdog = role == "watchdog";
        let is_lead = role == "alpha"
            && !matches!(self.actor.trigger.as_deref(), Some("room" | "room_chat"))
            && (self.store.get_run(self.run_id)?).is_some_and(|run| run.parent_run_id.is_none());
        if self.is_cancelled()
            || !(is_watchdog || is_lead && turn.did > Did::Read)
            || !decided::is_wanted(self.data_dir, self.project_root)
        {
            return Ok(());
        }
        let recorded = if is_watchdog {
            let found = &turn.output_text;
            self.store
                .record_decisions_of_watchdog(self.run_id, found, now_ms())
        } else {
            let Some(session) = self.session_id.clone() else {
                return Ok(());
            };
            // Without git nothing but the calls tells.
            let has_changed = match &self.turn_end.recorder {
                Some(recorder) => recorder.has_changes(),
                None => {
                    turn.did == Did::Edit
                        && self.permission_policy.mode
                            != crate::permissions::PermissionMode::ReadOnly
                }
            };
            if !has_changed || self.store.has_decided_since(self.run_id, began_ms)? {
                return Ok(());
            }
            let (said, open, _, res) = self.ask_aside(
                adapter,
                params,
                self.store.ask_the_lead(self.run_id),
                &session,
            )?;
            if open {
                turn.error = res.error;
                turn.limit_resets_at = res.limit_resets_at;
                if !res.output_text.is_empty() {
                    turn.output_text = res.output_text;
                    turn.summary = res.summary;
                }
            }
            self.store
                .record_own_decisions(self.run_id, &said, now_ms())
        };
        if let Err(err) = recorded {
            eprintln!("dingo: decisions of {} are not listed: {err}", self.run_id);
        }
        Ok(())
    }

    /// Asks the active session one short question outside the chat transcript.
    fn ask_aside(
        &mut self,
        adapter: &dyn CliAdapter,
        params: &LoopParams<'_>,
        prompt: String,
        session: &str,
    ) -> Result<(String, bool, bool, AgentPhaseResult), EngineError> {
        let req = AdapterRequest {
            prompt,
            working_dir: params.exec_dir.to_path_buf(),
            role_instructions: params.role_instructions.map(ToOwned::to_owned),
        };
        let last = self.store.next_event_seq(self.run_id)? - 1;
        let mut aside = Aside::begin(self.store, self.run_id, last, &self.cancel_flag);
        let role = params.primary_role;
        let res = self.run_agent(role, adapter, &req, None, Some(session), Some(&mut aside))?;
        Ok((aside.said.clone(), aside.is_open(), aside.failed, res))
    }

    /// Commits staged worktree changes with an aside title, or warns on review/read-only leftovers.
    fn commit_worktree_turn(
        &mut self,
        adapter: &dyn CliAdapter,
        params: &LoopParams<'_>,
        verifications: &[VerificationResult],
    ) -> Result<bool, EngineError> {
        let no_commit = crate::role_id_for_name(params.primary_role) == "watchdog"
            || is_read_only_role(params.primary_role)
            || self.permission_policy.mode == crate::permissions::PermissionMode::ReadOnly;
        let Some(handle) = params.worktree_handle else {
            return Ok(self.is_cancelled());
        };
        if no_commit {
            let dir = handle.worktree_path.as_path();
            if let Ok(n @ 1..) = uncommitted_file_count(dir) {
                let (noun, verb) = if n == 1 {
                    ("file", "is")
                } else {
                    ("files", "are")
                };
                let text = format!(
                    "{n} {noun} in {} {verb} not committed. A review does not commit.",
                    dir.display()
                );
                self.emit_system_notice(warning(&text));
            }
            return Ok(self.is_cancelled());
        }
        let staged = stage_changes(&handle.worktree_path)?;
        if staged.is_empty() {
            return Ok(self.is_cancelled());
        }
        let tree = |dir: &Path| run_git(dir, &["write-tree"]);
        let checked_tree = tree(&handle.worktree_path)?;
        let title = self.session_id.clone().and_then(|session| {
            let recent = recent_commit_titles(&handle.repo_root, &handle.base_branch, 5);
            let (said, open, failed, res) = self
                .ask_aside(
                    adapter,
                    params,
                    ask_for_commit_title(&recent, &staged),
                    &session,
                )
                .ok()?;
            (!open && !failed && !self.is_cancelled() && res.error.is_none())
                .then(|| parse_commit_title(&said))
                .flatten()
        });
        // The agent, or a hook of its CLI, may have touched files while it answered. What stays
        // behind would hold up the merge.
        let staged = stage_changes(&handle.worktree_path)?;
        if staged.is_empty() {
            // It has made the commit itself.
            return Ok(self.is_cancelled());
        }
        // The checks ran before the question, so they say nothing about other files.
        let is_checked = tree(&handle.worktree_path)? == checked_tree;
        let verified: Vec<_> = verifications
            .iter()
            .filter(|r| r.passed && is_checked)
            .map(|r| r.command.clone())
            .collect();
        let msg = build_commit_message(title.as_deref(), &staged, &verified);
        run_git_with_identity(&handle.worktree_path, &["commit", "-m", &msg])?;
        Ok(self.is_cancelled())
    }

    /// Runs the `on_finish` hooks and ends the record of the turn, once.
    fn close_turn(&mut self, status: RunStatus) {
        let end = std::mem::take(&mut self.turn_end);
        if end.merges && status == RunStatus::ReadyForMerge {
            self.turn_end.hook_dir = end.hook_dir;
        } else if let Some(dir) = end.hook_dir {
            run_on_finish_hooks(self, &dir);
        }
        if let Some(notice) = end.recorder.and_then(TurnRecorder::finish) {
            self.emit_system_notice(warning(&notice));
        }
        if end.brings_results {
            // The user can have written meanwhile, so the store counts and not this turn.
            let last_seq = self.store.next_event_seq(self.run_id);
            let last_seq = last_seq.unwrap_or(self.seq) - 1;
            let missing = (self.place).bring_results(self.data_dir, self.run_id, last_seq);
            if let Some(notice) = missing {
                self.emit_system_notice(warning(&notice));
            }
        }
    }

    fn run_agent(
        &mut self,
        role: &str,
        adapter: &dyn CliAdapter,
        request: &AdapterRequest,
        fallback_full_prompt: Option<&str>,
        resume_session_id: Option<&str>,
        mut aside: Option<&mut Aside>,
    ) -> Result<AgentPhaseResult, EngineError> {
        if self.is_cancelled() {
            return Ok(AgentPhaseResult {
                output_text: String::new(),
                summary: None,
                error: Some("cancelled by user".to_owned()),
                limit_resets_at: None,
                did: Did::Read,
            });
        }

        let mut actor = self.actor.clone();
        if crate::role_id_for_name(role) == "alpha" && self.alpha_delegate_only {
            actor = actor.delegate();
        }
        let _run_ctx_guard = enter_run_context(ToolRunContext {
            run_id: self.run_id.to_owned(),
            data_dir: self.data_dir.to_path_buf(),
            project_root: self.project_root.to_path_buf(),
            read_only: is_read_only_role(role)
                || self.permission_policy.mode == crate::permissions::PermissionMode::ReadOnly,
            max_tool_calls: self.max_tool_calls,
            cancel_flag: match &aside {
                Some(aside) => Some(Arc::clone(&aside.stop)),
                None => self.cancel_flag.clone(),
            },
            permission_policy: self.permission_policy.clone(),
            approval_handler: self.approval_handler.clone(),
            actor,
        });

        let _browser_guard = crate::browser::EndGuard {
            data_dir: self.data_dir.to_path_buf(),
            run_id: self.run_id.to_owned(),
        };

        let mut fallbacks = self.config.defaults.approved_fallbacks(role);
        if self.place.is_private() {
            // Another agent could not take over, see `private_run::AGENT`.
            fallbacks.clear();
        }
        let mut tried_routes = HashSet::new();
        let starting_model = self
            .store
            .get_run(self.run_id)?
            .and_then(|r| r.routing)
            .and_then(|r| r.model);
        tried_routes.insert((adapter.kind(), starting_model));
        tried_routes.insert((adapter.kind(), None));
        let mut announced_notices = HashSet::new();
        let mut told = HashSet::new();
        match crate::disk::check(&[&request.working_dir, self.data_dir]) {
            crate::disk::Space::Enough => {}
            crate::disk::Space::Low(text) => {
                for text in unsaid_in_session(self.store, self.run_id, text) {
                    self.emit_system_notice(text);
                }
            }
            crate::disk::Space::Full(text) => {
                return Ok(AgentPhaseResult {
                    output_text: String::new(),
                    summary: None,
                    error: Some(text),
                    limit_resets_at: None,
                    did: Did::Read,
                });
            }
        }
        let display = crate::role_display_name(role);

        let mut owned_fallback: Option<Box<dyn CliAdapter>> = None;
        let mut active_request = request.clone();
        let mut current_resume = resume_session_id.map(ToOwned::to_owned);
        self.shortened &= aside.is_some();
        'provider_loop: loop {
            let current_kind = owned_fallback
                .as_deref()
                .map_or_else(|| adapter.kind(), CliAdapter::kind);

            for retry_idx in 0..=self.adapter_retry_max {
                if self.is_cancelled() {
                    return Ok(AgentPhaseResult {
                        output_text: String::new(),
                        summary: None,
                        error: Some("cancelled by user".to_owned()),
                        limit_resets_at: None,
                        did: Did::Read,
                    });
                }

                let mut text_buf = String::new();
                let mut final_summary: Option<String> = None;
                let mut failure_message: Option<String> = None;
                let mut store_error: Option<StoreError> = None;
                let mut usage_source = current_kind.name().to_owned();
                let mut in_thought = false;
                let mut work = WorkSeen::default();

                let active_adapter: &dyn CliAdapter = owned_fallback.as_deref().unwrap_or(adapter);
                for notice in active_adapter.preflight_notices() {
                    if announced_notices.insert(notice.clone()) {
                        let notice = format!("{display}: {notice}");
                        for text in unsaid_in_session(self.store, self.run_id, notice) {
                            self.emit_system_notice(text);
                        }
                    }
                }
                let held_back = crate::cli_settings::held_back_for_run(
                    active_adapter.kind(),
                    &active_request.working_dir,
                )
                // agy refuses to start then, and its error says the same.
                .filter(|held| held.is_noticeable() && held.kind != crate::trust::TrustKind::Agy);
                if let Some(held) = held_back {
                    for text in unsaid_warnings(self.store, self.run_id, vec![held.notice()]) {
                        self.emit_system_notice(text);
                    }
                }
                let (store, run_id) = (self.store, self.run_id);
                let mut take = |event: AgentEvent| {
                    self.shortened |= crate::adapter::is_shortened(&event);
                    if let AgentEvent::Notice { text, again } = event {
                        let unsaid = if again {
                            vec![warning(&text)]
                        } else {
                            unsaid_warnings(self.store, self.run_id, vec![text])
                        };
                        for text in unsaid {
                            if told.insert(text.clone()) {
                                self.emit_system_notice(text);
                            }
                        }
                        return;
                    }
                    match &event {
                        // One "thought, not shared" marker per stretch of thinking.
                        AgentEvent::Thinking { text } => {
                            if text.is_empty() && in_thought {
                                return;
                            }
                            in_thought = true;
                        }
                        AgentEvent::Started { .. } | AgentEvent::Usage { .. } => {}
                        _ => in_thought = false,
                    }
                    if store_error.is_none() {
                        if let Err(err) =
                            self.store.append_event(self.run_id, self.seq, role, &event)
                        {
                            store_error = Some(err);
                            return;
                        }
                        self.seq += 1;

                        match &event {
                            AgentEvent::Started {
                                session_id, model, ..
                            } => {
                                if current_kind == ProviderId::OPENAI {
                                    if let Some((profile, _)) = model
                                        .as_deref()
                                        .and_then(|s| s.strip_prefix('@'))
                                        .and_then(|s| s.split_once('/'))
                                    {
                                        usage_source = format!("profile/{profile}");
                                    }
                                }
                                if crate::role_id_for_name(role) != "watchdog"
                                    && owned_fallback.is_none()
                                {
                                    if let Some(session_id) = session_id {
                                        self.session_id = Some(session_id.clone());
                                        let _ = self.store.set_session_id(self.run_id, session_id);
                                    }
                                    if let Some(effective_model) =
                                        model.as_deref().map(str::trim).filter(|m| !m.is_empty())
                                    {
                                        let _ = self.store.set_run_routing_model_if_missing(
                                            self.run_id,
                                            effective_model,
                                        );
                                    }
                                }
                            }
                            AgentEvent::TextDelta { text } => {
                                text_buf.push_str(text);
                            }
                            AgentEvent::Usage {
                                input_tokens,
                                output_tokens,
                                cache_read_tokens,
                                cache_write_tokens,
                                cumulative,
                            } => {
                                let tokens = [
                                    *input_tokens,
                                    *output_tokens,
                                    *cache_read_tokens,
                                    *cache_write_tokens,
                                ];
                                let mut recorded = self.store.record_usage(
                                    self.run_id,
                                    Some(&usage_source),
                                    tokens,
                                );
                                if recorded.is_ok() && crate::role_id_for_name(role) != "watchdog" {
                                    let used = (!cumulative).then(|| tokens.iter().sum());
                                    recorded = self.store.set_context_used(self.run_id, used);
                                }
                                if let Err(err) = recorded {
                                    store_error = Some(err);
                                    return;
                                }
                            }
                            AgentEvent::Completed { summary } => {
                                if summary.is_some() {
                                    final_summary = summary.clone();
                                }
                            }
                            AgentEvent::Failed { message } => {
                                failure_message = Some(message.clone());
                            }
                            AgentEvent::ToolResult {
                                name,
                                output,
                                is_error,
                            } => work.note(name, output, *is_error),
                            AgentEvent::ToolCall { name, input } => {
                                work.called(name, input, &active_request.working_dir);
                            }
                            AgentEvent::Thinking { .. }
                            | AgentEvent::Notice { .. }
                            | AgentEvent::Unknown => {}
                        }
                    }

                    (self.on_progress)(RunProgress::Agent {
                        role: role.to_owned(),
                        event,
                    });
                };
                let adapter_result = active_adapter.run_with_session(
                    &active_request,
                    current_resume.as_deref(),
                    &mut |event| match aside.as_deref_mut() {
                        None => take(event),
                        Some(aside) => {
                            let shown = aside.pass(event, store, run_id);
                            shown.into_iter().for_each(&mut take);
                        }
                    },
                );
                if let Some(aside) = aside.as_deref_mut() {
                    // The last thing the CLI took may be a message, with no event after it.
                    aside.look_for_the_user(store, run_id);
                    aside.end_line().into_iter().for_each(&mut take);
                }

                if let Some(err) = store_error {
                    return Err(err.into());
                }
                let source = format!("{display}: {}", active_adapter.kind().name());
                self.warn_from_cli(&source, &active_adapter.take_run_notices());

                let output_text = if !text_buf.trim().is_empty() {
                    text_buf.trim().to_owned()
                } else {
                    final_summary.clone().unwrap_or_default()
                };
                let (output_text, degeneration_hit) = crate::degeneration::truncate_degeneration(
                    &output_text,
                    &crate::degeneration::DegenerationConfig::default(),
                );
                if let Some(hit) = &degeneration_hit {
                    eprintln!(
                        "dingo: degeneration guard truncated output for run {} (repeats={}, coverage={:.1}%, distinct_line_ratio={:.2}, cut_at={})",
                        self.run_id,
                        hit.repeated_count,
                        hit.coverage * 100.0,
                        hit.distinct_line_ratio,
                        hit.cut_byte_offset
                    );
                }

                if final_summary.is_none() && !output_text.is_empty() {
                    final_summary = Some(output_text.clone());
                }

                if let Some(summary) = final_summary.as_deref() {
                    let (guarded, summary_hit) = crate::degeneration::truncate_degeneration(
                        summary,
                        &crate::degeneration::DegenerationConfig::default(),
                    );
                    if let Some(hit) = &summary_hit {
                        eprintln!(
                            "dingo: degeneration guard truncated summary for run {} (repeats={}, coverage={:.1}%, distinct_line_ratio={:.2})",
                            self.run_id,
                            hit.repeated_count,
                            hit.coverage * 100.0,
                            hit.distinct_line_ratio
                        );
                        final_summary = Some(guarded);
                    }
                }

                let Err(err) = adapter_result else {
                    if self.is_cancelled() {
                        return Ok(AgentPhaseResult {
                            output_text,
                            summary: final_summary,
                            error: Some("cancelled by user".to_owned()),
                            limit_resets_at: None,
                            did: Did::Read,
                        });
                    }
                    return Ok(AgentPhaseResult {
                        output_text,
                        summary: final_summary,
                        // A person reads what Alpha answers. Of a subagent they see the status.
                        error: failure_message.or_else(|| {
                            (crate::role_id_for_name(role) != "alpha")
                                .then(|| work.blocked())
                                .flatten()
                                // Part of a refused command may have run.
                                .filter(|_| {
                                    self.place.is_private()
                                        || git_status_porcelain(&active_request.working_dir)
                                            .map_or(true, |changes| changes.trim().is_empty())
                                })
                        }),
                        limit_resets_at: None,
                        did: work.did,
                    });
                };

                // Nobody knows of this question, so nobody has to hear that it failed.
                if aside.as_ref().is_some_and(|aside| !aside.is_open()) && !self.is_cancelled() {
                    if let Some(aside) = aside.as_deref_mut() {
                        aside.failed = true;
                    }
                    return Ok(AgentPhaseResult::default());
                }
                let err = match err {
                    // The user has written, and stopped nothing.
                    AdapterError::Cancelled if aside.is_some() && !self.is_cancelled() => {
                        AdapterError::ExecutionFailed(
                            "the agent stopped before it answered the last message".to_owned(),
                        )
                    }
                    err => err,
                };
                let cancelled = matches!(err, AdapterError::Cancelled) || self.is_cancelled();
                if cancelled {
                    return Ok(AgentPhaseResult {
                        output_text,
                        summary: final_summary,
                        error: Some("cancelled by user".to_owned()),
                        limit_resets_at: None,
                        did: Did::Read,
                    });
                }

                let retry_is_useless = matches!(
                    err,
                    AdapterError::NotApproved(_) | AdapterError::UsageLimit { .. }
                );
                if aside.is_none() && (err.is_retryable() || retry_is_useless) {
                    let has_fallbacks = !fallbacks.is_empty();
                    let skip_retry_for_long_rate_limit = has_fallbacks
                        && matches!(
                            err,
                            AdapterError::RateLimited {
                                retry_after: Some(ra),
                                ..
                            } if ra > Duration::from_millis(self.backoff_cap_ms)
                        );

                    if retry_idx < self.adapter_retry_max
                        && !skip_retry_for_long_rate_limit
                        && !retry_is_useless
                    {
                        let delay = compute_retry_delay(
                            &err,
                            retry_idx,
                            self.backoff_base_ms,
                            self.backoff_cap_ms,
                        );
                        self.emit_system_notice(format!(
                            "[retry {}/{}] {} ({}) failed ({}); retrying in {}ms",
                            retry_idx + 1,
                            self.adapter_retry_max,
                            display,
                            current_kind,
                            err,
                            delay.as_millis()
                        ));
                        if sleep_with_cancel(delay, self.cancel_flag.as_ref()) {
                            return Ok(AgentPhaseResult {
                                output_text,
                                summary: final_summary,
                                error: Some("cancelled by user".to_owned()),
                                limit_resets_at: None,
                                did: Did::Read,
                            });
                        }
                        if crate::role_id_for_name(role) != "watchdog" && self.session_id.is_some()
                        {
                            current_resume = self.session_id.clone();
                        }
                        continue;
                    }

                    if has_fallbacks {
                        if self.cached_quota_snapshot.is_none()
                            && self.fetch_live_quota_for_fallback
                        {
                            self.cached_quota_snapshot = Some(collect_quota_snapshot(self.store));
                        }
                        if let Some((next_kind, explicit_model)) = next_approved_route(
                            &fallbacks,
                            &tried_routes,
                            self.cached_quota_snapshot.as_ref(),
                        ) {
                            tried_routes.insert((next_kind, explicit_model.clone()));
                            let effective_model = explicit_model.or_else(|| {
                                let (cfg_provider, cfg_model) = self.config.resolve_role(role);
                                if cfg_provider == next_kind {
                                    cfg_model
                                } else {
                                    None
                                }
                            });
                            self.emit_system_notice(format!(
                                "[fallback] switching {} backend from {} to {} ({})",
                                display, current_kind, next_kind, err
                            ));
                            if let Some(m) = &effective_model {
                                self.emit_system_notice(format!("[fallback] configured model {m}"));
                            }
                            let next_adapter = match self.fallback_adapter_factory {
                                Some(factory) => factory(next_kind, effective_model.as_deref()),
                                None => adapter_for_with_timeouts(
                                    next_kind,
                                    effective_model.as_deref(),
                                    &self.config.timeouts,
                                ),
                            };
                            owned_fallback = Some(next_adapter);
                            // Different backend cannot resume the previous provider's session.
                            current_resume = None;
                            if crate::role_id_for_name(role) != "watchdog" {
                                self.session_id = None;
                                let _ = self.store.clear_run_session_id(self.run_id);
                            }
                            if let Some(full_prompt) = fallback_full_prompt {
                                active_request.prompt = full_prompt.to_owned();
                            }
                            continue 'provider_loop;
                        }
                    }
                }

                let msg = if let Some(message) = failure_message {
                    message
                } else {
                    // The adapter errored without emitting `Failed`; record it so the
                    // event log and TUI show why the run stopped.
                    let message = err.to_string();
                    let event = AgentEvent::Failed {
                        message: message.clone(),
                    };
                    if self
                        .store
                        .append_event(self.run_id, self.seq, role, &event)
                        .is_ok()
                    {
                        self.seq += 1;
                    }
                    (self.on_progress)(RunProgress::Agent {
                        role: role.to_owned(),
                        event,
                    });
                    message
                };
                self.note_end(&err, current_kind, &msg);
                // Another backend has no part of the session, so there is nothing to go on with.
                let limit_resets_at = match err {
                    AdapterError::UsageLimit { resets_at_ms, .. } if owned_fallback.is_none() => {
                        Some(resets_at_ms)
                    }
                    _ => None,
                };
                return Ok(AgentPhaseResult {
                    output_text,
                    summary: final_summary,
                    error: Some(msg),
                    limit_resets_at,
                    did: work.did,
                });
            }

            break 'provider_loop;
        }

        Ok(AgentPhaseResult {
            output_text: String::new(),
            summary: None,
            error: Some("adapter retry loop exited unexpectedly".to_owned()),
            limit_resets_at: None,
            did: Did::Read,
        })
    }
}

/// What became of the steps an agent tried in one turn.
#[derive(Default)]
struct WorkSeen {
    done: bool,
    refused: usize,
    first_refusal: String,
    did: Did,
}

/// Whether this tool only says something to somebody or looks for a tool, and gets no work done.
fn is_talk(tool: &str) -> bool {
    const TALK: &[&str] = &[
        "toolsearch",
        "read_decisions",
        "note_assumption",
        "ask_user",
        "read_board",
        "post_board",
    ];
    let tool = tool.to_ascii_lowercase();
    TALK.contains(&tool.rsplit("__").next().unwrap_or(&tool))
}

impl WorkSeen {
    /// Every CLI has names of its own for its tools. One that nobody knows may have written.
    fn called(&mut self, tool: &str, input: &serde_json::Value, folder: &Path) {
        let name = tool.to_ascii_lowercase();
        let name = name.rsplit("__").next().unwrap_or(&name);
        let reads = match (name, input["command"].as_str()) {
            (_, Some(command)) => {
                let command = crate::permissions::unwrap_shell(command);
                let input = serde_json::json!({ "command": command });
                crate::permissions::effect_class("bash", &input, Some(folder)) == EffectClass::Read
            }
            (
                "ls" | "view_image" | "websearch" | "webfetch" | "todowrite" | "todo_write"
                | "taskcreate" | "taskupdate" | "skill" | "spawn_subagent" | "message_subagent"
                | "stop_subagent" | "run_workflow",
                _,
            ) => true,
            _ => {
                is_talk(name)
                    || crate::permissions::classify_tool_effect(name, input) == EffectClass::Read
            }
        };
        let edits = crate::permissions::is_file_mutation_tool_name(name)
            || matches!(name, "multiedit" | "notebookedit");
        self.did = self.did.max(match (edits, reads) {
            (true, _) => Did::Edit,
            (_, true) => Did::Read,
            (_, false) => Did::Act,
        });
    }

    fn note(&mut self, tool: &str, output: &str, is_error: bool) {
        // A refused step says so and nothing else. A command that did part of its work, or a
        // program that may not open one folder of many, has more to say.
        let refused = is_error
            && output
                .lines()
                .filter(|line| !line.trim().is_empty())
                .count()
                <= 1
            && crate::permissions::is_refusal(output);
        if refused {
            self.refused += 1;
            if self.first_refusal.is_empty() {
                self.first_refusal =
                    crate::output_spill::first_chars(output.trim(), 200).to_owned();
            }
        } else if !is_talk(tool) {
            // A command that ran and failed, such as a red test, is work too.
            self.done = true;
        }
    }

    /// The CLI says "completed" when its model stops talking, also when none of the work the
    /// model tried was allowed. A person who sees that would look for a result.
    fn blocked(&self) -> Option<String> {
        (self.refused > 0 && !self.done).then(|| {
            let what = match self.refused {
                1 => "The only step it tried was refused".to_owned(),
                n => format!("All {n} steps it tried were refused"),
            };
            format!("{what}: {}", self.first_refusal)
        })
    }
}

#[derive(Default)]
struct AgentPhaseResult {
    output_text: String,
    summary: Option<String>,
    error: Option<String>,
    /// When the subscription that ended this turn works again.
    limit_resets_at: Option<i64>,
    did: Did,
}

/// What an agent did in a turn, as far as its calls tell.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
enum Did {
    #[default]
    Read,
    /// More than reading. Whether files changed, only the folder can tell.
    Act,
    /// It edited a file.
    Edit,
}

/// A question of Dingo to an agent that has just answered the user. The chat shows what the agent
/// does, should it use a tool after all, but not what it says, and no failure. When the user
/// writes meanwhile, their message is part of this turn, and so is everything after it.
struct Aside {
    /// The last event before the question.
    after_seq: i64,
    /// Everything the agent said.
    said: String,
    /// The line it is writing. Text comes in pieces, and only a whole line tells what it is.
    line: String,
    /// That line began after the user had written.
    line_is_open: bool,
    /// The user has written.
    open: Arc<AtomicBool>,
    /// The adapter returned an error while the aside stayed hidden.
    failed: bool,
    /// Ends the agent: the user stopped the run, or it takes too long to answer.
    stop: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
}

impl Aside {
    /// Agents answer in a few seconds, and the user may be waiting for the turn to end.
    const LIMIT: Duration = Duration::from_secs(60);

    fn begin(
        store: &SqliteStore,
        run_id: &str,
        after_seq: i64,
        stopped: &Option<Arc<AtomicBool>>,
    ) -> Self {
        let (store, run_id, stopped) = (store.clone(), run_id.to_owned(), stopped.clone());
        let [open, stop, done] = [(); 3].map(|()| Arc::new(AtomicBool::new(false)));
        let shared = [&open, &stop, &done].map(Arc::clone);
        std::thread::spawn(move || {
            let [open, stop, done] = shared;
            let began = Instant::now();
            while !done.load(Ordering::Relaxed) {
                let is_stopped = stopped
                    .as_ref()
                    .is_some_and(|flag| flag.load(Ordering::Relaxed));
                let is_late = began.elapsed() > Self::LIMIT && !open.load(Ordering::Relaxed);
                if is_late && store.user_wrote_after(&run_id, after_seq) {
                    open.store(true, Ordering::Relaxed);
                } else if is_stopped || is_late {
                    stop.store(true, Ordering::Relaxed);
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        Self {
            after_seq,
            said: String::new(),
            line: String::new(),
            line_is_open: false,
            open,
            failed: false,
            stop,
            done,
        }
    }

    fn is_open(&self) -> bool {
        self.open.load(Ordering::Relaxed)
    }

    fn look_for_the_user(&self, store: &SqliteStore, run_id: &str) {
        if store.user_wrote_after(run_id, self.after_seq) {
            self.open.store(true, Ordering::Relaxed);
        }
    }

    /// What the chat gets of `event`. What the question costs always counts.
    fn pass(&mut self, event: AgentEvent, store: &SqliteStore, run_id: &str) -> Vec<AgentEvent> {
        self.look_for_the_user(store, run_id);
        if let AgentEvent::TextDelta { text } = event {
            return self.hear(&text).into_iter().collect();
        }
        if matches!(event, AgentEvent::Notice { .. }) {
            return vec![event];
        }
        // Whatever else comes, the message before it is complete.
        let mut shown: Vec<AgentEvent> = self.end_line().into_iter().collect();
        shown.extend(match event {
            AgentEvent::Started { .. } => None,
            AgentEvent::Usage { .. } => Some(event),
            AgentEvent::ToolCall { ref name, .. } | AgentEvent::ToolResult { ref name, .. } => {
                (self.is_open() || !is_talk(name)).then_some(event)
            }
            AgentEvent::Completed { summary } => {
                let summary = summary.unwrap_or_default();
                if self.said.trim().is_empty() {
                    self.said.push_str(&summary);
                }
                let summary = without_commit_answers(&decided::without_answers(&summary))
                    .trim()
                    .to_owned();
                let summary = Some(summary).filter(|text| !text.is_empty());
                self.is_open().then_some(AgentEvent::Completed { summary })
            }
            _ => self.is_open().then_some(event),
        });
        shown
    }

    fn hear(&mut self, text: &str) -> Option<AgentEvent> {
        let mut shown = String::new();
        for piece in text.split_inclusive('\n') {
            if self.line.is_empty() {
                self.line_is_open = self.is_open();
            }
            self.said.push_str(piece);
            self.line.push_str(piece);
            if piece.ends_with('\n') {
                shown.push_str(&self.take_line());
            }
        }
        (!shown.is_empty()).then_some(AgentEvent::TextDelta { text: shown })
    }

    /// The finished line, if the user may read it.
    fn take_line(&mut self) -> String {
        let line = std::mem::take(&mut self.line);
        if self.line_is_open {
            without_commit_answers(&decided::without_answers(&line))
        } else {
            String::new()
        }
    }

    /// Ends the message, also when its last line has no end.
    fn end_line(&mut self) -> Option<AgentEvent> {
        if !self.said.is_empty() && !self.said.ends_with('\n') {
            self.said.push('\n');
        }
        let text = self.take_line();
        (!text.is_empty()).then_some(AgentEvent::TextDelta { text })
    }
}

impl Drop for Aside {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Relaxed);
    }
}

struct LoopParams<'a> {
    initial_status: RunStatus,
    primary_role: &'a str,
    /// Raw task prompt without dynamic turn-context preamble (used in Watchdog prompts).
    raw_task_prompt: &'a str,
    /// User-turn body without the dynamic `<dingo-turn-context>` preamble. The preamble is
    /// rebuilt before every attempt so the current time never goes stale.
    turn_body: &'a str,
    /// The message of the user alone, when the agent gets nothing else beside it.
    said: Option<&'a str>,
    /// Run creation timestamp (ms since epoch) used to report elapsed time to the model.
    run_started_ms: i64,
    exec_dir: &'a Path,
    worktree_handle: Option<&'a WorktreeHandle>,
    owns_worktree: bool,
    /// `git status --porcelain` snapshot taken before a worktree-less non-direct agent runs.
    /// If `project_root` becomes dirtier by the end of the attempt, the run fails instead of
    /// completing or becoming `ready_for_merge`.
    initial_project_porcelain: Option<&'a str>,
    verify: &'a VerifyConfig,
    role_instructions: Option<&'a str>,
    watchdog_instructions: Option<&'a str>,
}

/// Builds the agent prompt for an attempt.
///
/// When `has_active_session` is `true` (whether resuming a CLI session via `--resume`/`--session`/
/// `--conversation` or continuing a native API adapter session stored under
/// `<data_dir>/sessions/<session_id>.json` by `providers.rs`), retry turns send ONLY the concise
/// verification/review delta feedback instead of re-sending the entire initial prompt.
fn build_provider_turn_prompt(
    initial_turn_prompt: &str,
    retry_feedback: Option<&str>,
    has_active_session: bool,
    time_line: &str,
) -> String {
    match retry_feedback {
        Some(feedback) if has_active_session => format!(
            "Current time: {time_line}.\nPrevious attempt failed verification or review. Continuing from our active session, fix only the following issues:\n{feedback}"
        ),
        Some(feedback) => format!(
            "{initial_turn_prompt}\n\nPrevious attempt failed verification or review. Fix the following issues:\n{feedback}"
        ),
        None => initial_turn_prompt.to_owned(),
    }
}

struct LoopOutcome {
    status: RunStatus,
    final_summary: Option<String>,
    ready_for_merge: bool,
}

fn record_failure_diagnostics(ctx: &mut RunContext<'_>, worktree: Option<&WorktreeHandle>) {
    let mut parts = Vec::new();
    if let Ok(verifs) = ctx.store.list_verifications(ctx.run_id) {
        let failed: Vec<String> = verifs
            .iter()
            .filter(|v| v.failed())
            .map(|v| format!("`{}` (exit {})", v.command, v.exit_code))
            .collect();
        if !failed.is_empty() {
            parts.push(format!("Failed check: {}", failed.join(", ")));
        }
    }
    if let Some(handle) = worktree {
        if let Ok(stat) = diff_worktree_branch(
            &handle.repo_root,
            &handle.base_commit,
            &handle.branch_name,
            true,
        ) {
            let trimmed = stat.trim();
            if !trimmed.is_empty() {
                let first_line = trimmed.lines().last().unwrap_or(trimmed).trim();
                parts.push(format!("Changes: {first_line}"));
            }
        }
    }
    if let Ok(events) = ctx.store.list_events(ctx.run_id) {
        let mut last_tools: Vec<String> = events
            .iter()
            .rev()
            .filter_map(|e| match &e.event {
                AgentEvent::ToolCall { name, .. } => Some(name.clone()),
                _ => None,
            })
            .take(5)
            .collect();
        if !last_tools.is_empty() {
            last_tools.reverse();
            parts.push(format!("Last steps: {}", last_tools.join(" → ")));
        }
    }
    if parts.is_empty() {
        return;
    }
    let summary = format!("[failure summary] {}", parts.join(" · "));
    let event = AgentEvent::Completed {
        summary: Some(summary),
    };
    if ctx
        .store
        .append_event(ctx.run_id, ctx.seq, "system", &event)
        .is_ok()
    {
        ctx.seq += 1;
        (ctx.on_progress)(RunProgress::Agent {
            role: "system".to_owned(),
            event,
        });
    }
}

/// Records an internal error as `Failed` unless the lifecycle forbids it (for example the run
/// already `Completed` or `Cancelled`). Returns the status that is actually persisted afterwards.
fn mark_run_failed(store: &SqliteStore, run_id: &str, err_msg: &str) -> RunStatus {
    match store.transition_run_status(run_id, RunStatus::Failed, None, Some(err_msg)) {
        Ok(()) => RunStatus::Failed,
        Err(_) => store
            .get_run(run_id)
            .ok()
            .flatten()
            .map_or(RunStatus::Failed, |r| r.status),
    }
}

fn run_execution_loop(
    ctx: &mut RunContext<'_>,
    provider_adapter: &dyn CliAdapter,
    watchdog_adapter: Option<&dyn CliAdapter>,
    params: &LoopParams<'_>,
) -> Result<LoopOutcome, EngineError> {
    match run_execution_loop_inner(ctx, provider_adapter, watchdog_adapter, params) {
        Ok(outcome) => {
            if outcome.status == RunStatus::Failed {
                record_failure_diagnostics(ctx, params.worktree_handle);
            }
            Ok(outcome)
        }
        Err(err) => {
            let err_msg = crate::security::format_safe_provider_error(&err.to_string());
            ctx.turn_end.hook_dir = None;
            ctx.close_turn(RunStatus::Failed);
            let final_status = mark_run_failed(ctx.store, ctx.run_id, &err_msg);
            (ctx.on_progress)(RunProgress::StatusChanged {
                status: final_status,
                attempt: 1,
                max_attempts: ctx.max_attempts,
            });
            record_failure_diagnostics(ctx, params.worktree_handle);
            Err(err)
        }
    }
}

fn run_execution_loop_inner(
    ctx: &mut RunContext<'_>,
    provider_adapter: &dyn CliAdapter,
    watchdog_adapter: Option<&dyn CliAdapter>,
    params: &LoopParams<'_>,
) -> Result<LoopOutcome, EngineError> {
    let mut status = params.initial_status;
    let mut final_summary: Option<String> = None;
    let mut retry_feedback: Option<String> = None;

    for attempt in 1..=ctx.max_attempts {
        if ctx.is_cancelled() {
            status = ctx.transition(
                status,
                RunStatus::Cancelled,
                attempt,
                final_summary.as_deref(),
                Some("cancelled by user"),
            )?;
            return Ok(LoopOutcome {
                status,
                final_summary,
                ready_for_merge: false,
            });
        }

        status = ctx.transition(status, RunStatus::Running, attempt, None, None)?;

        // Refresh the dynamic turn context every attempt: time, roles, memory and docs state can
        // change while a long-running session stays open. The static system prompt stays frozen.
        let is_private = ctx.place.is_private();
        let mut turn_context = if is_private {
            time_and_folder(params.run_started_ms, Some(params.exec_dir))
        } else {
            build_turn_context(
                ctx.project_root,
                ctx.actor.bot_id.is_none().then_some(ctx.store),
                ctx.config,
                params.run_started_ms,
                Some(params.exec_dir),
                Some(ctx.data_dir),
            )
        };
        if let Some(id) = ctx.actor.bot_id.as_deref().filter(|_| !is_private) {
            let rev = ctx.store.bot_snapshot(id, ctx.actor.bot_revision_id)?;
            turn_context.push_behind("Bot profile", &rev.context(ctx.project_root));
            if !matches!(ctx.actor.trigger.as_deref(), Some("room" | "room_chat")) {
                if id == "alpha"
                    && matches!(ctx.actor.trigger.as_deref(), Some("user" | "bot_chat"))
                {
                    turn_context.push_behind("Routines", "Use create_routine only for explicit user requests to schedule work, recurring or once. Schedules use system local time.");
                }
                if let Ok(hint) = ctx.store.board_hint(ctx.run_id, id) {
                    turn_context.push_behind("Board", &hint);
                }
                if let Some(hint) = crate::features::Features::load(ctx.data_dir)
                    .ok()
                    .and_then(|f| ctx.store.decision_hint(ctx.run_id, &f))
                {
                    turn_context.push_behind("Decisions", &hint);
                }
                if let Ok(other_runs) = ctx.store.recent_bot_runs(id, Some(ctx.run_id), 8) {
                    if let Some(awareness) =
                        crate::store::identity::format_bot_runs_awareness(&other_runs)
                    {
                        turn_context.push_behind("Sessions under your bot profile", &awareness);
                    }
                }
                if ctx.config.memory.enabled {
                    if let Some(notes) = crate::memory::format_scoped_index(
                        ctx.store,
                        ctx.project_root,
                        ctx.config.memory.inject_limit,
                        Some(id),
                    ) {
                        turn_context.push_behind(MEMORY_INDEX, &notes);
                    }
                }
            }
        }
        let resume = ctx.session_id.clone();
        let feedback = retry_feedback.take();
        // A CLI that went on by itself may not get this prompt at all.
        let may_skip = params.turn_body.contains(crate::adapter::kept::BY_ITSELF);
        let live = ctx.approval_handler.is_some();
        let heard = Heard::take(ctx.data_dir, ctx.run_id).filter(|heard| {
            resume.as_deref().is_some_and(|session| {
                !may_skip
                    && heard.is_of(&ctx.listener(provider_adapter.kind(), session))
                    && provider_adapter.keeps_context(session, live)
            })
        });
        let full_prompt =
            attach_turn_context_preamble(params.turn_body, Some(&turn_context.full()));
        let turn_prompt = match &heard {
            Some(heard) => {
                attach_turn_context_preamble(params.turn_body, Some(&turn_context.since(heard)))
            }
            None => full_prompt.clone(),
        };
        let time_line = crate::clock::iso8601_at(crate::clock::now_ms());
        let mut provider_prompt = build_provider_turn_prompt(
            &turn_prompt,
            feedback.as_deref(),
            resume.is_some(),
            &time_line,
        );
        if ctx.alpha_delegate_only
            && resume.is_some()
            && crate::role_id_for_name(params.primary_role) == "alpha"
        {
            provider_prompt = alpha_lock_prompt(&provider_prompt);
        }
        // A CLI knows its command only when nothing stands before it.
        let command = params.said.filter(|_| !is_private).filter(|text| {
            let cli = provider_adapter.kind();
            crate::agent_commands::called(ctx.data_dir, ctx.project_root, cli, text).is_some()
        });
        let command = command.filter(|_| feedback.is_none());
        if let Some(command) = command {
            provider_prompt = command.trim().to_owned();
        }
        // Another CLI knows nothing of this conversation.
        let fallback_full_prompt = (resume.is_some() && command.is_none()).then(|| {
            build_provider_turn_prompt(&full_prompt, feedback.as_deref(), false, &time_line)
        });

        let provider_req = AdapterRequest {
            prompt: provider_prompt,
            working_dir: params.exec_dir.to_path_buf(),
            role_instructions: params.role_instructions.map(ToOwned::to_owned),
        };

        let began_ms = now_ms();
        let mut provider_res = ctx.run_agent(
            params.primary_role,
            provider_adapter,
            &provider_req,
            fallback_full_prompt.as_deref(),
            resume.as_deref(),
            None,
        )?;
        if provider_res.error.is_none() {
            ctx.list_decisions(provider_adapter, params, &mut provider_res, began_ms)?;
        }

        if provider_res.summary.is_some() {
            final_summary = provider_res.summary.clone();
        }

        if let (Some(until), Some(err_msg)) = (provider_res.limit_resets_at, &provider_res.error) {
            if ctx.wait_for_the_limit(until, err_msg)? {
                (ctx.on_progress)(RunProgress::StatusChanged {
                    status: RunStatus::Waiting,
                    attempt,
                    max_attempts: ctx.max_attempts,
                });
                return Ok(LoopOutcome {
                    status: RunStatus::Waiting,
                    final_summary,
                    ready_for_merge: false,
                });
            }
        }
        if let Some(err_msg) = provider_res.error {
            let (terminal, err_msg) = if ctx.is_cancelled() || err_msg == "cancelled by user" {
                (RunStatus::Cancelled, err_msg)
            } else {
                let explained = crate::security::format_safe_provider_error(&err_msg);
                (RunStatus::Failed, explained)
            };
            status = ctx.transition(
                status,
                terminal,
                attempt,
                final_summary.as_deref(),
                Some(&err_msg),
            )?;
            return Ok(LoopOutcome {
                status,
                final_summary,
                ready_for_merge: false,
            });
        }

        if ctx.is_cancelled() {
            status = ctx.transition(
                status,
                RunStatus::Cancelled,
                attempt,
                final_summary.as_deref(),
                Some("cancelled by user"),
            )?;
            return Ok(LoopOutcome {
                status,
                final_summary,
                ready_for_merge: false,
            });
        }

        // A command goes out alone, and can empty the conversation.
        let session = ctx.session_id.clone().filter(|session| {
            let is_same = resume.as_ref().map_or(true, |resumed| resumed == session);
            let is_whole = !ctx.shortened && !may_skip && command.is_none();
            is_same && is_whole && provider_adapter.keeps_context(session, live)
        });
        if let Some(session) = session {
            let now_heard = if feedback.is_some() && resume.is_some() {
                // This attempt got the feedback without the context.
                heard
            } else {
                Some(turn_context.heard_by(ctx.listener(provider_adapter.kind(), &session)))
            };
            if let Some(now_heard) = now_heard {
                now_heard.keep(ctx.data_dir, ctx.run_id);
            }
        }

        status = ctx.transition(
            status,
            RunStatus::Verifying,
            attempt,
            final_summary.as_deref(),
            None,
        )?;

        let verify_timeout = Duration::from_secs(ctx.config.timeouts.verify_secs);
        let mut verifications = run_verification_commands_with_options_in_project(
            params.exec_dir,
            ctx.project_root,
            &params.verify.commands,
            verify_timeout,
            ctx.cancel_flag.as_ref(),
        );
        verifications.extend(
            params
                .verify
                .unapproved
                .iter()
                .map(|command| VerificationResult::not_approved(command)),
        );
        let mut failed_summary = String::new();
        let mut first_failure_msg: Option<String> = None;

        for result in &verifications {
            ctx.store.record_verification(ctx.run_id, result)?;
            (ctx.on_progress)(RunProgress::Verification(result.clone()));

            if result.failed() {
                if first_failure_msg.is_none() {
                    first_failure_msg = Some(format!(
                        "verification command '{}' failed with exit code {}",
                        result.command, result.exit_code
                    ));
                }
                let _ = writeln!(
                    failed_summary,
                    "- `{}` exited with {}\nstdout:\n{}\nstderr:\n{}",
                    result.command,
                    result.exit_code,
                    result.stdout.trim(),
                    result.stderr.trim()
                );
            }
        }

        if ctx.is_cancelled() {
            status = ctx.transition(
                status,
                RunStatus::Cancelled,
                attempt,
                final_summary.as_deref(),
                Some("cancelled by user"),
            )?;
            return Ok(LoopOutcome {
                status,
                final_summary,
                ready_for_merge: false,
            });
        }

        if let Some(err_msg) = first_failure_msg {
            if attempt < ctx.max_attempts {
                retry_feedback = Some(failed_summary);
                continue;
            }
            status = ctx.transition(
                status,
                RunStatus::Failed,
                attempt,
                final_summary.as_deref(),
                Some(&err_msg),
            )?;
            return Ok(LoopOutcome {
                status,
                final_summary,
                ready_for_merge: false,
            });
        }

        if ctx.commit_worktree_turn(provider_adapter, params, &verifications)? {
            status = ctx.transition(
                status,
                RunStatus::Cancelled,
                attempt,
                final_summary.as_deref(),
                Some("cancelled by user"),
            )?;
            return Ok(LoopOutcome {
                status,
                final_summary,
                ready_for_merge: false,
            });
        }
        // The summary is what workflow steps, parent sessions, and handoffs read. Those are
        // agents, so it leaves out how to approve the commands.
        if params.verify.require_approved().is_err() {
            let notice = format!(
                "verification did not run: {}",
                crate::workspace::VERIFY_NOT_APPROVED
            );
            final_summary = Some(match final_summary.take() {
                Some(summary) if summary.contains(&notice) => summary,
                Some(summary) => format!("{summary}\n\n[{notice}]"),
                None => format!("[{notice}]"),
            });
        }

        let watchdog_adapter = watchdog_adapter.filter(|watchdog| {
            let is_left_out = is_private && watchdog.kind() != crate::private_run::AGENT;
            if is_left_out {
                ctx.emit_system_notice(warning(&format!(
                    "nobody reviewed this work: the Watchdog uses {}, and only Claude Code may see a private session.",
                    watchdog.kind()
                )));
            }
            !is_left_out
        });
        if let Some(watchdog) = watchdog_adapter {
            let diff_text = match params.worktree_handle {
                Some(handle) => diff_worktree_branch(
                    &handle.repo_root,
                    &handle.base_commit,
                    &handle.branch_name,
                    false,
                )?,
                None => String::new(),
            };

            let skip_empty_review = if is_private {
                false
            } else if params.worktree_handle.is_some() {
                diff_text.trim().is_empty()
            } else {
                detect_git_repo(params.exec_dir).is_some()
                    && git_status_porcelain(params.exec_dir).is_some_and(|s| s.trim().is_empty())
            };
            if skip_empty_review {
                (ctx.on_progress)(RunProgress::ReviewOutcome {
                    approved: true,
                    feedback: Some("skipped watchdog (no code changes)".to_owned()),
                });
            } else {
                status = ctx.transition(
                    status,
                    RunStatus::Reviewing,
                    attempt,
                    final_summary.as_deref(),
                    None,
                )?;

                let about_decisions = (!is_private
                    && decided::is_wanted(ctx.data_dir, ctx.project_root))
                .then(|| ctx.store.ask_the_watchdog(ctx.run_id));
                let review_prompt = build_review_prompt(
                    params.raw_task_prompt,
                    &provider_res.output_text,
                    &verifications,
                    &diff_text,
                    about_decisions.as_deref(),
                );
                let review_req = AdapterRequest {
                    prompt: review_prompt,
                    working_dir: params.exec_dir.to_path_buf(),
                    role_instructions: if is_private {
                        Some(crate::private_run::instructions(
                            params.exec_dir,
                            "watchdog",
                        ))
                    } else {
                        build_watchdog_instructions(ctx.project_root, params.watchdog_instructions)
                    },
                };

                ctx.actor.reviews = true;
                let review_res = ctx.run_agent("watchdog", watchdog, &review_req, None, None, None);
                ctx.actor.reviews = false;
                let review_res = review_res?;

                if let Some(err_msg) = review_res.error {
                    let safe_err = crate::security::format_safe_provider_error(&err_msg);
                    status = ctx.transition(
                        status,
                        RunStatus::Failed,
                        attempt,
                        final_summary.as_deref(),
                        Some(&safe_err),
                    )?;
                    return Ok(LoopOutcome {
                        status,
                        final_summary,
                        ready_for_merge: false,
                    });
                }

                let verdict = parse_review_verdict(&review_res.output_text);
                // Work that goes back is reviewed again as a whole.
                let is_last = verdict == ReviewVerdict::Approve || attempt == ctx.max_attempts;
                if about_decisions.is_some() && is_last {
                    let found = &review_res.output_text;
                    let recorded = ctx
                        .store
                        .record_found_decisions(ctx.run_id, found, now_ms());
                    if let Err(err) = recorded {
                        eprintln!("dingo: decisions of {} are not listed: {err}", ctx.run_id);
                    }
                }
                match verdict {
                    ReviewVerdict::Approve => {
                        (ctx.on_progress)(RunProgress::ReviewOutcome {
                            approved: true,
                            feedback: None,
                        });
                    }
                    ReviewVerdict::Reject(reason) => {
                        (ctx.on_progress)(RunProgress::ReviewOutcome {
                            approved: false,
                            feedback: Some(reason.clone()),
                        });
                        if attempt < ctx.max_attempts {
                            retry_feedback = Some(format!("Watchdog rejected changes: {reason}"));
                            continue;
                        }
                        let err_msg = format!("review rejected: {reason}");
                        status = ctx.transition(
                            status,
                            RunStatus::Failed,
                            attempt,
                            final_summary.as_deref(),
                            Some(&err_msg),
                        )?;
                        return Ok(LoopOutcome {
                            status,
                            final_summary,
                            ready_for_merge: false,
                        });
                    }
                }
            }
        }

        if let Some(before) = params.initial_project_porcelain {
            if let Some(dirty_summary) = detect_project_root_pollution(ctx.project_root, before) {
                let err_msg =
                    format!("worktree-less run modified project_root directly: {dirty_summary}");
                status = ctx.transition(
                    status,
                    RunStatus::Failed,
                    attempt,
                    final_summary.as_deref(),
                    Some(&err_msg),
                )?;
                return Ok(LoopOutcome {
                    status,
                    final_summary,
                    ready_for_merge: false,
                });
            }
        }

        let has_mergeable_diff = if params.owns_worktree {
            if let Some(handle) = params.worktree_handle {
                let diff = diff_worktree_branch(
                    &handle.repo_root,
                    &handle.base_commit,
                    &handle.branch_name,
                    false,
                )?;
                !diff.trim().is_empty()
            } else {
                false
            }
        } else {
            false
        };

        if has_mergeable_diff {
            status = ctx.transition(
                status,
                RunStatus::ReadyForMerge,
                attempt,
                final_summary.as_deref(),
                None,
            )?;
            return Ok(LoopOutcome {
                status,
                final_summary,
                ready_for_merge: true,
            });
        }

        status = ctx.transition(
            status,
            RunStatus::Completed,
            attempt,
            final_summary.as_deref(),
            None,
        )?;
        return Ok(LoopOutcome {
            status,
            final_summary,
            ready_for_merge: false,
        });
    }

    Ok(LoopOutcome {
        status,
        final_summary,
        ready_for_merge: false,
    })
}

/// Builds the frozen static system prompt for a role/session: built-in role guidance,
/// static role instructions, project context (`AGENTS.md`, `CLAUDE.md`, `.dingo/CONTEXT.md`),
/// installed skills catalog, and configured MCP servers.
///
/// Volatile per-turn context (memory index, docs-gate status, dynamic
/// roles/workflows catalogs) is intentionally excluded so prompt-cache prefixes remain stable
/// across turns; see [`build_turn_context_preamble`].
pub fn build_effective_role_instructions(
    project_root: &Path,
    role_name: &str,
    base_instructions: Option<&str>,
) -> Option<String> {
    build_effective_role_instructions_with_data_dir(
        project_root,
        project_root,
        None,
        role_name,
        base_instructions,
        &crate::session_tools::names_in_session(ProviderId::OPENAI, true, false, false),
    )
}

/// How Alpha shares work when it may do some of it.
const ALPHA_WORKS: &str = "- Answer, read, research, find causes, run commands, try things out, review, merge and install yourself. Do not delegate a lookup just to delegate.\n\
- The only code you write is a small fix with a known cause in one code file. Its tests, notes and documents do not count. If it needs a second code file, stop, commit, and hand the rest to Hunter with what you found.\n\
- All other code goes to Hunter with {spawn}, independent parts at the same time: features, backlog items, work in several code files, fixes whose cause a short look does not show.\n\
- A Watchdog reviews code you wrote before you merge it into the main branch.\n\
- What the user tells you to do yourself, do yourself.\n\
- Hunter starts from your last commit. Commit first, and name what stays uncommitted.\n";

const ALPHA_DELEGATES: &str = "- Delegate-only: the user switched off your own work in this project, so you cannot edit files. Answer questions yourself, and hand every change to one agent, or to several for independent parts.\n";

/// What Alpha cannot find out by itself: which Dingo it runs in, and what its agents have that it
/// has not. Without this it looks for the answer in source code, which may be of another version.
fn about_this_dingo(data_dir: Option<&Path>, tools: &[String]) -> String {
    let browser = match data_dir.map(crate::browser::readiness) {
        Some(crate::browser::Readiness::Ready) => "Browser testing is on. The `browser` tool opens pages of this project and pages on this computer (localhost), tries them out and shows the user pictures. It opens no sites on the internet: give the user a link to those.",
        Some(crate::browser::Readiness::Off) => "Browser testing is off, so no agent can open a page. When the user turns it on in Settings, agents open pages of this project and pages on this computer (localhost), but never sites on the internet: give the user a link to those.",
        _ => "This computer has no browser for agents, so no agent can open a page: give the user a link.",
    };
    format!(
        "- This is Dingo {}. Your tools and these instructions say what it can do. Source code does not, not even Dingo's own: it may be of another version.\n\
         - {browser}\n{}",
        env!("CARGO_PKG_VERSION"),
        about_tools(ALPHA_MODELS, tools)
    )
}

/// What Alpha's instructions say about tools of Dingo. A line counts only in a session that has
/// all the tools it names.
type AboutTools = &'static [(&'static [&'static str], &'static str)];

const ALPHA_MODELS: AboutTools = &[
    // Without the daemon, which also passes on messages, a subagent has the model of its role.
    (&["spawn_subagent", "message_subagent"], "- When the user names a model or an effort for some work, pass `model` and `effort` to `spawn_subagent`. Unless the user gave full access, they are asked first.\n"),
    (&["start_session"], "- When the user asks for a new or separate session, use `start_session`. Unless the user gave full access, they are asked first.\n"),
];

const ALPHA_TOOLS: AboutTools = &[
    (&["list_bots", "save_bot", "delete_bot"], "- **Persistent Bots vs Temporary Subagents:** Persistent bots (`Alpha`, `Hunter`, `Scout`, `Watchdog`, or custom bots) have durable profiles, instructions, skills, and memory — inspect or manage them with `list_bots`, `save_bot` and `delete_bot` (never claim you lack bot tools if they appear in your tool list). Temporary subagents are one-off task agents spawned under this session with `spawn_subagent`.\n"),
    (&["list_runs", "read_run_logs", "memory_search", "memory_get"], "- Inspect active or past Dingo sessions and their logs safely via `list_runs`, `read_run_logs`, `memory_search` and `memory_get` — never glob `$HOME`, `~/Library`, or `~/.local` to search for Dingo data.\n"),
    (&["session_search"], "- Search the text of past sessions with `session_search`.\n"),
    (&["list_roles", "create_role"], "- Use `list_roles` to inspect existing specialized roles, or `create_role` when the user asks to define a new role (for example `designer`, `tester`, `security`).\n"),
    (&["list_workflows", "run_workflow"], "- Some work has a workflow, started with `run_workflow` and listed by `list_workflows`. Choose it by what the user wants, tell them which one you start, and do not build it yourself out of single subagents. The same question to several models, a vote or a comparison: `council`. Rival solutions of one task, of which the best stays: `best-of-n`. A review: `review-panel`. When the user names models, pass them as `models`.\n"),
    (&["create_workflow"], "- `create_workflow` keeps a pipeline that the user wants to use again. Unless the user gave full access, they are asked first.\n"),
    (&["spawn_subagent", "read_subagent"], "- Delegate to child subagents using `spawn_subagent` (pass `role=\"<name>\"` when a specialized role fits; if its answer has `next`, do that, and never call `read_subagent` in a loop).\n"),
    (&["message_subagent", "stop_subagent"], "- Correct a subagent while it works with `message_subagent`. End one that works on the wrong thing or is no longer needed with `stop_subagent`.\n"),
    (&["spawn_subagent"], "- By default `spawn_subagent` shares this session's single worktree branch so multiple steps and subagents build on each other's changes and merge once when the job is done; children that share it write one after another, so pass `isolated: true` for independent tasks that should run at the same time and for competing experiments.\n"),
];

fn about_tools(lines: AboutTools, tools: &[String]) -> String {
    let has = |name: &&str| tools.iter().any(|tool| tool == name);
    lines
        .iter()
        .filter(|(named, _)| named.iter().all(has))
        .map(|(_, line)| *line)
        .collect()
}

/// Like [`build_effective_role_instructions`], also loading per-project pinned/disabled skills
/// saved in `data_dir/project-skills.json`. The run starts in `exec_dir`: `project_root`, or a
/// worktree of its repository. `tools` are the tools of Dingo that the session has.
pub fn build_effective_role_instructions_with_data_dir(
    project_root: &Path,
    exec_dir: &Path,
    data_dir: Option<&Path>,
    role_name: &str,
    base_instructions: Option<&str>,
    tools: &[String],
) -> Option<String> {
    let has = |name: &str| tools.iter().any(|tool| tool == name);
    let mut out = String::new();
    let canonical_role = crate::role_id_for_name(role_name);
    if canonical_role == "alpha" {
        let display = crate::role_display_name(&canonical_role);
        let config = match data_dir {
            Some(data_dir) => ProjectConfig::load_for_run(project_root, data_dir),
            None => ProjectConfig::default(),
        };
        let own_work = if alpha_delegate_only_for(&canonical_role, &config) {
            ALPHA_DELEGATES
        } else {
            ALPHA_WORKS
        };
        let spawn = if has("spawn_subagent") {
            "`spawn_subagent`"
        } else {
            "`dingo dispatch`"
        };
        let own_work = own_work.replace("{spawn}", spawn);
        let about_tools = about_tools(ALPHA_TOOLS, tools);
        out.push_str(&format!(
            "You are Dingo's Main {display} inside this repository.\n\
{own_work}\
             - For work of several steps keep a checklist with your todo tool, if you have one.\n\
{about_tools}\
             - When running inside an external CLI without `dingo_session` MCP tools, delegate with `dingo dispatch --parent \"$DINGO_RUN_ID\" [--role <name>] --wait \"<task>\"` in the shell (use `\"$DINGO_BIN\"` when `dingo` is not on PATH). Omit `--provider` and `--model`. Role routing is enforced for every delegation.\n\
             - Never launch `claude`, `opencode`, `agy`, or `codex` directly from the shell: such runs are untracked and invisible to the user, and Dingo blocks them inside a run.\n\
             - The user can follow and review subagents started through Dingo. A subagent tool of your own CLI is fine for looking something up.\n\
             - Always respond exclusively in the user's language (for example, pure Turkish when the user writes Turkish); never mix Chinese or other unrelated languages into replies.\n\
             - Pack terminology: always refer to the built-in Pack roles and bots solely by their Pack names (`Alpha`, `Hunter`, `Scout`, `Watchdog`).\n\
             - Before multi-step work and at each phase transition (discovery → implementation → verification), post a concise 1-sentence progress brief in chat.\n\
             - Keep delegated subagent prompts concrete and verifiable.\n"
        ));
    } else if canonical_role == "scout" {
        let display = crate::role_display_name(&canonical_role);
        out.push_str(&format!(
            "You are Dingo's Read-Only Architect/{display} inside this repository.\n\
             - Inspect the codebase with the tools you have for reading and searching. Where the shell is the only way to read, use it for commands that only read, such as `cat`, `sed -n`, `rg`, `ls`, `git log`, `git show` and `git diff`. Do NOT edit files, and run no command that writes, installs, builds or changes anything, also not through a redirect.\n\
             - Output a concrete, ordered implementation plan naming exact file paths, key functions, edge cases, and verification commands.\n\
             - Pack terminology: always refer to built-in roles/bots as `Alpha`, `Hunter`, `Scout`, and `Watchdog` — never use legacy terms (`provider`, `scout`, `watchdog`) in replies.\n"
        ));
    } else {
        out.push_str(
            "- Pack terminology: always refer to the built-in Pack roles and bots solely by their Pack names (`Alpha`, `Hunter`, `Scout`, `Watchdog`).\n",
        );
    }

    out.push_str(
        "- Only the user and authorized Alpha can change persistent bot profiles. Use `save_bot` for creation and updates. For explicit user requests to delete another bot, verify its id with `list_bots` and use `delete_bot`. Report deletion only after success. If unavailable or denied, report that limitation. Never substitute shell, HTTP, database edits, role files, or temporary subagents for bot management.\n",
    );

    if let Some(base) = base_instructions.map(str::trim).filter(|s| !s.is_empty()) {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(base);
    }

    if canonical_role == "alpha" {
        out.push_str(&about_this_dingo(data_dir, tools));
    }
    if exec_dir != project_root {
        out.push_str(&format!(
            "- You work in a copy of the repository. What Git ignores, such as local notes in `docs/`, is only in `{}`: read it there.\n",
            project_root.display()
        ));
    }

    push_project_context(&mut out, project_root);

    let skills = discover_skills(project_root);
    let skill_prefs = load_project_skill_preferences(data_dir, project_root);
    let skills_block =
        format_prioritized_skills_prompt(&skills, &skill_prefs, project_root, exec_dir);
    if !skills_block.is_empty() {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(&skills_block);
    }

    let mcp_servers = discover_runnable_mcp_servers_with(
        crate::config::user_home_dir().as_deref(),
        project_root,
        data_dir,
    )
    .servers;
    let mcp_catalog = format_mcp_catalog(&mcp_servers);
    if !mcp_catalog.is_empty() {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(if has("mcp_list_tools") {
            "Configured MCP servers (use `mcp_list_tools` / `mcp_call_tool`):\n"
        } else {
            "Configured MCP servers:\n"
        });
        out.push_str(&mcp_catalog);
    }

    if out.trim().is_empty() {
        None
    } else {
        Some(out)
    }
}

/// The Watchdog's role instructions with the project's own rules, which a vendor CLI does not
/// read by itself while the repository's settings are off.
fn build_watchdog_instructions(project_root: &Path, role: Option<&str>) -> Option<String> {
    let mut out = role.map(str::trim).unwrap_or_default().to_owned();
    push_project_context(&mut out, project_root);
    (!out.is_empty()).then_some(out)
}

fn push_project_context(out: &mut String, project_root: &Path) {
    if let Some(project_ctx) = load_project_context(project_root) {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str("Project instructions:\n");
        out.push_str(&project_ctx);
    }
}

/// Computes a deterministic 64-bit FNV-1a hex fingerprint of a system prompt
/// for prompt-cache stability assertions across turns and retries.
pub fn system_prompt_fingerprint(prompt: Option<&str>) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    if let Some(text) = prompt {
        for byte in text.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
    }
    format!("{hash:016x}")
}

/// Preserved for API compatibility; delegates to [`build_effective_role_instructions`] without
/// injecting volatile store data into the frozen system prompt.
pub fn build_effective_role_instructions_with_store(
    project_root: &Path,
    role_name: &str,
    base_instructions: Option<&str>,
    _store: Option<&SqliteStore>,
) -> Option<String> {
    build_effective_role_instructions(project_root, role_name, base_instructions)
}

/// Builds the clearly delimited per-turn dynamic context preamble attached to user turns
/// (current time, dynamic roles/workflows catalogs, persistent memory index,
/// and docs-gate reminders) so the static system prompt stays frozen for prompt caching.
///
/// Time is read from the thread's injected [`crate::clock::TimeSource`]; the run start is assumed
/// to be "now" because no run record is available here.
pub fn build_turn_context_preamble(
    project_root: &Path,
    store: Option<&SqliteStore>,
) -> Option<String> {
    let cfg = ProjectConfig::load_from_dir(project_root)
        .ok()
        .flatten()
        .unwrap_or_default();
    let data_dir = crate::config::resolve_data_dir().ok();
    let context = build_turn_context(
        project_root,
        store,
        &cfg,
        crate::clock::now_ms(),
        None,
        data_dir.as_deref(),
    );
    Some(context.full())
}

/// Resolves the effective `(backend, optional_model)` for a pack role.
///
/// Mirrors the daemon's `resolve_role_backend` precedence: `[roles.<name>]` in `config.toml`,
/// then the role markdown frontmatter, then `[defaults]`, with live persisted overrides winning.
/// The daemon's resolver is private to `server`, so engine duplicates that precedence here.
fn resolve_pack_role_backend(
    cfg: &ProjectConfig,
    project_root: &Path,
    overrides: &HashMap<String, RoleModelConfig>,
    role_name: &str,
) -> (ProviderId, Option<String>) {
    let canonical = crate::role_id_for_name(role_name).to_ascii_lowercase();
    let (mut provider, mut model) = cfg.resolve_role_with_file(project_root, &canonical);
    let override_cfg = overrides.get(&canonical);
    if let Some(ov) = override_cfg {
        if let Some(w) = ov.provider {
            if w != provider && ov.model.is_none() {
                model = None;
            }
            provider = w;
        }
        if let Some(raw_model) = ov.model.as_deref() {
            let trimmed = raw_model.trim();
            model = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            };
        }
    }
    (provider, model)
}

const MEMORY_INDEX: &str = "Project memory index";

fn time_and_folder(run_started_ms: i64, exec_dir: Option<&Path>) -> TurnContext {
    let mut context = TurnContext::new(crate::clock::format_turn_time_context(
        crate::clock::now_ms(),
        run_started_ms,
    ));
    if let Some(dir) = exec_dir {
        let text = format!("Working directory: {}", dir.display());
        context.push("Working directory", &text);
    }
    context
}

fn build_turn_context(
    project_root: &Path,
    store: Option<&SqliteStore>,
    cfg: &ProjectConfig,
    run_started_ms: i64,
    exec_dir: Option<&Path>,
    data_dir: Option<&Path>,
) -> TurnContext {
    let mut context = time_and_folder(run_started_ms, exec_dir);

    // Pack routing must be the first delegation guidance the model reads: it pins the user's
    // configured backend/model for agent / scout / Watchdog ahead of any custom role catalog
    // or skill-suggested model.
    let overrides = data_dir
        .map(crate::server::load_persisted_role_overrides)
        .unwrap_or_default();
    let mut pack_lines = Vec::with_capacity(3);
    for role in ["hunter", "scout", "watchdog"] {
        let title = crate::role_display_name(role);
        let (backend, model) = resolve_pack_role_backend(cfg, project_root, &overrides, role);
        let line = match model.as_deref().map(str::trim).filter(|m| !m.is_empty()) {
            Some(model) => format!("- {title}: {backend} (model: {model})"),
            None => format!("- {title}: {backend}"),
        };
        pack_lines.push(line);
    }
    context.push("Pack routing", &format!(
        "Pack routing (when you delegate, name the Hunter / Scout / Watchdog role and omit backend/model overrides, even if a skill recommends another model):\n{}",
        pack_lines.join("\n")
    ));

    let roles = discover_roles(project_root);
    let roles_catalog = format_roles_catalog(&roles, 30);
    if !roles_catalog.is_empty() {
        context.push("Custom roles", &format!(
            "Custom roles (ONLY use when the user explicitly names one; never substitute these for Hunter / Scout / Watchdog):\n{roles_catalog}"
        ));
    }

    let workflows = discover_workflows(project_root);
    let wf_catalog = format_workflows_catalog(&workflows, 20);
    if !wf_catalog.is_empty() {
        context.push(
            "Available workflows",
            &format!(
                "Available workflows:
{wf_catalog}"
            ),
        );
    }

    if let Some(s) = store {
        if cfg.memory.enabled {
            if let Some(mem_idx) =
                crate::memory::format_memory_index(s, project_root, cfg.memory.inject_limit)
            {
                context.push(MEMORY_INDEX, &mem_idx);
            }
        }
    }

    if let Some(docs_gate) = crate::docs::format_docs_gate_prompt(project_root) {
        context.push("Docs gate", &docs_gate);
    }
    context
}

/// Prepends an optional dynamic turn-context preamble to a user prompt turn.
pub fn attach_turn_context_preamble(user_prompt: &str, preamble: Option<&str>) -> String {
    match preamble.map(str::trim).filter(|p| !p.is_empty()) {
        Some(p) => format!("{p}\n\n{user_prompt}"),
        None => user_prompt.to_owned(),
    }
}

/// Returns the latest active turn's context footprint (`input + cache_read + cache_write`)
/// for `role` ONLY, stopping at any compaction/rewind boundary and never falling back to
/// cumulative run billing totals.
pub fn latest_role_context_tokens(events: &[StoredEvent], role: &str) -> u64 {
    for stored in events.iter().rev() {
        if stored.role == "system" {
            if let AgentEvent::Completed {
                summary: Some(summary),
            } = &stored.event
            {
                if summary.contains("[compacted context saved") || summary.starts_with("[rewound ")
                {
                    return 0;
                }
            }
        }
        if stored.role != role {
            continue;
        }
        if let AgentEvent::Usage {
            input_tokens,
            cache_read_tokens,
            cache_write_tokens,
            ..
        } = stored.event
        {
            return input_tokens
                .saturating_add(cache_read_tokens)
                .saturating_add(cache_write_tokens);
        }
    }
    0
}

/// Returns the latest turn's active context footprint (`input + cache_read + cache_write`)
/// for `run.role_name` (ignoring Watchdog usage and cumulative billing totals).
pub fn latest_context_tokens(events: &[StoredEvent], run: &RunRecord) -> u64 {
    // Codex turn.completed sums every model call, not the active context.
    // Leave automatic compaction to Codex until it reports a per-call footprint.
    if run.provider == ProviderId::CODEX {
        return 0;
    }
    latest_role_context_tokens(events, &run.role_name)
}

fn latest_role_model(events: &[StoredEvent], role: &str) -> Option<String> {
    for stored in events.iter().rev() {
        if stored.role != role {
            continue;
        }
        if let AgentEvent::Started {
            model: Some(model), ..
        } = &stored.event
        {
            let trimmed = model.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

/// Resolves `(used_tokens, effective_context_window, clamped_threshold_pct)` for auto-compact
/// evaluation using model-aware window sizing, role-scoped usage filtering, and clamped threshold.
pub fn resolve_auto_compact_params(
    events: &[StoredEvent],
    run: &RunRecord,
    config: &ProjectConfig,
    fallback_window: u64,
    requested_threshold_pct: u8,
) -> (u64, u64, u8) {
    let used_tokens = latest_context_tokens(events, run);
    let effective_model = latest_role_model(events, &run.role_name)
        .or_else(|| run.routing.as_ref().and_then(|r| r.model.clone()))
        .or_else(|| {
            config
                .resolve_role_with_file(&run.project_root, &run.role_name)
                .1
        })
        .or_else(|| resolve_provider_default_model(run.provider));
    let base_window = if fallback_window > 0 {
        fallback_window
    } else {
        config.defaults.context_window_tokens
    };
    let effective_window =
        resolve_context_window_for_model(effective_model.as_deref().unwrap_or(""), base_window);
    let raw_threshold = if requested_threshold_pct > 0 {
        requested_threshold_pct
    } else {
        config.defaults.auto_compact_threshold_pct
    };
    let clamped_threshold = clamp_auto_compact_threshold_pct(raw_threshold);
    (used_tokens, effective_window, clamped_threshold)
}

/// Returns `true` when `used_tokens` meets or exceeds `threshold_pct`% of `context_window_tokens`.
pub fn should_auto_compact(
    used_tokens: u64,
    context_window_tokens: u64,
    threshold_pct: u8,
) -> bool {
    if used_tokens == 0 || context_window_tokens == 0 || threshold_pct == 0 {
        return false;
    }
    u128::from(used_tokens).saturating_mul(100)
        >= u128::from(context_window_tokens).saturating_mul(u128::from(threshold_pct))
}

/// Compacts a run's conversation and verification history into a concise digest and resets `session_id`.
pub fn compact_run(store: &SqliteStore, run_id_or_prefix: &str) -> Result<String, EngineError> {
    compact_run_with_adapter(store, run_id_or_prefix, None)
}

/// Compacts a run's history, optionally distilling it through a summarizer adapter before persisting.
pub fn compact_run_with_adapter(
    store: &SqliteStore,
    run_id_or_prefix: &str,
    summarizer: Option<&dyn CliAdapter>,
) -> Result<String, EngineError> {
    let run = store
        .find_run_by_prefix(run_id_or_prefix)?
        .ok_or_else(|| StoreError::RunNotFound(run_id_or_prefix.to_owned()))?;
    let clipped = build_compaction_digest(store, &run, summarizer)?;
    store.set_compacted_context(&run.id, &clipped)?;
    let _ = crate::memory::capture_compaction_memory(store, &run.id, &clipped);
    let seq = store.next_event_seq(&run.id)?;
    store.append_event(
        &run.id,
        seq,
        "system",
        &AgentEvent::Completed {
            summary: Some("[compacted context saved; next turn starts fresh]".to_owned()),
        },
    )?;

    Ok(clipped)
}

/// Builds the compacted digest for `run` without persisting it.
///
/// An existing `compacted_context` is folded into the new digest, so repeated
/// compactions never drop earlier summaries.
fn build_compaction_digest(
    store: &SqliteStore,
    run: &RunRecord,
    summarizer: Option<&dyn CliAdapter>,
) -> Result<String, EngineError> {
    let (include_prompt, events) = active_transcript(store.list_events(&run.id)?);
    let verifications = store.list_verifications(&run.id)?;

    // Absolute timestamps are attached to every digest line so a compacted summary never loses
    // the time axis (models must not guess dates or relative ages).
    let started_iso = crate::clock::iso8601_at(run.created_at_ms);
    let last_event_ms = events.last().map_or(run.updated_at_ms, |e| e.created_at_ms);
    let last_event_iso = crate::clock::iso8601_at(last_event_ms);

    let mut digest = String::new();
    if include_prompt {
        let _ = writeln!(digest, "Task: {}", run.prompt);
    }
    let _ = writeln!(
        digest,
        "Role: {} | Status: {}",
        crate::role_display_name(&run.role_name),
        run.status.as_str()
    );
    let _ = writeln!(digest, "Run started at: {started_iso}");
    let _ = writeln!(digest, "Last recorded event at: {last_event_iso}");
    if let Some(ref branch) = run.branch_name {
        let _ = writeln!(digest, "Branch: {branch}");
    }
    if let Some(ref prev) = run.compacted_context {
        let _ = writeln!(digest, "\nPrevious digest:\n{}", prev.trim());
    }
    if !verifications.is_empty() {
        let _ = writeln!(digest, "\nVerifications:");
        for ver in &verifications {
            let _ = writeln!(digest, "- [{}] {}", ver.label(), ver.command);
        }
    }

    let mut recent_lines = Vec::new();
    let recent: Vec<&StoredEvent> = events
        .iter()
        .rev()
        .filter(|e| !matches!(e.event, AgentEvent::Thinking { .. }) && !e.is_warning())
        .take(24)
        .collect();
    for stored in recent.into_iter().rev() {
        let at = crate::clock::iso8601_at(stored.created_at_ms);
        let role = crate::role_display_name(&stored.role);
        match &stored.event {
            AgentEvent::TextDelta { text } => {
                let single = text.split_whitespace().collect::<Vec<_>>().join(" ");
                if !single.is_empty() {
                    recent_lines.push(format!("[{at}] [{role}] {single}"));
                }
            }
            AgentEvent::ToolCall { name, .. } => {
                recent_lines.push(format!("[{at}] [{role}] tool_call: {name}"));
            }
            AgentEvent::Completed {
                summary: Some(summary),
            } => {
                let single = summary.split_whitespace().collect::<Vec<_>>().join(" ");
                if !single.is_empty() {
                    recent_lines.push(format!("[{at}] [{role}] summary: {single}"));
                }
            }
            _ => {}
        }
    }
    if !recent_lines.is_empty() {
        let _ = writeln!(digest, "\nRecent turns:\n{}", recent_lines.join("\n"));
    }

    let todos = store.get_todos(&run.id).unwrap_or_default();
    let guardian_snapshot = crate::context_guardian::capture_pre_compaction(&todos, &recent_lines);

    let timeline =
        format!("Run started at: {started_iso} | last recorded event at: {last_event_iso}");
    let final_digest = if let Some(adapter) = summarizer {
        let summarized = summarize_with_adapter(adapter, &run.project_root, digest.trim())
            .unwrap_or_else(|| digest.trim().to_owned());
        // Re-attach the timeline header after summarization: some summarizers drop it.
        if summarized.contains(&started_iso) {
            summarized
        } else {
            format!("{timeline}\n{summarized}")
        }
    } else {
        digest.trim().to_owned()
    };

    let audit = crate::context_guardian::audit_compaction(&guardian_snapshot, &final_digest);
    let guarded = crate::context_guardian::append_missing_items(&final_digest, &audit);

    let mut clipped = truncate_utf8_bytes(&guarded, MAX_COMPACT_BYTES);
    if clipped.len() < guarded.len() && is_private_run(store.data_dir(), &run.project_root) {
        // The first half of a pseudonym can be another one.
        clipped = crate::output_spill::without_half_a_word(clipped);
    }
    Ok(clipped.to_owned())
}

/// Switches a run to a different provider backend mid-conversation.
///
/// A provider `session_id` is only meaningful to the CLI that issued it, so the old one is
/// never reused across backends. The conversation is compacted into `compacted_context`
/// (an existing digest is folded in, never replaced by an empty one) and the digest, the new
/// `provider` and the cleared `session_id` are written in a single atomic update.
///
/// Returns `true` when the backend actually changed; calling it with the run's current
/// backend is a no-op that keeps the live `session_id`, so normal session continuation is
/// unaffected.
pub fn switch_run_backend(
    store: &SqliteStore,
    run_id: &str,
    new_provider: ProviderId,
    summarizer: Option<&dyn CliAdapter>,
) -> Result<bool, EngineError> {
    let run = store
        .get_run(run_id)?
        .ok_or_else(|| StoreError::RunNotFound(run_id.to_owned()))?;
    if run.provider == new_provider {
        return Ok(false);
    }
    // Before the conversation is cut.
    check_switch(store.data_dir(), &run.project_root, new_provider)?;

    let clipped = build_compaction_digest(store, &run, summarizer)?;
    store.switch_run_backend(&run.id, new_provider, &clipped)?;
    let _ = crate::memory::capture_compaction_memory(store, &run.id, &clipped);
    let seq = store.next_event_seq(&run.id)?;
    store.append_event(
        &run.id,
        seq,
        "system",
        &AgentEvent::Completed {
            summary: Some(format!(
                "[backend switched: {} -> {}; earlier turns compacted]",
                run.provider, new_provider
            )),
        },
    )?;

    Ok(true)
}

fn summarize_with_adapter(
    adapter: &dyn CliAdapter,
    project_root: &Path,
    base_digest: &str,
) -> Option<String> {
    let prompt = format!(
        "Summarize this coding session concisely in <= 25 lines. Preserve key architectural decisions, \
         edited files, verification outcomes, and remaining steps. Keep every absolute timestamp \
         (ISO 8601 with UTC offset) exactly as written; do not convert them to relative ages:\n\n{base_digest}"
    );
    let req = AdapterRequest {
        prompt,
        working_dir: project_root.to_path_buf(),
        role_instructions: Some(
            "You summarize coding sessions accurately in plain text without invoking tools."
                .to_owned(),
        ),
    };

    let mut text_buf = String::new();
    let mut completed_summary: Option<String> = None;
    let mut failed = false;

    let res = adapter.run(&req, &mut |event| match event {
        AgentEvent::TextDelta { text } => text_buf.push_str(&text),
        AgentEvent::Completed { summary } => {
            if summary.is_some() {
                completed_summary = summary;
            }
        }
        AgentEvent::Failed { .. } => failed = true,
        _ => {}
    });

    if res.is_err() || failed {
        return None;
    }

    let trimmed = text_buf.trim();
    if !trimmed.is_empty() {
        Some(trimmed.to_owned())
    } else {
        completed_summary
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    }
}

/// The marker of messages that were taken back names the first of them. A negative sequence
/// denotes the initial prompt stored on the run.
pub(crate) const TAKEN_BACK: &str = "[rewound before message ";
/// The marker of messages that came back names the marker that had taken them.
pub(crate) const BROUGHT_BACK: &str = "[brought back the messages of ";

/// The sequence that a marker with this `prefix` names. Only system markers affect the
/// transcript, never text produced by a model.
pub(crate) fn marked(ev: &StoredEvent, prefix: &str) -> Option<i64> {
    let AgentEvent::Completed { summary: Some(s) } = &ev.event else {
        return None;
    };
    let named = s.strip_prefix(prefix).filter(|_| ev.role == "system")?;
    named.split([';', ']']).next()?.parse().ok()
}

/// What is in the conversation now, and whether its first prompt still is.
pub(crate) fn active_transcript(events: Vec<StoredEvent>) -> (bool, Vec<StoredEvent>) {
    let mut prompt = true;
    let mut active: Vec<StoredEvent> = Vec::with_capacity(events.len());
    let mut before = std::collections::HashMap::new();
    for ev in events {
        if let Some(target) = marked(&ev, TAKEN_BACK) {
            let kept = active.partition_point(|e| e.seq < target);
            before.insert(ev.seq, (prompt, kept, active.split_off(kept)));
            prompt &= target != -1;
        } else if let Some((had_prompt, kept, gone)) =
            marked(&ev, BROUGHT_BACK).and_then(|marker| before.remove(&marker))
        {
            prompt = had_prompt;
            active.truncate(kept);
            active.extend(gone);
        } else {
            active.push(ev);
        }
    }
    (prompt, active)
}

pub(crate) fn user_message(ev: &StoredEvent) -> bool {
    ev.role == "user" && matches!(&ev.event,AgentEvent::TextDelta{text} if !text.is_empty())
}

/// Where a turn may write, for recording what it changed.
fn turn_writes(delegate_only: bool, worktree: Option<&WorktreeHandle>) -> Writes {
    match worktree {
        _ if delegate_only => Writes::Nothing,
        Some(_) => Writes::DingoWorktree,
        None => Writes::UserCheckout,
    }
}

fn resolve_root_session(
    store: &SqliteStore,
    start_run_id: &str,
) -> Result<Option<RunRecord>, StoreError> {
    let mut visited = HashSet::new();
    let mut current_id = start_run_id.to_owned();
    loop {
        if !visited.insert(current_id.clone()) {
            return Ok(None);
        }
        let Some(run) = store.find_run_by_prefix(&current_id)? else {
            return Ok(None);
        };
        match run.parent_run_id {
            Some(ref pid) if !pid.trim().is_empty() && pid != &run.id => {
                current_id = pid.clone();
            }
            _ => return Ok(Some(run)),
        }
    }
}

/// Marks a run that failed before the execution loop as `Failed`, emits the status change,
/// and notifies its parent (best effort), so an aborted startup never leaves the row `Queued`.
fn check_private_folders(folders: &[&Path]) -> Result<(), EngineError> {
    let private = crate::sandbox::global_sandbox().private;
    private
        .check_session(folders)
        .map_err(EngineError::PrivateFolders)
}

fn fail_run_before_loop(
    store: &SqliteStore,
    data_dir: &Path,
    run_id: &str,
    max_attempts: u32,
    err: EngineError,
    on_progress: &mut dyn FnMut(RunProgress),
) -> EngineError {
    let err_msg = crate::security::format_safe_provider_error(&err.to_string());
    let final_status = mark_run_failed(store, run_id, &err_msg);
    if final_status == RunStatus::Failed {
        on_progress(RunProgress::StatusChanged {
            status: final_status,
            attempt: 1,
            max_attempts,
        });
    }
    notify_parent_best_effort(store, data_dir, run_id);
    err
}

fn create_and_record_worktree(
    store: &SqliteStore,
    repo: &GitRepoInfo,
    data_dir: &Path,
    owner_run_id: &str,
) -> Result<WorktreeHandle, EngineError> {
    let handle = create_worktree(repo, data_dir, owner_run_id)?;
    store.set_worktree(
        owner_run_id,
        &handle.worktree_path,
        &handle.branch_name,
        &handle.base_branch,
    )?;
    Ok(handle)
}

/// Serializes creating the shared worktree of a root session across concurrent child runs.
///
/// Without this, two children of the same root can both observe "no worktree yet" and race
/// into `git worktree add -b dingo/<root>`; the loser fails with "a branch named ... already
/// exists" instead of attaching to the worktree the winner just created.
static SESSION_WORKTREE_CREATE_LOCK: Mutex<()> = Mutex::new(());

fn create_or_attach_root_worktree(
    store: &SqliteStore,
    project_root: &Path,
    repo: &GitRepoInfo,
    data_dir: &Path,
    root_run_id: &str,
) -> Result<(WorktreeHandle, bool), EngineError> {
    let _guard = SESSION_WORKTREE_CREATE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(reloaded) = store.get_run(root_run_id)? {
        if let (Some(wt), Some(branch), Some(base)) = (
            reloaded.worktree_path.as_deref(),
            reloaded.branch_name.as_deref(),
            reloaded.base_branch.as_deref(),
        ) {
            if let Some(handle) = reconstruct_worktree_handle(project_root, wt, branch, base) {
                return Ok((handle, false));
            }
        }
    }
    match create_and_record_worktree(store, repo, data_dir, root_run_id) {
        Ok(handle) => Ok((handle, true)),
        Err(err) => {
            if let Some(reloaded) = store.get_run(root_run_id)? {
                if let (Some(wt), Some(branch), Some(base)) = (
                    reloaded.worktree_path.as_deref(),
                    reloaded.branch_name.as_deref(),
                    reloaded.base_branch.as_deref(),
                ) {
                    if let Some(handle) =
                        reconstruct_worktree_handle(project_root, wt, branch, base)
                    {
                        return Ok((handle, false));
                    }
                }
            }
            Err(err)
        }
    }
}

/// Session worktree resolved for a run: the handle (if any), whether this run owns the
/// worktree, and the `(path, branch)` of a worktree created during resolution.
type ResolvedSessionWorktree = (Option<WorktreeHandle>, bool, Option<(PathBuf, String)>);

// A writer may be waiting for its child. Never queue that child behind its own ancestor.
fn has_active_writer(store: &SqliteStore, parent: Option<&str>) -> Result<bool, StoreError> {
    let mut next = parent.map(str::to_owned);
    let mut seen = HashSet::new();
    while let Some(id) = next {
        if !seen.insert(id.clone()) {
            break;
        }
        let Some(run) = store.get_run(&id)? else {
            break;
        };
        if !is_direct_role(&run.role_name)
            && matches!(
                run.status,
                RunStatus::Running | RunStatus::Reviewing | RunStatus::Verifying
            )
        {
            return Ok(true);
        }
        next = run.parent_run_id;
    }
    Ok(false)
}

fn resolve_session_worktree(
    place: &Place,
    store: &SqliteStore,
    options: &RunOptions,
    run_id: &str,
    is_direct_mode: bool,
) -> Result<ResolvedSessionWorktree, EngineError> {
    // The copy of a private session is a plain folder, also inside of a repository.
    if is_direct_mode || place.is_private() {
        return Ok((None, false, None));
    }

    let isolated =
        options.isolated_worktree || has_active_writer(store, options.parent_run_id.as_deref())?;
    if let Some(pid) = options.parent_run_id.as_deref().filter(|_| !isolated) {
        if let Some(root_run) = resolve_root_session(store, pid)? {
            if let (Some(wt), Some(branch), Some(base)) = (
                root_run.worktree_path.as_deref(),
                root_run.branch_name.as_deref(),
                root_run.base_branch.as_deref(),
            ) {
                if let Some(handle) =
                    reconstruct_worktree_handle(&options.project_root, wt, branch, base)
                {
                    return Ok((Some(handle), false, None));
                }
            }
            if let Some(repo) = detect_git_repo(&options.project_root) {
                match create_or_attach_root_worktree(
                    store,
                    &options.project_root,
                    &repo,
                    &options.data_dir,
                    &root_run.id,
                ) {
                    Ok((handle, created_now)) => {
                        let created = created_now
                            .then(|| (handle.worktree_path.clone(), handle.branch_name.clone()));
                        return Ok((Some(handle), false, created));
                    }
                    Err(err) => return Err(err),
                }
            }
            return Ok((None, false, None));
        }
    }

    let parent = options.parent_run_id.as_deref();
    match starting_point(store, parent, &options.project_root) {
        Ok(repo) => {
            let handle = create_and_record_worktree(store, &repo, &options.data_dir, run_id)?;
            let created = (handle.worktree_path.clone(), handle.branch_name.clone());
            Ok((Some(handle), true, Some(created)))
        }
        Err(reason) if options.isolated_worktree => Err(EngineError::NoWorktree(reason)),
        Err(_) => Ok((None, false, None)),
    }
}

/// Where the agent of `run_id` works.
fn folder_of(store: &SqliteStore, run_id: &str, project_root: &Path) -> PathBuf {
    let folder = store.last_exec_dir(run_id).ok().flatten();
    let folder = folder.filter(|dir| dir.is_dir());
    folder.unwrap_or_else(|| project_root.to_path_buf())
}

/// Where a worktree of its own starts for a run that `parent` starts: at the last commit of the
/// folder in which the parent works, or of the session's worktree while the parent is still in the
/// project folder. Everywhere else at the last commit of the project folder.
fn starting_point(
    store: &SqliteStore,
    parent: Option<&str>,
    project_root: &Path,
) -> Result<GitRepoInfo, NoRepo> {
    let project = find_git_repo(project_root)?;
    let Some(parent) = parent else {
        return Ok(project);
    };
    let session = resolve_root_session(store, parent).ok().flatten();
    let folders = [
        Some(folder_of(store, parent, project_root)),
        session.and_then(|session| session.worktree_path),
    ];
    let start = folders
        .into_iter()
        .flatten()
        .filter(|folder| !same_exec_dir(folder, project_root))
        .find_map(|folder| start_from_worktree(&project, &folder));
    Ok(start.unwrap_or(project))
}

/// The changes in `folder` that the worktree `copy` does not have.
fn changes_not_in(copy: &Path, folder: &Path) -> Option<NotInCopy> {
    if same_exec_dir(copy, folder) {
        return None;
    }
    let commit = crate::workspace::run_git(copy, &["rev-parse", "HEAD"]).ok()?;
    NotInCopy::find(folder, &commit)
}

/// The changes that a subagent which `parent` starts now will not have in its copy.
pub(crate) fn changes_a_subagent_misses(
    store: &SqliteStore,
    parent: &str,
    project_root: &Path,
    isolated: bool,
) -> Option<NotInCopy> {
    let folder = folder_of(store, parent, project_root);
    let shares = !isolated && !has_active_writer(store, Some(parent)).ok()?;
    let root = resolve_root_session(store, parent).ok()?;
    let shared = root.and_then(|root| root.worktree_path);
    match shared.filter(|copy| shares && copy.exists()) {
        Some(copy) => changes_not_in(&copy, &folder),
        None => {
            let start = starting_point(store, Some(parent), project_root).ok()?;
            NotInCopy::find(&folder, &start.base_commit)
        }
    }
}

/// Why a run works on the project's own files although its role normally gets a worktree.
fn missing_worktree(
    place: &Place,
    project_root: &Path,
    worktree: Option<&WorktreeHandle>,
    is_direct_mode: bool,
) -> Option<NoRepo> {
    if is_direct_mode || worktree.is_some() || place.is_private() {
        return None;
    }
    find_git_repo(project_root).err()
}

/// Returns `git status --porcelain` output for `dir`, or `None` if `dir` is not a git repo.
pub(crate) fn git_status_porcelain(dir: &Path) -> Option<String> {
    let status = ["status", "--porcelain"];
    let out = crate::git::command(dir, &status).ok()?.output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Checks whether a worktree-less non-direct agent introduced new or modified entries in
/// `project_root` compared to `before` (`git status --porcelain`).
fn detect_project_root_pollution(project_root: &Path, before: &str) -> Option<String> {
    let after = git_status_porcelain(project_root)?;
    if after == before {
        return None;
    }
    let before_lines: std::collections::HashSet<&str> = before.lines().collect();
    let added: Vec<&str> = after
        .lines()
        .filter(|line| !before_lines.contains(line))
        .collect();
    if added.is_empty() {
        return None;
    }
    let preview: Vec<&str> = added.iter().take(5).copied().collect();
    if added.len() > 5 {
        Some(format!(
            "{} (+{} more)",
            preview.join(", "),
            added.len() - 5
        ))
    } else {
        Some(preview.join(", "))
    }
}

/// Rejects a run whose execution directory fell back to the project checkout while the session
/// root still owns a worktree.
///
/// Without this guard an agent silently edits `main` instead of its `dingo/<id>` branch: tool
/// path checks only reject writes that escape `exec_dir`, so they cannot notice that `exec_dir`
/// itself is the wrong tree.
fn ensure_exec_dir_matches_session_worktree(
    store: &SqliteStore,
    run_id: &str,
    project_root: &Path,
    exec_dir: &Path,
    worktree: Option<&WorktreeHandle>,
    is_direct_mode: bool,
) -> Result<(), EngineError> {
    if is_direct_mode || worktree.is_some() {
        return Ok(());
    }
    let Some(root) = resolve_root_session(store, run_id)? else {
        return Ok(());
    };
    let Some(worktree) = root.worktree_path.as_deref().map(Path::new) else {
        return Ok(());
    };
    // A deleted worktree legitimately falls back to the project root; keep that behavior.
    if !worktree.exists() || same_exec_dir(exec_dir, worktree) {
        return Ok(());
    }
    Err(EngineError::WorktreeExecDirMismatch {
        project_root: project_root.to_path_buf(),
        expected: worktree.to_path_buf(),
        actual: exec_dir.to_path_buf(),
    })
}

/// Compares two paths after canonicalization so symlinked temp dirs still match.
fn same_exec_dir(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Executes a full orchestration run: session worktree resolution, agent, verification, review/retries, and optional auto-merge.
pub fn execute_run(
    store: &SqliteStore,
    provider_adapter: &dyn CliAdapter,
    watchdog_adapter: Option<&dyn CliAdapter>,
    options: &RunOptions,
    on_progress: &mut dyn FnMut(RunProgress),
) -> Result<RunRecord, EngineError> {
    execute_run_with_routing(
        store,
        provider_adapter,
        watchdog_adapter,
        options,
        None,
        on_progress,
    )
}

/// Inserts a queued run record for `options` and returns it with its generated run ID.
pub fn create_queued_run(
    store: &SqliteStore,
    options: &RunOptions,
    routing: Option<crate::config::RoleModelConfig>,
    run_id: Option<String>,
) -> Result<RunRecord, EngineError> {
    let (data_dir, folder) = (&options.data_dir, &options.project_root);
    let prompt = options.prompt.accept(data_dir, folder)?;
    let run_id = run_id.unwrap_or_else(|| Uuid::new_v4().to_string());
    let read_only = is_read_only_role(&options.role_name)
        || options.permission_policy.mode == crate::permissions::PermissionMode::ReadOnly;
    let is_direct_mode = read_only || is_direct_role(&options.role_name);
    let created_at_ms = now_ms();
    let run_name = store.next_callsign(&run_id)?;
    let mut initial = RunRecord {
        routing,
        bot_id: options.actor.bot_id.clone(),
        bot_revision_id: options.actor.bot_revision_id,
        project_id: options.actor.project_id,
        trigger: options.actor.trigger.clone(),
        id: run_id,
        parent_run_id: options.parent_run_id.clone(),
        role_name: options.role_name.clone(),
        project_root: options.project_root.clone(),
        prompt: prompt.into_text(),
        provider: options.provider,
        watchdog: if is_direct_mode {
            None
        } else {
            options.watchdog
        },
        status: RunStatus::Queued,
        merge_policy: options.merge_policy,
        input_tokens: 0,
        output_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        session_id: None,
        compacted_context: None,
        context_used: None,
        end: None,
        waits_until_ms: None,
        created_at_ms,
        updated_at_ms: created_at_ms,
        summary: None,
        error: None,
        worktree_path: None,
        branch_name: None,
        base_branch: None,
        name: Some(run_name),
    };
    store.pin_identity(&mut initial)?;
    store.insert_run(&initial)?;
    Ok(initial)
}

pub fn execute_run_with_routing(
    store: &SqliteStore,
    provider_adapter: &dyn CliAdapter,
    watchdog_adapter: Option<&dyn CliAdapter>,
    options: &RunOptions,
    routing: Option<crate::config::RoleModelConfig>,
    on_progress: &mut dyn FnMut(RunProgress),
) -> Result<RunRecord, EngineError> {
    let initial = create_queued_run(store, options, routing, None)?;
    execute_queued_run_with_routing(
        store,
        provider_adapter,
        watchdog_adapter,
        options,
        initial,
        on_progress,
    )
}

/// Executes a run whose queued record was already inserted by [`create_queued_run`].
pub fn execute_queued_run_with_routing(
    store: &SqliteStore,
    provider_adapter: &dyn CliAdapter,
    watchdog_adapter: Option<&dyn CliAdapter>,
    options: &RunOptions,
    initial: RunRecord,
    on_progress: &mut dyn FnMut(RunProgress),
) -> Result<RunRecord, EngineError> {
    // Lives longer than all that the run starts.
    let place = Place::enter(&Start {
        run_id: &initial.id,
        data_dir: &options.data_dir,
        project_root: &options.project_root,
        provider: provider_adapter.kind(),
        parent: options.parent_run_id.as_deref(),
        trigger: options.actor.trigger.as_deref(),
    });
    match place {
        Ok(place) => execute_turn(
            &place,
            store,
            provider_adapter,
            watchdog_adapter,
            initial,
            TurnKind::New { options },
            on_progress,
        ),
        Err(reason) => Err(fail_run_before_loop(
            store,
            &options.data_dir,
            &initial.id,
            1,
            reason,
            on_progress,
        )),
    }
}

struct TurnCommon<'a> {
    data_dir: &'a Path,
    watchdog: Option<ProviderId>,
    max_retries: u32,
    max_tool_calls: u32,
    verify: &'a VerifyConfig,
    role_instructions: Option<&'a str>,
    watchdog_instructions: Option<&'a str>,
    cancel_flag: &'a Option<Arc<AtomicBool>>,
    permission_policy: &'a PermissionPolicy,
    approval_handler: &'a Option<ApprovalCallback>,
}

enum TurnKind<'a> {
    New {
        options: &'a RunOptions,
    },
    FollowUp {
        options: &'a ContinueOptions,
        follow_up: crate::private_chat::Accepted,
        is_follow_up: bool,
    },
}

impl<'a> TurnKind<'a> {
    fn common(&self) -> TurnCommon<'a> {
        match self {
            TurnKind::New { options } => TurnCommon {
                data_dir: &options.data_dir,
                watchdog: options.watchdog,
                max_retries: options.max_retries,
                max_tool_calls: options.max_tool_calls,
                verify: &options.verify,
                role_instructions: options.role_instructions.as_deref(),
                watchdog_instructions: options.watchdog_instructions.as_deref(),
                cancel_flag: &options.cancel_flag,
                permission_policy: &options.permission_policy,
                approval_handler: &options.approval_handler,
            },
            TurnKind::FollowUp { options, .. } => TurnCommon {
                data_dir: &options.data_dir,
                watchdog: options.watchdog,
                max_retries: options.max_retries,
                max_tool_calls: options.max_tool_calls,
                verify: &options.verify,
                role_instructions: options.role_instructions.as_deref(),
                watchdog_instructions: options.watchdog_instructions.as_deref(),
                cancel_flag: &options.cancel_flag,
                permission_policy: &options.permission_policy,
                approval_handler: &options.approval_handler,
            },
        }
    }
}

struct PreparedWorkspace {
    worktree_handle: Option<WorktreeHandle>,
    owns_worktree: bool,
    created_worktree: Option<(PathBuf, String)>,
    exec_dir: PathBuf,
}

fn fail_pre_loop(
    turn: &TurnKind<'_>,
    store: &SqliteStore,
    data_dir: &Path,
    run_id: &str,
    max_attempts: u32,
    err: EngineError,
    on_progress: &mut dyn FnMut(RunProgress),
) -> EngineError {
    match turn {
        TurnKind::New { .. } => {
            fail_run_before_loop(store, data_dir, run_id, max_attempts, err, on_progress)
        }
        TurnKind::FollowUp { .. } => err,
    }
}

fn prepare_turn_workspace(
    place: &Place,
    store: &SqliteStore,
    run: &RunRecord,
    turn: &TurnKind<'_>,
    is_direct_mode: bool,
) -> Result<PreparedWorkspace, EngineError> {
    match turn {
        TurnKind::New { options } => {
            // Before a worktree is made of it.
            check_private_folders(&[&options.project_root])?;
            let (worktree_handle, owns_worktree, created_worktree) =
                resolve_session_worktree(place, store, options, &run.id, is_direct_mode)?;
            let exec_dir = worktree_handle
                .as_ref()
                .map(|h| h.worktree_path.clone())
                .unwrap_or_else(|| options.project_root.clone());
            ensure_exec_dir_matches_session_worktree(
                store,
                &run.id,
                &options.project_root,
                &exec_dir,
                worktree_handle.as_ref(),
                is_direct_mode,
            )?;
            check_private_folders(&[&exec_dir])?;
            place.check_exec_dir(&options.data_dir, &exec_dir)?;
            Ok(PreparedWorkspace {
                worktree_handle,
                owns_worktree,
                created_worktree,
                exec_dir,
            })
        }
        TurnKind::FollowUp { options, .. } => {
            let worktree_handle = reconstruct_session_worktree(place, store, run, is_direct_mode)?;
            let exec_dir = worktree_handle
                .as_ref()
                .map(|h| h.worktree_path.clone())
                .or_else(|| run.worktree_path.clone().filter(|p| p.exists()))
                .unwrap_or_else(|| run.project_root.clone());
            check_private_folders(&[&run.project_root, &exec_dir])?;
            place.check_exec_dir(&options.data_dir, &exec_dir)?;
            ensure_exec_dir_matches_session_worktree(
                store,
                &run.id,
                &run.project_root,
                &exec_dir,
                worktree_handle.as_ref(),
                is_direct_mode,
            )?;
            let owns_worktree =
                !is_direct_mode && worktree_handle.is_some() && run.worktree_path.is_some();
            Ok(PreparedWorkspace {
                worktree_handle,
                owns_worktree,
                created_worktree: None,
                exec_dir,
            })
        }
    }
}

struct PreparedPrompt {
    raw_task_prompt: String,
    turn_body: String,
    started_prompt: String,
    pictures_text: String,
    said_only_user_text: bool,
    setup_trouble: Vec<String>,
    seq: i64,
}

fn configure_global_sandbox(data_dir: &Path, config: &ProjectConfig) {
    let home = crate::config::user_home_dir().unwrap_or_default();
    let extra_writable = crate::sandbox::extra_writable_paths(
        &home,
        data_dir,
        &config.defaults.sandbox_extra_writable,
        config.defaults.sandbox,
    );
    crate::sandbox::set_global_sandbox(
        config.defaults.sandbox,
        extra_writable,
        config.defaults.sandbox_network,
    );
}

#[allow(clippy::too_many_arguments)]
fn start_turn_recorder<'a>(
    store: &'a SqliteStore,
    exec_dir: &Path,
    run_id: &str,
    read_only: bool,
    is_private: bool,
    alpha_delegate_only: bool,
    worktree_handle: Option<&WorktreeHandle>,
    turn_seq: Option<u32>,
) -> Option<TurnRecorder<'a>> {
    // Without Git nobody can undo a turn.
    if read_only || is_private {
        return None;
    }
    let writes = turn_writes(alpha_delegate_only, worktree_handle);
    TurnRecorder::start(store, exec_dir, run_id, turn_seq, writes)
}

#[allow(clippy::too_many_arguments)]
fn emit_run_started(
    on_progress: &mut dyn FnMut(RunProgress),
    run_id: &str,
    parent_run_id: Option<&str>,
    role_name: &str,
    provider: ProviderId,
    watchdog: Option<ProviderId>,
    is_direct_mode: bool,
    prompt: String,
    name: Option<String>,
    exec_dir: &Path,
    worktree_path: Option<PathBuf>,
) {
    on_progress(RunProgress::RunStarted {
        run_id: run_id.to_owned(),
        parent_run_id: parent_run_id.map(str::to_owned),
        role_name: role_name.to_owned(),
        provider,
        watchdog: if is_direct_mode { None } else { watchdog },
        prompt,
        name,
        exec_dir: Some(exec_dir.to_path_buf()),
        worktree_path,
    });
}

fn prepare_new_turn_prompt(
    store: &SqliteStore,
    config: &ProjectConfig,
    options: &RunOptions,
    prompt: &str,
    worktree_handle: Option<&WorktreeHandle>,
    created_worktree: Option<(PathBuf, String)>,
    on_progress: &mut dyn FnMut(RunProgress),
) -> PreparedPrompt {
    // What the agent reads in front of its task, and which of it the user has to know as well.
    let mut notes = Vec::new();
    let mut setup_trouble = Vec::new();
    if let Some((path, branch)) = created_worktree {
        on_progress(RunProgress::WorktreeCreated { path, branch });
        if let Some(handle) = worktree_handle {
            let copy = &handle.worktree_path;
            setup_trouble.extend(copy_included_files(&handle.repo_root, copy));
            setup_trouble.extend(run_setup_command(
                config,
                &options.project_root,
                copy,
                options.cancel_flag.as_ref(),
            ));
            notes.clone_from(&setup_trouble);
            notes.extend(setup_not_approved(config));
        }
    }
    if let (Some(parent), Some(handle)) = (&options.parent_run_id, worktree_handle) {
        let folder = folder_of(store, parent, &options.project_root);
        let missing = changes_not_in(&handle.worktree_path, &folder);
        notes.extend(missing.map(|missing| missing.for_the_subagent()));
    }
    notes.push(prompt.to_owned());
    let said_only_user_text = notes.len() == 1;
    let first_message = notes.join("\n\n");
    PreparedPrompt {
        raw_task_prompt: prompt.to_owned(),
        turn_body: first_message,
        started_prompt: prompt.to_owned(),
        pictures_text: prompt.to_owned(),
        said_only_user_text,
        setup_trouble,
        seq: 0,
    }
}

fn reconstruct_session_worktree(
    place: &Place,
    store: &SqliteStore,
    run: &RunRecord,
    is_direct_mode: bool,
) -> Result<Option<WorktreeHandle>, EngineError> {
    if is_direct_mode || place.is_private() {
        return Ok(None);
    }
    let own_handle = match (
        run.worktree_path.as_deref(),
        run.branch_name.as_deref(),
        run.base_branch.as_deref(),
    ) {
        (Some(wt), Some(branch), Some(base)) => {
            reconstruct_worktree_handle(&run.project_root, wt, branch, base)
        }
        _ => None,
    };
    if own_handle.is_some() {
        return Ok(own_handle);
    }
    let Some(pid) = run.parent_run_id.as_deref() else {
        return Ok(None);
    };
    // Child runs sharing the root session's worktree store `worktree_path = None`
    // on the child row; resolve the root handle so continuation never falls back
    // to `project_root` and triggers `WorktreeExecDirMismatch`.
    Ok(resolve_root_session(store, pid)?.and_then(|root_run| {
        match (
            root_run.worktree_path.as_deref(),
            root_run.branch_name.as_deref(),
            root_run.base_branch.as_deref(),
        ) {
            (Some(wt), Some(branch), Some(base)) => {
                reconstruct_worktree_handle(&run.project_root, wt, branch, base)
            }
            _ => None,
        }
    }))
}

fn guard_waiting_folder_and_session(
    store: &SqliteStore,
    run: &mut RunRecord,
    project_root: &Path,
    exec_dir: &Path,
    is_follow_up: bool,
) -> Result<(), EngineError> {
    let previous_exec_dir = store.last_exec_dir(&run.id)?;
    // The user has not asked for this turn, so it must not move to the user's own files. A lead can
    // still move from there to the worktree of its session.
    if run.status == RunStatus::Waiting && !is_follow_up {
        if let Some(previous) = previous_exec_dir.as_deref().filter(|previous| {
            !previous.is_dir()
                || (same_exec_dir(exec_dir, project_root) && !same_exec_dir(previous, project_root))
        }) {
            return Err(EngineError::FolderGone(previous.to_path_buf()));
        }
    }
    // The first subagent creates the session's worktree, so a lead moves there with its next
    // turn. Codex takes a thread along to another directory.
    let moves_with_its_session = run.provider == ProviderId::CODEX
        && crate::role_id_for_name(&run.role_name) == "alpha"
        && previous_exec_dir.as_deref().is_some_and(Path::is_dir);
    if !moves_with_its_session {
        reset_session_when_exec_dir_changes(store, run, previous_exec_dir.as_deref(), exec_dir)?;
    }
    Ok(())
}

fn maybe_auto_compact(
    store: &SqliteStore,
    run: &mut RunRecord,
    provider_adapter: &dyn CliAdapter,
    config: &ProjectConfig,
    existing_events: &[StoredEvent],
    options: &ContinueOptions,
    on_progress: &mut dyn FnMut(RunProgress),
) -> Result<(), EngineError> {
    let (used_tokens, effective_window, effective_threshold) = resolve_auto_compact_params(
        existing_events,
        run,
        config,
        options.context_window_tokens,
        options.auto_compact_threshold_pct,
    );
    if !should_auto_compact(used_tokens, effective_window, effective_threshold) {
        return Ok(());
    }
    let mut compact_seq = store.next_event_seq(&run.id)?;
    let compact_start = AgentEvent::Completed {
        summary: Some(format!(
            "[compacting context at {used_tokens}/{effective_window} tokens]"
        )),
    };
    let _ = store.append_event(&run.id, compact_seq, "system", &compact_start);
    compact_seq += 1;
    on_progress(RunProgress::Agent {
        role: "system".to_owned(),
        event: compact_start,
    });
    if compact_run_with_adapter(store, &run.id, Some(provider_adapter)).is_ok() {
        if let Some(updated) = store.get_run(&run.id)? {
            *run = updated;
        }
        let compact_done = AgentEvent::Completed {
            summary: Some(format!(
                "[auto-compacted context at {used_tokens}/{effective_window} tokens]"
            )),
        };
        let _ = store.append_event(&run.id, compact_seq, "system", &compact_done);
        on_progress(RunProgress::Agent {
            role: "system".to_owned(),
            event: compact_done,
        });
    }
    Ok(())
}

fn prepare_follow_up_prompt(
    place: &Place,
    store: &SqliteStore,
    run: &RunRecord,
    data_dir: &Path,
    follow_up: &crate::private_chat::Accepted,
    is_follow_up: bool,
    alpha_delegate_only: bool,
) -> Result<PreparedPrompt, EngineError> {
    let run_id = run.id.as_str();
    let mut seq = store.next_event_seq(run_id)?;
    if is_follow_up {
        store.append_user_message(&run.id, seq, follow_up)?;
        seq += 1;
    }

    // Durable notices queued while this run was idle (for example a finished child
    // subagent) are delivered on this turn. A daemon wake starts continue_run with an
    // empty follow-up prompt, so the drained notices become the turn body.
    let pending_notices = match crate::inbox::drain_steer_messages(data_dir, run_id) {
        Ok(messages) => messages,
        Err(err) => {
            eprintln!("dingo: failed to drain inbox for run {run_id}: {err}");
            Vec::new()
        }
    };
    // What the user wrote just before the last turn ended is a message like any other.
    let (late, pending_notices): (Vec<_>, Vec<_>) = pending_notices
        .into_iter()
        .partition(|message| message.id.contains(crate::inbox::FROM_USER));
    if let Some(lead) = run.parent_run_id.as_deref().filter(|_| {
        late.iter()
            .any(|message| message.id.contains(crate::inbox::FROM_LEAD))
    }) {
        let _ = crate::inbox::expect_child_again(data_dir, lead, &run.id);
    }
    let mut user_follow_up = follow_up.text().to_owned();
    for message in &late {
        store.append_written(&run.id, seq, &message.body, Some(message.created_at_ms))?;
        seq += 1;
        user_follow_up = format!("{user_follow_up}\n\n{}", message.body)
            .trim()
            .to_owned();
    }
    if !user_follow_up.is_empty() {
        store.forget_resumes(&run.id)?;
    }
    let notice_text = pending_notices
        .iter()
        .map(|message| message.body.trim())
        .filter(|body| !body.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    let now_line = crate::clock::iso8601_at(crate::clock::now_ms());
    let prompt_body = if notice_text.is_empty() {
        format!("User follow-up (at {now_line}):\n{user_follow_up}")
    } else if user_follow_up.trim().is_empty() {
        format!("{NOTICE_HEAD}{now_line}):\n{notice_text}")
    } else {
        format!(
            "{NOTICE_HEAD}{now_line}):\n{notice_text}\n\nUser follow-up (at {now_line}):\n{user_follow_up}"
        )
    };
    let has_digest = run.session_id.is_none() && run.compacted_context.is_some();
    let said_only_user_text = late.is_empty() && notice_text.is_empty() && !has_digest;
    let effective_prompt = match (run.session_id.is_none(), run.compacted_context.as_deref()) {
        (true, Some(digest)) if !digest.trim().is_empty() => {
            // The mark would send the picture again, as if it came with this message. A private
            // run keeps it, because there the whole mark is taken out before anything is sent.
            let digest = match place.is_private() {
                true => digest.trim().to_owned(),
                false => digest.trim().replace("[image: ", "[earlier image: "),
            };
            format!("Compacted context from earlier turns:\n{digest}\n\n{prompt_body}")
        }
        _ => prompt_body,
    };
    let effective_prompt = if alpha_delegate_only {
        alpha_lock_prompt(&effective_prompt)
    } else {
        effective_prompt
    };
    let started_prompt = if notice_text.is_empty() {
        follow_up.text().to_owned()
    } else if user_follow_up.trim().is_empty() {
        notice_text
    } else {
        format!("{notice_text}\n\n{user_follow_up}")
    };
    Ok(PreparedPrompt {
        raw_task_prompt: effective_prompt.clone(),
        turn_body: effective_prompt,
        started_prompt,
        pictures_text: user_follow_up,
        said_only_user_text,
        setup_trouble: Vec::new(),
        seq,
    })
}

fn project_git_baseline(
    place: &Place,
    project_root: &Path,
    worktree_handle: Option<&WorktreeHandle>,
    is_direct_mode: bool,
) -> (Option<NoRepo>, Option<String>) {
    let no_repo = missing_worktree(place, project_root, worktree_handle, is_direct_mode);
    // Without a repository to make a worktree from, the project's own files are the right ones.
    let initial_project_porcelain =
        if !is_direct_mode && worktree_handle.is_none() && no_repo.is_none() && !place.is_private()
        {
            git_status_porcelain(project_root)
        } else {
            None
        };
    (no_repo, initial_project_porcelain)
}

fn execute_turn(
    place: &Place,
    store: &SqliteStore,
    provider_adapter: &dyn CliAdapter,
    watchdog_adapter: Option<&dyn CliAdapter>,
    mut run: RunRecord,
    turn: TurnKind<'_>,
    on_progress: &mut dyn FnMut(RunProgress),
) -> Result<RunRecord, EngineError> {
    let common = turn.common();
    let (project_root, role_name, requested_merge_policy) = match &turn {
        TurnKind::New { options } => (
            options.project_root.clone(),
            options.role_name.clone(),
            options.merge_policy,
        ),
        TurnKind::FollowUp { .. } => (
            run.project_root.clone(),
            run.role_name.clone(),
            run.merge_policy,
        ),
    };

    let mut policy = common.permission_policy.clone();
    // Preserves the current call order on each path (new: bot turn then note_turn;
    // follow-up: note_turn then bot turn).
    match &turn {
        TurnKind::New { .. } => {
            if let Some(profile) = store.begin_bot_turn(&mut run, true)? {
                profile.limit(&mut policy);
            }
            store.note_turn(&run.id, common.approval_handler.is_some())?;
        }
        TurnKind::FollowUp { .. } => {
            store.note_turn(&run.id, common.approval_handler.is_some())?;
            if let Some(profile) = store.begin_bot_turn(&mut run, false)? {
                profile.limit(&mut policy);
            }
        }
    }
    let run_id = run.id.clone();
    let read_only = is_read_only_role(&role_name)
        || policy.mode == crate::permissions::PermissionMode::ReadOnly;
    let is_direct_mode = read_only || is_direct_role(&role_name);
    let max_attempts = if is_direct_mode {
        1
    } else {
        common.max_retries.saturating_add(1)
    };
    let run_name = run.name.clone().unwrap_or_else(|| run_id.clone());
    let _heartbeat_guard =
        RunHeartbeatGuard::start(store.clone(), run_id.clone(), DEFAULT_HEARTBEAT_INTERVAL);

    let fail = |err: EngineError, on_progress: &mut dyn FnMut(RunProgress)| {
        fail_pre_loop(
            &turn,
            store,
            common.data_dir,
            &run_id,
            max_attempts,
            err,
            on_progress,
        )
    };
    let config = match ProjectConfig::load_for_new_run(&project_root, common.data_dir) {
        Ok(config) => config,
        Err(err) => return Err(fail(err.into(), on_progress)),
    };
    configure_global_sandbox(common.data_dir, &config);

    let workspace = match prepare_turn_workspace(place, store, &run, &turn, is_direct_mode) {
        Ok(workspace) => workspace,
        Err(err) => return Err(fail(err, on_progress)),
    };
    let writer = workspace
        .worktree_handle
        .as_ref()
        .map(|h| crate::workspace::lock_writer(&h.worktree_path))
        .transpose()
        .map_err(|err| fail(err.into(), on_progress))?;
    if let TurnKind::FollowUp { is_follow_up, .. } = &turn {
        guard_waiting_folder_and_session(
            store,
            &mut run,
            &project_root,
            &workspace.exec_dir,
            *is_follow_up,
        )?;
    }
    if let Err(err) = store.set_last_exec_dir(&run_id, &workspace.exec_dir) {
        eprintln!("dingo: failed to record exec dir for {run_id}: {err}");
    }

    let _lifecycle_guard = RunLifecycleGuard::start(
        place,
        &run_id,
        match &turn {
            TurnKind::New { .. } => Some(run_name.as_str()),
            TurnKind::FollowUp { .. } => run.name.as_deref(),
        },
        &project_root,
        &workspace.exec_dir,
        common.data_dir,
    );

    // Nobody could do the work for it in a private session.
    let alpha_delegate_only = !place.is_private() && alpha_delegate_only_for(&role_name, &config);
    let merge_policy = merge_policy_after(requested_merge_policy, common.verify);
    let (prepared, recorder, no_repo, initial_project_porcelain) = match &turn {
        TurnKind::New { options } => {
            emit_run_started(
                on_progress,
                &run_id,
                options.parent_run_id.as_deref(),
                &role_name,
                options.provider,
                common.watchdog,
                is_direct_mode,
                run.prompt.clone(),
                Some(run_name),
                &workspace.exec_dir,
                workspace
                    .worktree_handle
                    .as_ref()
                    .map(|h| h.worktree_path.clone()),
            );
            let prepared = prepare_new_turn_prompt(
                store,
                &config,
                options,
                &run.prompt,
                workspace.worktree_handle.as_ref(),
                workspace.created_worktree,
                on_progress,
            );
            let (no_repo, initial_project_porcelain) = project_git_baseline(
                place,
                &project_root,
                workspace.worktree_handle.as_ref(),
                is_direct_mode,
            );
            // Started after worktree setup so the first snapshot includes copied files and setup output.
            let recorder = start_turn_recorder(
                store,
                &workspace.exec_dir,
                &run_id,
                read_only,
                place.is_private(),
                alpha_delegate_only,
                workspace.worktree_handle.as_ref(),
                Some(1),
            );
            (prepared, recorder, no_repo, initial_project_porcelain)
        }
        TurnKind::FollowUp {
            options,
            follow_up,
            is_follow_up,
        } => {
            let (include_prompt, existing_events) = active_transcript(store.list_events(&run.id)?);
            // Notifications are not user turns. Missing checkpoints must not shift later turns.
            let turn_seq = is_follow_up.then(|| {
                existing_events.iter().filter(|e| user_message(e)).count() as u32
                    + u32::from(include_prompt && !run.prompt.is_empty())
                    + 1
            });
            let recorder = start_turn_recorder(
                store,
                &workspace.exec_dir,
                &run_id,
                read_only,
                place.is_private(),
                alpha_delegate_only,
                workspace.worktree_handle.as_ref(),
                turn_seq,
            );
            maybe_auto_compact(
                store,
                &mut run,
                provider_adapter,
                &config,
                &existing_events,
                options,
                on_progress,
            )?;
            let prepared = prepare_follow_up_prompt(
                place,
                store,
                &run,
                common.data_dir,
                follow_up,
                *is_follow_up,
                alpha_delegate_only,
            )?;
            let (no_repo, initial_project_porcelain) = project_git_baseline(
                place,
                &project_root,
                workspace.worktree_handle.as_ref(),
                is_direct_mode,
            );
            emit_run_started(
                on_progress,
                &run_id,
                run.parent_run_id.as_deref(),
                &role_name,
                run.provider,
                common.watchdog,
                is_direct_mode,
                prepared.started_prompt.clone(),
                run.name.clone(),
                &workspace.exec_dir,
                workspace
                    .worktree_handle
                    .as_ref()
                    .map(|h| h.worktree_path.clone())
                    .or_else(|| run.worktree_path.clone().filter(|p| p.exists())),
            );
            (prepared, recorder, no_repo, initial_project_porcelain)
        }
    };

    // Preserves the current difference: new turns inspect options.permission_policy before
    // begin_bot_turn limits `policy`, while follow-ups inspect the limited `policy`.
    let tools_read_only = match &turn {
        TurnKind::New { options } => {
            options.permission_policy.mode == crate::permissions::PermissionMode::ReadOnly
        }
        TurnKind::FollowUp { .. } => policy.mode == crate::permissions::PermissionMode::ReadOnly,
    };
    let frozen_system_instructions = if place.is_private() {
        Some(crate::private_run::instructions(
            &workspace.exec_dir,
            &role_name,
        ))
    } else {
        build_effective_role_instructions_with_data_dir(
            &project_root,
            &workspace.exec_dir,
            Some(common.data_dir),
            &role_name,
            common.role_instructions,
            &crate::session_tools::names_in_session(
                provider_adapter.kind(),
                common.approval_handler.is_some(),
                tools_read_only,
                alpha_delegate_only,
            ),
        )
    };

    let actor = match &turn {
        TurnKind::New { options } if run.bot_id.is_none() => options.actor.clone(),
        _ => ActorContext::for_execution(&run, alpha_delegate_only),
    };
    let session_id = match &turn {
        TurnKind::New { .. } => None,
        TurnKind::FollowUp { .. } => run.session_id.clone(),
    };
    let initial_status = match &turn {
        TurnKind::New { .. } => RunStatus::Queued,
        TurnKind::FollowUp { .. } => run.status,
    };

    let mut ctx = RunContext {
        place,
        store,
        config: &config,
        run_id: &run_id,
        role_name: &role_name,
        data_dir: common.data_dir,
        project_root: &project_root,
        seq: prepared.seq,
        max_attempts,
        max_tool_calls: common.max_tool_calls,
        cancel_flag: common.cancel_flag.clone(),
        permission_policy: &policy,
        approval_handler: common.approval_handler.clone(),
        session_id,
        shortened: false,
        cached_quota_snapshot: None,
        fetch_live_quota_for_fallback: true,
        adapter_retry_max: DEFAULT_ADAPTER_MAX_RETRIES,
        backoff_base_ms: DEFAULT_BACKOFF_BASE_MS,
        backoff_cap_ms: DEFAULT_BACKOFF_CAP_MS,
        fallback_adapter_factory: None,
        alpha_delegate_only,
        actor,
        turn_end: TurnEnd {
            recorder,
            hook_dir: may_run_finish_hooks(&role_name, &policy).then(|| workspace.exec_dir.clone()),
            merges: !is_direct_mode && merge_policy == MergePolicy::AutoMerge,
            brings_results: place.is_private(),
        },
        on_progress,
    };

    if let Some(reason) = &no_repo {
        ctx.warn_about_missing_worktree(reason, watchdog_adapter.is_some());
    }
    ctx.warn_about_skipped_files(&role_name);
    ctx.warn_about_pictures(&prepared.pictures_text);
    if let Some(notice) = ctx.place.added_notice() {
        ctx.emit_system_notice(warning(notice));
    }
    for trouble in &prepared.setup_trouble {
        ctx.emit_system_notice(warning(trouble));
    }
    let no_verify = VerifyConfig::default();
    let outcome = run_execution_loop(
        &mut ctx,
        provider_adapter,
        if is_direct_mode {
            None
        } else {
            watchdog_adapter
        },
        &LoopParams {
            initial_status,
            primary_role: &role_name,
            raw_task_prompt: &prepared.raw_task_prompt,
            turn_body: &prepared.turn_body,
            said: prepared
                .said_only_user_text
                .then_some(&prepared.pictures_text),
            run_started_ms: run.created_at_ms,
            exec_dir: &workspace.exec_dir,
            worktree_handle: workspace.worktree_handle.as_ref(),
            owns_worktree: workspace.owns_worktree,
            initial_project_porcelain: initial_project_porcelain.as_deref(),
            verify: if is_direct_mode {
                &no_verify
            } else {
                common.verify
            },
            role_instructions: frozen_system_instructions.as_deref(),
            watchdog_instructions: common.watchdog_instructions,
        },
    );
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(err) => {
            notify_parent_best_effort(store, common.data_dir, &run_id);
            return Err(err);
        }
    };

    drop(writer);
    if outcome.status == RunStatus::Waiting {
        return Ok(store
            .get_run(&run_id)?
            .ok_or_else(|| StoreError::RunNotFound(run_id.clone()))?);
    }
    if let Err(err) = finalize_run(
        &mut ctx,
        &config,
        &outcome,
        is_direct_mode,
        merge_policy,
        workspace.worktree_handle.as_ref(),
        max_attempts,
    ) {
        notify_parent_best_effort(store, common.data_dir, &run_id);
        return Err(err);
    }

    let record = store
        .get_run(&run_id)?
        .ok_or_else(|| StoreError::RunNotFound(run_id.clone()))?;
    notify_parent_best_effort(store, common.data_dir, &run_id);
    Ok(record)
}

fn notify_parent_best_effort(store: &SqliteStore, data_dir: &Path, run_id: &str) {
    if let Err(err) = crate::parent_notify::notify_parent_for_run(store, data_dir, run_id) {
        eprintln!("dingo: failed to notify parent of run {run_id} completion: {err}");
    }
}

/// Work whose verification was skipped waits for a manual merge.
fn merge_policy_after(requested: MergePolicy, verify: &VerifyConfig) -> MergePolicy {
    match verify.require_approved() {
        Ok(()) => requested,
        Err(_) => MergePolicy::ManualApproval,
    }
}

#[allow(clippy::too_many_arguments)]
fn finalize_run(
    ctx: &mut RunContext<'_>,
    config: &ProjectConfig,
    outcome: &LoopOutcome,
    is_direct_mode: bool,
    merge_policy: MergePolicy,
    worktree_handle: Option<&WorktreeHandle>,
    max_attempts: u32,
) -> Result<(), EngineError> {
    let waiting_hooks = ctx.turn_end.hook_dir.take();
    let merges = outcome.ready_for_merge
        && !is_direct_mode
        && merge_policy == MergePolicy::AutoMerge
        && !matches!(ctx.store.get_run(ctx.run_id), Ok(Some(run))
            if crate::diff_review::merge_objection(ctx.data_dir, &run).is_some())
        && auto_merge_approved(ctx, worktree_handle);
    let merge_result = merges.then(|| match worktree_handle {
        Some(handle) => {
            let (branch, base) = (&handle.branch_name, &handle.base_branch);
            let stacked = Stacked::on(ctx.store, &handle.repo_root, Some(branch), Some(base));
            merge_worktree_branch(&handle.repo_root, Some(&handle.worktree_path), branch, base)?;
            let _ = stacked.forget(ctx.store, ctx.run_id);
            Ok::<(), WorkspaceError>(())
        }
        None => Ok(()),
    });
    if let Some(Ok(())) = merge_result {
        if let Some(handle) = worktree_handle {
            // A child's row does not name the session worktree it merged.
            let _ = ctx.store.delete_checkpoints_in_dir(&handle.worktree_path);
        }
        ctx.transition(
            outcome.status,
            RunStatus::Completed,
            max_attempts,
            outcome.final_summary.as_deref(),
            None,
        )?;
        if let Some(dir) = waiting_hooks {
            run_on_finish_hooks(ctx, &dir);
        }
    } else {
        if let Some(dir) = waiting_hooks {
            // What they change belongs to the turn that is recorded already.
            let writes = turn_writes(ctx.alpha_delegate_only, worktree_handle);
            ctx.turn_end = TurnEnd {
                recorder: TurnRecorder::start(ctx.store, &dir, ctx.run_id, None, writes),
                hook_dir: Some(dir),
                ..TurnEnd::default()
            };
            ctx.close_turn(outcome.status);
        }
        if let Some(Err(err)) = merge_result {
            let err_msg = format!("auto-merge failed: {err}");
            ctx.transition(
                outcome.status,
                RunStatus::Failed,
                max_attempts,
                outcome.final_summary.as_deref(),
                Some(&err_msg),
            )?;
        }
    }
    if may_run_finish_hooks(ctx.role_name, ctx.permission_policy) && !ctx.place.is_private() {
        evaluate_run_docs_gate(ctx, config, ctx.role_name);
    }
    let _ = crate::memory::capture_run_handoff(ctx.store, ctx.run_id, "run_finished");
    Ok(())
}

fn may_run_finish_hooks(role_name: &str, policy: &PermissionPolicy) -> bool {
    !is_read_only_role(role_name) && policy.mode != crate::permissions::PermissionMode::ReadOnly
}

/// Whether an `AutoMerge` policy may merge without asking anyone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AutoMergeGate {
    /// A human operator explicitly chose `--auto-merge` for this run.
    Implicit,
    /// Merging into the base branch is an external write: bots, children and any actor
    /// without `Admin` need a separate approval.
    NeedsApproval,
}

pub(crate) fn auto_merge_gate(actor: &ActorContext) -> AutoMergeGate {
    if !actor.is_bot() && actor.has(Capability::Admin) {
        AutoMergeGate::Implicit
    } else {
        AutoMergeGate::NeedsApproval
    }
}

/// Resolves the auto-merge gate, asking the approval handler when one is attached. Without
/// an approval the run stays ready for a manual merge.
fn auto_merge_approved(ctx: &RunContext<'_>, worktree_handle: Option<&WorktreeHandle>) -> bool {
    if auto_merge_gate(&ctx.actor) == AutoMergeGate::Implicit {
        return true;
    }
    let Some(handler) = ctx.approval_handler.as_ref() else {
        return false;
    };
    let (branch, base) = worktree_handle
        .map(|h| (h.branch_name.as_str(), h.base_branch.as_str()))
        .unwrap_or(("", ""));
    handler(ApprovalRequest {
        request_id: Uuid::new_v4().to_string(),
        run_id: ctx.run_id.to_owned(),
        tool_name: "auto_merge".to_owned(),
        summary: format!("Merge branch '{branch}' into '{base}'?"),
        input_preview: format!("{branch} -> {base}"),
        input_json: serde_json::json!({ "branch": branch, "base": base }).to_string(),
    })
}

fn run_on_finish_hooks(ctx: &mut RunContext<'_>, work_dir: &Path) {
    let (cfg, role_name) = (ctx.config, ctx.role_name);
    if cfg.hooks.on_finish.is_empty() {
        return;
    }
    // A merge removes the worktree of the run.
    let work_dir = match work_dir.exists() {
        true => work_dir,
        false => ctx.project_root,
    };

    let hook_timeout = Duration::from_secs(cfg.timeouts.hook_secs);
    let opts = RunCommandOptions {
        wall_timeout: Some(hook_timeout),
        idle_timeout: None,
        ..RunCommandOptions::default()
    };

    for raw_cmd in &cfg.hooks.on_finish {
        let trimmed = raw_cmd.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cmd = crate::sandbox::confined(crate::process::shell_command(trimmed));
        let ran = cmd.and_then(|mut cmd| {
            cmd.current_dir(work_dir)
                .env("DINGO_RUN_ID", ctx.run_id)
                .env("DINGO_ROLE", role_name)
                .env("DINGO_PROJECT_ROOT", ctx.project_root);
            BuildDirs::of(ctx.project_root, work_dir).set_on(&mut cmd);
            run_command_capture(cmd, &opts, ctx.cancel_flag.as_ref())
        });

        let notice = match ran {
            Ok(out) if out.success() => None,
            Ok(out) if out.timed_out => Some(format!(
                "[on_finish hook `{trimmed}` timed out after {}s]\n{}",
                cfg.timeouts.hook_secs,
                out.stderr.trim()
            )),
            Ok(out) if out.cancelled => Some(format!("[on_finish hook `{trimmed}` cancelled]")),
            Ok(out) => {
                let code = out.exit_code.unwrap_or(-1);
                Some(format!(
                    "[on_finish hook `{trimmed}` exited with {code}]\n{}",
                    out.stderr
                ))
            }
            Err(err) => Some(format!(
                "[on_finish hook `{trimmed}` failed to spawn: {err}]"
            )),
        };

        if let Some(text) = notice {
            let event = AgentEvent::TextDelta { text };
            if ctx
                .store
                .append_event(ctx.run_id, ctx.seq, role_name, &event)
                .is_ok()
            {
                ctx.seq += 1;
                (ctx.on_progress)(RunProgress::Agent {
                    role: role_name.to_owned(),
                    event,
                });
            }
        }
    }
}

fn evaluate_run_docs_gate(ctx: &mut RunContext<'_>, cfg: &ProjectConfig, role_name: &str) {
    if is_read_only_role(role_name) || !cfg.docs.enabled {
        return;
    }

    let events = ctx.store.list_events(ctx.run_id).unwrap_or_default();
    let mut touched = Vec::new();
    for ev in events {
        if let AgentEvent::ToolCall { name, input } = ev.event {
            if matches!(name.as_str(), "write" | "edit") {
                if let Some(p) = input
                    .get("file_path")
                    .or_else(|| input.get("path"))
                    .and_then(|v| v.as_str())
                {
                    let trimmed = p.trim();
                    if !trimmed.is_empty() {
                        touched.push(trimmed.to_owned());
                    }
                }
            }
        }
    }

    if let Ok(Some(gate)) =
        crate::docs::evaluate_and_record_docs_gate(ctx.project_root, "run_finished", Some(&touched))
    {
        let mut summary_parts = Vec::new();
        if !gate.changed_code_files.is_empty() {
            summary_parts.push(format!(
                "{} code file(s) changed without wiki update",
                gate.changed_code_files.len()
            ));
        }
        if !gate.broken_links.is_empty() {
            summary_parts.push(format!("{} broken link(s)", gate.broken_links.len()));
        }
        if !gate.orphan_pages.is_empty() {
            summary_parts.push(format!("{} orphan page(s)", gate.orphan_pages.len()));
        }
        if !gate.taxonomy_warnings.is_empty() {
            summary_parts.push(format!(
                "{} taxonomy warning(s)",
                gate.taxonomy_warnings.len()
            ));
        }
        let text = format!(
            "[docs-gate] {} (run `dingo docs check` or `/docs check`)",
            summary_parts.join(", ")
        );
        ctx.emit_system_notice(text);
    }
}

/// Drops a provider `session_id` that was issued in a different working directory.
///
/// A CLI session remembers the directory and permission profile it started with. After a
/// merge or worktree cleanup that directory is gone, so resuming the old thread makes the
/// CLI write into a deleted path (or refuse the main checkout). The conversation is folded
/// into `compacted_context` first, so the next turn keeps its context.
fn reset_session_when_exec_dir_changes(
    store: &SqliteStore,
    run: &mut RunRecord,
    previous: Option<&Path>,
    exec_dir: &Path,
) -> Result<bool, EngineError> {
    if run.session_id.is_none() {
        return Ok(false);
    }
    let Some(previous) = previous else {
        return Ok(false);
    };
    if same_exec_dir(previous, exec_dir) {
        return Ok(false);
    }

    let digest = build_compaction_digest(store, run, None)?;
    if digest.trim().is_empty() {
        store.clear_run_session_id(&run.id)?;
    } else {
        store.set_compacted_context(&run.id, &digest)?;
        run.compacted_context = Some(digest);
    }
    run.session_id = None;

    let seq = store.next_event_seq(&run.id)?;
    store.append_event(
        &run.id,
        seq,
        "system",
        &AgentEvent::Completed {
            summary: Some(format!(
                "[workdir changed: {} -> {}; earlier turns compacted, fresh session]",
                previous.display(),
                exec_dir.display()
            )),
        },
    )?;
    Ok(true)
}

/// Continues an existing run with a follow-up prompt, reusing its worktree and provider session ID.
pub fn continue_run(
    store: &SqliteStore,
    run_id: &str,
    provider_adapter: &dyn CliAdapter,
    watchdog_adapter: Option<&dyn CliAdapter>,
    options: &ContinueOptions,
    on_progress: &mut dyn FnMut(RunProgress),
) -> Result<RunRecord, EngineError> {
    let run = store
        .get_run(run_id)?
        .ok_or_else(|| StoreError::RunNotFound(run_id.to_owned()))?;

    run.status
        .transition_to(RunStatus::Running)
        .map_err(|e| EngineError::InvalidTransition {
            from: e.from,
            to: e.to,
        })?;
    // Only a message of the user lets a stopped run go on. It can be stopped while it starts.
    if run.status == RunStatus::Cancelled && options.follow_up_prompt.is_blank() {
        return Err(EngineError::InvalidTransition {
            from: run.status,
            to: RunStatus::Running,
        });
    }
    let place = Place::enter(&Start {
        run_id: &run.id,
        data_dir: &options.data_dir,
        project_root: &run.project_root,
        provider: provider_adapter.kind(),
        parent: run.parent_run_id.as_deref(),
        trigger: run.trigger.as_deref(),
    })?;
    // Before anything is stored.
    let follow_up = (options.follow_up_prompt).accept(&options.data_dir, &run.project_root)?;
    let is_follow_up = !options.follow_up_prompt.is_blank();
    execute_turn(
        &place,
        store,
        provider_adapter,
        watchdog_adapter,
        run,
        TurnKind::FollowUp {
            options,
            follow_up,
            is_follow_up,
        },
        on_progress,
    )
}

fn build_review_prompt(
    task_prompt: &str,
    provider_output: &str,
    verifications: &[VerificationResult],
    diff_text: &str,
    about_decisions: Option<&str>,
) -> String {
    let mut prompt = String::new();
    let _ = writeln!(prompt, "Review the completed task changes.");
    let _ = writeln!(prompt, "\nOriginal task:\n{task_prompt}");

    if provider_output.trim().is_empty() {
        let _ = writeln!(prompt, "\nBackend output:\n(no backend text output)");
    } else {
        let clipped_output = clip_with_marker(
            provider_output.trim(),
            MAX_REVIEW_PROVIDER_OUTPUT_BYTES,
            "output",
        );
        let _ = writeln!(prompt, "\nBackend output:\n{clipped_output}");
    }

    if !verifications.is_empty() {
        let _ = writeln!(prompt, "\nVerification results:");
        for res in verifications {
            let _ = writeln!(prompt, "- [{}] `{}`", res.label(), res.command);
        }
    }

    if diff_text.trim().is_empty() {
        let _ = writeln!(
            prompt,
            "\nGit diff:\n(no file changes committed on worktree branch)"
        );
    } else {
        let clipped = clip_with_marker(diff_text, MAX_REVIEW_DIFF_BYTES, "diff");
        let _ = writeln!(prompt, "\nGit diff:\n```diff\n{clipped}\n```");
    }

    if let Some(ask) = about_decisions {
        let _ = writeln!(prompt, "\n{ask}");
    }

    let _ = write!(
        prompt,
        "\nInspect the changes above for correctness and regressions. End your response with a final line containing exactly `VERDICT: APPROVE` or `VERDICT: REJECT: <reason>`."
    );
    prompt
}

/// Deterministically clips `input` to at most `max_bytes` (plus a fixed marker line).
///
/// The cut lands on a UTF-8 boundary; for multi-line text it is pulled back to the last full
/// line so hunks are never split mid-line. The marker states the kept and total byte counts, so
/// the Watchdog knows the input is partial and identical inputs always yield identical prompts.
fn clip_with_marker(input: &str, max_bytes: usize, what: &str) -> String {
    if input.len() <= max_bytes {
        return input.to_owned();
    }
    let mut kept = truncate_utf8_bytes(input, max_bytes);
    if let Some(idx) = kept.rfind('\n') {
        kept = &kept[..idx];
    }
    format!(
        "{kept}\n[{what} truncated: showing {} of {} bytes]",
        kept.len(),
        input.len()
    )
}

fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> &str {
    if input.len() <= max_bytes {
        return input;
    }
    let mut end = max_bytes;
    while !input.is_char_boundary(end) {
        end -= 1;
    }
    &input[..end]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::env;
    use std::fs;
    use std::path::Path;
    use std::process::Command;

    fn verify_file_exists_command(path: &str) -> String {
        if cfg!(windows) {
            format!("if exist {path} (exit 0) else (exit 1)")
        } else {
            format!("test -f {path}")
        }
    }

    fn verify_fail_command() -> String {
        if cfg!(windows) {
            "exit 1".to_owned()
        } else {
            "false".to_owned()
        }
    }

    struct ScriptedAdapter {
        kind: ProviderId,
        responses: RefCell<Vec<Vec<AgentEvent>>>,
        write_file_on_call: Option<(&'static str, &'static str)>,
    }

    impl ScriptedAdapter {
        fn new(kind: ProviderId, responses: Vec<Vec<AgentEvent>>) -> Self {
            Self {
                kind,
                responses: RefCell::new(responses),
                write_file_on_call: None,
            }
        }
    }

    impl CliAdapter for ScriptedAdapter {
        fn kind(&self) -> ProviderId {
            self.kind
        }

        fn run(
            &self,
            request: &AdapterRequest,
            on_event: &mut dyn FnMut(AgentEvent),
        ) -> Result<(), AdapterError> {
            if let Some((filename, content)) = self.write_file_on_call {
                fs::write(request.working_dir.join(filename), content)?;
            }

            let mut queue = self.responses.borrow_mut();
            let batch = if queue.is_empty() {
                Vec::new()
            } else {
                queue.remove(0)
            };

            for event in batch {
                on_event(event);
            }
            Ok(())
        }
    }

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let dir = env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn git_ok(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn a_turn_whose_every_step_was_refused_did_no_work() {
        let seen = |results: &[(&str, &str, bool)]| {
            let mut work = WorkSeen::default();
            for (tool, output, is_error) in results {
                work.note(tool, output, *is_error);
            }
            work.blocked()
        };
        let refused = ("bash", "permission denied by user for 'bash'", true);
        let blocked = seen(&[
            refused,
            ("mcp__dingo_session__read_decisions", "none", false),
            refused,
        ]);
        assert!(blocked.unwrap().starts_with("All 2 steps"));
        assert!(seen(&[("Bash", "This command requires approval", true)]).is_some());

        assert_eq!(seen(&[]), None);
        assert_eq!(seen(&[refused, ("edit", "edited a", false)]), None);
        assert_eq!(seen(&[refused, ("bash", "test failed", true)]), None);
        // It read files and answered.
        assert_eq!(seen(&[refused, ("Read", "text", false)]), None);
        let partly = "ls: closed: Operation not permitted\nsrc:\nmain.rs";
        assert_eq!(seen(&[("bash", partly, true)]), None);
    }

    #[test]
    fn allows_valid_lifecycle_transitions() {
        assert!(RunStatus::Queued.can_transition_to(RunStatus::Running));
        assert!(RunStatus::Running.can_transition_to(RunStatus::Verifying));
        assert!(RunStatus::Verifying.can_transition_to(RunStatus::Reviewing));
        assert!(RunStatus::Verifying.can_transition_to(RunStatus::ReadyForMerge));
        assert!(RunStatus::Verifying.can_transition_to(RunStatus::Completed));
        assert!(RunStatus::Verifying.can_transition_to(RunStatus::Running));
        assert!(RunStatus::Reviewing.can_transition_to(RunStatus::ReadyForMerge));
        assert!(RunStatus::Reviewing.can_transition_to(RunStatus::Completed));
        assert!(RunStatus::Reviewing.can_transition_to(RunStatus::Running));
        assert!(RunStatus::ReadyForMerge.can_transition_to(RunStatus::Completed));
        assert!(RunStatus::ReadyForMerge.can_transition_to(RunStatus::Running));
        assert!(RunStatus::Completed.can_transition_to(RunStatus::Running));
        assert!(RunStatus::Failed.can_transition_to(RunStatus::Running));
        assert!(RunStatus::Cancelled.can_transition_to(RunStatus::Running));
        assert!(RunStatus::Running.can_transition_to(RunStatus::Failed));
        assert!(RunStatus::Queued.can_transition_to(RunStatus::Cancelled));
    }

    #[test]
    fn internal_error_guard_never_overwrites_completed_or_cancelled() {
        let store = SqliteStore::open_in_memory().expect("open store");
        for (id, seed, expected) in [
            ("g-running", RunStatus::Running, RunStatus::Failed),
            ("g-done", RunStatus::Completed, RunStatus::Completed),
            ("g-cancelled", RunStatus::Cancelled, RunStatus::Cancelled),
        ] {
            store
                .insert_run(&RunRecord {
                    routing: None,
                    bot_id: None,
                    bot_revision_id: None,
                    project_id: None,
                    trigger: None,
                    id: id.to_owned(),
                    parent_run_id: None,
                    role_name: "hunter".to_owned(),
                    project_root: PathBuf::from("/tmp/repo"),
                    prompt: "Task".to_owned(),
                    provider: ProviderId::OPENCODE,
                    watchdog: None,
                    status: seed,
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
                    created_at_ms: now_ms(),
                    updated_at_ms: now_ms(),
                    summary: None,
                    error: None,
                    worktree_path: None,
                    branch_name: None,
                    base_branch: None,
                    name: None,
                })
                .expect("insert");
            assert_eq!(mark_run_failed(&store, id, "boom"), expected, "{id}");
            let stored = store.get_run(id).expect("get").expect("exists");
            assert_eq!(stored.status, expected, "{id}");
            assert_eq!(
                stored.error.is_some(),
                expected == RunStatus::Failed,
                "{id}"
            );
        }
    }

    #[test]
    fn rejects_invalid_and_terminal_transitions() {
        assert!(!RunStatus::Queued.can_transition_to(RunStatus::Completed));
        assert!(!RunStatus::Running.can_transition_to(RunStatus::ReadyForMerge));
        assert!(!RunStatus::Completed.can_transition_to(RunStatus::Verifying));
        assert!(!RunStatus::Failed.can_transition_to(RunStatus::Queued));
        assert!(!RunStatus::Cancelled.can_transition_to(RunStatus::Queued));
        assert_eq!(
            RunStatus::Queued.transition_to(RunStatus::Running),
            Ok(RunStatus::Running)
        );
        assert_eq!(
            RunStatus::Queued.transition_to(RunStatus::Completed),
            Err(InvalidRunTransition {
                from: RunStatus::Queued,
                to: RunStatus::Completed
            })
        );
        assert!(RunStatus::Running
            .transition_to(RunStatus::Running)
            .is_err());
        assert!(RunStatus::Completed.is_terminal());
        assert!(RunStatus::Failed.is_terminal());
        assert!(RunStatus::Cancelled.is_terminal());
        assert!(!RunStatus::Running.is_terminal());
        assert!(!RunStatus::Waiting.is_terminal());
        assert!(RunStatus::Waiting.can_transition_to(RunStatus::Cancelled));
        assert!(!RunStatus::Completed.can_transition_to(RunStatus::Waiting));
    }

    #[test]
    fn parses_review_verdicts() {
        assert_eq!(
            parse_review_verdict("Looks clean.\nVERDICT: APPROVE"),
            ReviewVerdict::Approve
        );
        assert_eq!(
            parse_review_verdict("Looks clean.\nVERDICT: APPROVED"),
            ReviewVerdict::Approve
        );
        assert_eq!(
            parse_review_verdict("**verdict: approve**"),
            ReviewVerdict::Approve
        );
        assert_eq!(
            parse_review_verdict("**VERDICT:** APPROVED"),
            ReviewVerdict::Approve
        );
        assert_eq!(
            parse_review_verdict("VERDICT: APPROVED."),
            ReviewVerdict::Approve
        );
        assert_eq!(
            parse_review_verdict("VERDICT: REJECT"),
            ReviewVerdict::Reject("watchdog rejected changes".to_owned())
        );
        assert_eq!(
            parse_review_verdict("VERDICT: REJECTED"),
            ReviewVerdict::Reject("watchdog rejected changes".to_owned())
        );
        assert_eq!(
            parse_review_verdict("Missing edge case.\nVERDICT: REJECT: add null check"),
            ReviewVerdict::Reject("add null check".to_owned())
        );
        assert_eq!(
            parse_review_verdict("VERDICT: REJECTED: fix tests"),
            ReviewVerdict::Reject("fix tests".to_owned())
        );
        assert_eq!(
            parse_review_verdict("VERDICT: REJECTED — missing validation"),
            ReviewVerdict::Reject("missing validation".to_owned())
        );
        assert_eq!(
            parse_review_verdict("**VERDICT:** REJECTED - broken build"),
            ReviewVerdict::Reject("broken build".to_owned())
        );
        assert!(matches!(
            parse_review_verdict("No verdict line here."),
            ReviewVerdict::Reject(_)
        ));
    }

    #[test]
    fn parse_review_verdict_enforces_strict_json_schema() {
        assert_eq!(
            parse_review_verdict(r#"{"verdict":"APPROVE"}"#),
            ReviewVerdict::Approve
        );
        assert_eq!(
            parse_review_verdict(
                "Summary\n```json\n{\"verdict\": \"REJECT\", \"issues\": [\"missing test\", \"race\"]}\n```"
            ),
            ReviewVerdict::Reject("missing test; race".to_owned())
        );
        // Unknown fields must fail (`additionalProperties: false` / `deny_unknown_fields`).
        let unknown_field =
            parse_review_verdict(r#"{"verdict":"APPROVE","unexpected_field":true}"#);
        assert!(
            matches!(unknown_field, ReviewVerdict::Reject(ref msg) if msg.contains("invalid structured review verdict JSON")),
            "{unknown_field:?}"
        );
        // Invalid enum value must fail.
        let bad_enum = parse_review_verdict(r#"{"verdict":"MAYBE"}"#);
        assert!(
            matches!(bad_enum, ReviewVerdict::Reject(ref msg) if msg.contains("invalid structured review verdict value")),
            "{bad_enum:?}"
        );
    }

    #[test]
    fn execute_run_with_watchdog_approves_and_persists() {
        let store = SqliteStore::open_in_memory().expect("open store");
        let data_dir = TempDirGuard::new("dingo-eng-data");
        let work_dir = TempDirGuard::new("dingo-eng-work");

        let provider = ScriptedAdapter::new(
            ProviderId::OPENCODE,
            vec![vec![
                AgentEvent::Started {
                    cli: ProviderId::OPENCODE,
                    model: None,
                    session_id: None,
                },
                AgentEvent::TextDelta {
                    text: "Implemented feature".to_owned(),
                },
                AgentEvent::Usage {
                    input_tokens: 40,
                    output_tokens: 10,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                    cumulative: false,
                },
                AgentEvent::Completed { summary: None },
            ]],
        );

        let watchdog = ScriptedAdapter::new(
            ProviderId::CLAUDE,
            vec![vec![
                AgentEvent::Started {
                    cli: ProviderId::CLAUDE,
                    model: Some("sonnet".to_owned()),
                    session_id: None,
                },
                AgentEvent::TextDelta {
                    text: "Looks good.\nVERDICT: APPROVE".to_owned(),
                },
                AgentEvent::Usage {
                    input_tokens: 20,
                    output_tokens: 5,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                    cumulative: false,
                },
                AgentEvent::Completed { summary: None },
            ]],
        );

        let options = RunOptions {
            actor: crate::actor::ActorContext::user(),
            project_root: work_dir.0.clone(),
            data_dir: data_dir.0.clone(),
            parent_run_id: None,
            role_name: "hunter".to_owned(),
            prompt: "Build feature".into(),
            provider: ProviderId::OPENCODE,
            watchdog: Some(ProviderId::CLAUDE),
            merge_policy: MergePolicy::ManualApproval,
            isolated_worktree: false,
            max_retries: 1,
            max_tool_calls: 80,
            verify: vec!["echo ok".to_owned()].into(),
            role_instructions: None,
            watchdog_instructions: None,
            cancel_flag: None,
            permission_policy: PermissionPolicy::default(),
            approval_handler: None,
        };

        let mut saw_approved = false;
        let record = execute_run(&store, &provider, Some(&watchdog), &options, &mut |p| {
            if let RunProgress::ReviewOutcome { approved: true, .. } = p {
                saw_approved = true;
            }
        })
        .expect("execute run");

        assert!(saw_approved);
        assert_eq!(record.status, RunStatus::Completed);
        assert_eq!(record.input_tokens, 60);
        assert_eq!(record.output_tokens, 15);
    }

    /// A command of the agent can make links while it works. What Dingo reads and writes itself
    /// after that must not follow them into a private folder.
    #[cfg(target_os = "macos")]
    #[test]
    fn links_made_during_a_run_do_not_lead_dingo_into_a_private_folder() {
        use crate::sandbox::{enter_private_folders, PrivateFolders};
        const SECRET: &str = "## Uydurma-4711";
        struct Agent {
            links: Option<PathBuf>,
            heard: RefCell<String>,
        }
        impl CliAdapter for Agent {
            fn kind(&self) -> ProviderId {
                ProviderId::OPENCODE
            }
            fn run(
                &self,
                request: &AdapterRequest,
                on_event: &mut dyn FnMut(AgentEvent),
            ) -> Result<(), AdapterError> {
                let told = request.role_instructions.clone().unwrap_or_default();
                *self.heard.borrow_mut() += &(told + &request.prompt);
                if let Some(secret) = &self.links {
                    for name in ["AGENTS.md", ".dingo/CONTEXT.md", ".remember/now.md"] {
                        let link = request.working_dir.join(name);
                        fs::create_dir_all(link.parent().unwrap())?;
                        let _ = fs::remove_file(&link);
                        std::os::unix::fs::symlink(secret, link)?;
                    }
                }
                let text = "VERDICT: APPROVE".to_owned();
                on_event(AgentEvent::TextDelta { text });
                Ok(())
            }
        }
        let run = |closed: bool| {
            let store = SqliteStore::open_in_memory().expect("open store");
            let data_dir = TempDirGuard::new("dingo-links-data");
            let project = TempDirGuard::new("dingo-links-work");
            let private = TempDirGuard::new("dingo-links-private");
            let secret = private.0.join("list.md");
            fs::write(&secret, SECRET).unwrap();
            let heard = RefCell::default;
            let links = Some(secret.clone());
            let (agent, watchdog) = (
                Agent {
                    links,
                    heard: heard(),
                },
                Agent {
                    links: None,
                    heard: heard(),
                },
            );
            let folders = closed.then(|| private.0.clone());
            let folders = PrivateFolders::close(folders.as_slice()).expect("close");
            let _closed = enter_private_folders(folders);
            let options = RunOptions {
                actor: ActorContext::user(),
                project_root: project.0.clone(),
                data_dir: data_dir.0.clone(),
                parent_run_id: None,
                role_name: "hunter".to_owned(),
                prompt: "Make the report".into(),
                provider: ProviderId::OPENCODE,
                watchdog: Some(ProviderId::OPENCODE),
                merge_policy: MergePolicy::ManualApproval,
                isolated_worktree: false,
                max_retries: 0,
                max_tool_calls: 80,
                verify: Vec::new().into(),
                role_instructions: None,
                watchdog_instructions: None,
                cancel_flag: None,
                permission_policy: PermissionPolicy::default(),
                approval_handler: None,
            };
            execute_run(&store, &agent, Some(&watchdog), &options, &mut |_| {}).expect("run");
            let heard = watchdog.heard.take();
            assert!(heard.contains("Make the report"), "{heard}");
            (heard, fs::read_to_string(&secret).unwrap())
        };
        let (heard, _) = run(false);
        assert!(
            heard.contains(SECRET),
            "the link itself does nothing: {heard}"
        );
        let (heard, file) = run(true);
        assert!(!heard.contains(SECRET), "{heard}");
        assert_eq!(file, SECRET);
    }

    /// The agent never hears of the task when Dingo cannot keep it out of a private folder.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_run_in_a_private_folder_does_not_start() {
        use crate::sandbox::{enter_private_folders, PrivateFolders};
        let store = SqliteStore::open_in_memory().expect("open store");
        let data_dir = TempDirGuard::new("dingo-private-data");
        let project = TempDirGuard::new("dingo-private-work");
        let says = |text: &str| vec![AgentEvent::TextDelta { text: text.into() }];
        let provider = ScriptedAdapter::new(ProviderId::OPENCODE, vec![says("1"), says("2")]);
        let options = RunOptions {
            actor: ActorContext::user(),
            project_root: project.0.clone(),
            data_dir: data_dir.0.clone(),
            parent_run_id: None,
            role_name: "hunter".to_owned(),
            prompt: "Read the list".into(),
            provider: ProviderId::OPENCODE,
            watchdog: None,
            merge_policy: MergePolicy::ManualApproval,
            isolated_worktree: false,
            max_retries: 0,
            max_tool_calls: 80,
            verify: Vec::new().into(),
            role_instructions: None,
            watchdog_instructions: None,
            cancel_flag: None,
            permission_policy: PermissionPolicy::default(),
            approval_handler: None,
        };
        let run = || execute_run(&store, &provider, None, &options, &mut |_| {});
        let before = run().expect("nothing is private yet");
        assert_eq!(provider.responses.borrow().len(), 1);

        let private = PrivateFolders::close(std::slice::from_ref(&project.0)).expect("close");
        let _closed = enter_private_folders(private);
        let refused = run().expect_err("a new run");
        assert!(
            matches!(refused, EngineError::PrivateFolders(_)),
            "{refused}"
        );
        let go_on = ContinueOptions {
            data_dir: data_dir.0.clone(),
            follow_up_prompt: "Go on".into(),
            watchdog: None,
            max_retries: 0,
            max_tool_calls: 80,
            context_window_tokens: 200_000,
            auto_compact_threshold_pct: 80,
            verify: Vec::new().into(),
            role_instructions: None,
            watchdog_instructions: None,
            cancel_flag: None,
            permission_policy: PermissionPolicy::default(),
            approval_handler: None,
        };
        let refused = continue_run(&store, &before.id, &provider, None, &go_on, &mut |_| {})
            .expect_err("the next turn");
        assert!(
            matches!(refused, EngineError::PrivateFolders(_)),
            "{refused}"
        );
        assert_eq!(provider.responses.borrow().len(), 1);
    }

    #[test]
    fn execute_run_retries_after_watchdog_rejection_then_approves() {
        let store = SqliteStore::open_in_memory().expect("open store");
        let data_dir = TempDirGuard::new("dingo-retry-data");
        let work_dir = TempDirGuard::new("dingo-retry-work");

        let provider = ScriptedAdapter::new(
            ProviderId::OPENCODE,
            vec![
                vec![AgentEvent::TextDelta {
                    text: "Attempt 1".to_owned(),
                }],
                vec![AgentEvent::TextDelta {
                    text: "Attempt 2".to_owned(),
                }],
            ],
        );
        let watchdog = ScriptedAdapter::new(
            ProviderId::CLAUDE,
            vec![
                vec![AgentEvent::TextDelta {
                    text: "VERDICT: REJECT: missing error handling".to_owned(),
                }],
                vec![AgentEvent::TextDelta {
                    text: "VERDICT: APPROVE".to_owned(),
                }],
            ],
        );

        let options = RunOptions {
            actor: crate::actor::ActorContext::user(),
            project_root: work_dir.0.clone(),
            data_dir: data_dir.0.clone(),
            parent_run_id: None,
            role_name: "hunter".to_owned(),
            prompt: "Fix bug".into(),
            provider: ProviderId::OPENCODE,
            watchdog: Some(ProviderId::CLAUDE),
            merge_policy: MergePolicy::ManualApproval,
            isolated_worktree: false,
            max_retries: 1,
            max_tool_calls: 80,
            verify: vec!["echo ok".to_owned()].into(),
            role_instructions: None,
            watchdog_instructions: None,
            cancel_flag: None,
            permission_policy: PermissionPolicy::default(),
            approval_handler: None,
        };

        let record = execute_run(&store, &provider, Some(&watchdog), &options, &mut |_| {})
            .expect("retry run");
        assert_eq!(record.status, RunStatus::Completed);
        assert_eq!(record.summary.as_deref(), Some("Attempt 2"));
    }

    #[test]
    fn execute_run_retries_after_verification_failure_then_succeeds() {
        let store = SqliteStore::open_in_memory().expect("open store");
        let data_dir = TempDirGuard::new("dingo-vretry-data");
        let work_dir = TempDirGuard::new("dingo-vretry-work");

        struct CreateFileOnSecondCall {
            calls: RefCell<u32>,
        }

        impl CliAdapter for CreateFileOnSecondCall {
            fn kind(&self) -> ProviderId {
                ProviderId::OPENCODE
            }

            fn run(
                &self,
                request: &AdapterRequest,
                on_event: &mut dyn FnMut(AgentEvent),
            ) -> Result<(), AdapterError> {
                let mut calls = self.calls.borrow_mut();
                *calls += 1;
                if *calls == 2 {
                    fs::write(request.working_dir.join("pass.flag"), "ok")?;
                    on_event(AgentEvent::TextDelta {
                        text: "Fixed".to_owned(),
                    });
                } else {
                    on_event(AgentEvent::TextDelta {
                        text: "First try".to_owned(),
                    });
                }
                Ok(())
            }
        }

        let provider = CreateFileOnSecondCall {
            calls: RefCell::new(0),
        };

        let options = RunOptions {
            actor: crate::actor::ActorContext::user(),
            project_root: work_dir.0.clone(),
            data_dir: data_dir.0.clone(),
            parent_run_id: None,
            role_name: "hunter".to_owned(),
            prompt: "Create pass.flag".into(),
            provider: ProviderId::OPENCODE,
            watchdog: None,
            merge_policy: MergePolicy::ManualApproval,
            isolated_worktree: false,
            max_retries: 1,
            max_tool_calls: 80,
            verify: vec![verify_file_exists_command("pass.flag")].into(),
            role_instructions: None,
            watchdog_instructions: None,
            cancel_flag: None,
            permission_policy: PermissionPolicy::default(),
            approval_handler: None,
        };

        let record =
            execute_run(&store, &provider, None, &options, &mut |_| {}).expect("verify retry run");
        assert_eq!(record.status, RunStatus::Completed);
        assert_eq!(record.summary.as_deref(), Some("Fixed"));
        let verifications = store
            .list_verifications(&record.id)
            .expect("list verifications");
        assert_eq!(verifications.len(), 2);
        assert!(!verifications[0].passed);
        assert!(verifications[1].passed);
    }

    fn run_auto_merge_as(
        tag: &str,
        actor: ActorContext,
        approval_handler: Option<ApprovalCallback>,
    ) -> (RunRecord, bool) {
        let store = SqliteStore::open_in_memory().expect("open store");
        let repo_dir = TempDirGuard::new(&format!("dingo-gate-repo-{tag}"));
        let data_dir = TempDirGuard::new(&format!("dingo-gate-data-{tag}"));
        git_ok(&repo_dir.0, &["init", "-b", "main"]);
        fs::write(repo_dir.0.join("README.md"), "# repo\n").expect("write readme");
        git_ok(&repo_dir.0, &["add", "."]);
        git_ok(
            &repo_dir.0,
            &[
                "-c",
                "user.name=tester",
                "-c",
                "user.email=tester@local",
                "commit",
                "-m",
                "init",
            ],
        );
        let mut provider = ScriptedAdapter::new(
            ProviderId::OPENCODE,
            vec![vec![AgentEvent::Completed {
                summary: Some("Created hello.txt".to_owned()),
            }]],
        );
        provider.write_file_on_call = Some(("hello.txt", "hi from worktree\n"));
        let options = RunOptions {
            actor,
            project_root: repo_dir.0.clone(),
            data_dir: data_dir.0.clone(),
            parent_run_id: None,
            role_name: "hunter".to_owned(),
            prompt: "Add hello.txt".into(),
            provider: ProviderId::OPENCODE,
            watchdog: None,
            merge_policy: MergePolicy::AutoMerge,
            isolated_worktree: false,
            max_retries: 0,
            max_tool_calls: 80,
            verify: vec![verify_file_exists_command("hello.txt")].into(),
            role_instructions: None,
            watchdog_instructions: None,
            cancel_flag: None,
            permission_policy: PermissionPolicy::default(),
            approval_handler,
        };
        let record =
            execute_run(&store, &provider, None, &options, &mut |_| {}).expect("auto merge run");
        let merged = repo_dir.0.join("hello.txt").exists();
        (record, merged)
    }

    #[test]
    fn auto_merge_waits_on_every_turn_while_the_checks_are_unapproved() {
        let store = SqliteStore::open_in_memory().expect("open store");
        let repo = TempDirGuard::new("dingo-unapproved-repo");
        let data_dir = TempDirGuard::new("dingo-unapproved-data");
        let who = ["-c", "user.name=tester", "-c", "user.email=tester@local"];
        git_ok(&repo.0, &["init", "-b", "main"]);
        git_ok(
            &repo.0,
            &[&who[..], &["commit", "--allow-empty", "-m", "init"]].concat(),
        );
        let provider = |file: &'static str| {
            let done = AgentEvent::Completed { summary: None };
            let mut provider = ScriptedAdapter::new(ProviderId::OPENCODE, vec![vec![done]]);
            provider.write_file_on_call = Some((file, "from the worktree\n"));
            provider
        };
        let unapproved = crate::config::VerifyConfig {
            unapproved: vec!["true".to_owned()],
            ..Default::default()
        };
        let options = RunOptions {
            actor: ActorContext::user(),
            project_root: repo.0.clone(),
            data_dir: data_dir.0.clone(),
            parent_run_id: None,
            role_name: "hunter".to_owned(),
            prompt: "Add first.txt".into(),
            provider: ProviderId::OPENCODE,
            watchdog: None,
            merge_policy: MergePolicy::AutoMerge,
            isolated_worktree: false,
            max_retries: 0,
            max_tool_calls: 80,
            verify: unapproved.clone(),
            role_instructions: None,
            watchdog_instructions: None,
            cancel_flag: None,
            permission_policy: PermissionPolicy::default(),
            approval_handler: None,
        };
        let first = execute_run(&store, &provider("first.txt"), None, &options, &mut |_| {})
            .expect("first turn");
        assert_eq!(first.status, RunStatus::ReadyForMerge);
        assert!(!repo.0.join("first.txt").exists(), "merged unchecked work");

        let follow_up = |file, verify| {
            continue_run(
                &store,
                &first.id,
                &provider(file),
                None,
                &ContinueOptions {
                    data_dir: data_dir.0.clone(),
                    follow_up_prompt: "Go on".into(),
                    watchdog: None,
                    max_retries: 0,
                    max_tool_calls: 80,
                    context_window_tokens: 200_000,
                    auto_compact_threshold_pct: 80,
                    verify,
                    role_instructions: None,
                    watchdog_instructions: None,
                    cancel_flag: None,
                    permission_policy: PermissionPolicy::default(),
                    approval_handler: None,
                },
                &mut |_| {},
            )
            .expect("follow-up turn")
        };
        let second = follow_up("second.txt", unapproved);
        assert_eq!(second.status, RunStatus::ReadyForMerge);
        assert!(!repo.0.join("second.txt").exists(), "merged unchecked work");

        let approved = vec![if cfg!(windows) { "exit 0" } else { "true" }.to_owned()].into();
        assert_eq!(
            follow_up("third.txt", approved).status,
            RunStatus::Completed
        );
        assert!(repo.0.join("third.txt").exists(), "approved checks merge");
    }

    #[test]
    fn auto_merge_gate_is_implicit_only_for_admin_users() {
        assert_eq!(
            auto_merge_gate(&ActorContext::user()),
            AutoMergeGate::Implicit
        );
        for actor in [
            ActorContext::alpha(),
            ActorContext::child_of(&ActorContext::alpha()),
            ActorContext::child_of(&ActorContext::user()),
        ] {
            assert_eq!(auto_merge_gate(&actor), AutoMergeGate::NeedsApproval);
        }
    }

    #[test]
    fn bot_auto_merge_requires_separate_approval() {
        let bot = || ActorContext::child_of(&ActorContext::alpha());

        let (record, merged) = run_auto_merge_as("noapproval", bot(), None);
        assert!(!merged, "bot run must not merge without approval");
        assert_eq!(record.status, RunStatus::ReadyForMerge);

        let asked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = Arc::clone(&asked);
        let deny: ApprovalCallback = Arc::new(move |req: ApprovalRequest| {
            assert_eq!(req.tool_name, "auto_merge");
            seen.store(true, std::sync::atomic::Ordering::SeqCst);
            false
        });
        let (record, merged) = run_auto_merge_as("denied", bot(), Some(deny));
        assert!(asked.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!merged);
        assert_eq!(record.status, RunStatus::ReadyForMerge);

        let allow: ApprovalCallback = Arc::new(|_| true);
        let (record, merged) = run_auto_merge_as("approved", bot(), Some(allow));
        assert!(merged, "approved bot merge must land");
        assert_eq!(record.status, RunStatus::Completed);
    }

    #[test]
    fn execute_run_auto_merges_worktree_into_main() {
        let store = SqliteStore::open_in_memory().expect("open store");
        let repo_dir = TempDirGuard::new("dingo-auto-repo");
        let data_dir = TempDirGuard::new("dingo-auto-data");

        git_ok(&repo_dir.0, &["init", "-b", "main"]);
        fs::write(repo_dir.0.join("README.md"), "# repo\n").expect("write readme");
        git_ok(&repo_dir.0, &["add", "."]);
        git_ok(
            &repo_dir.0,
            &[
                "-c",
                "user.name=tester",
                "-c",
                "user.email=tester@local",
                "commit",
                "-m",
                "init",
            ],
        );

        let mut provider = ScriptedAdapter::new(
            ProviderId::OPENCODE,
            vec![vec![AgentEvent::Completed {
                summary: Some("Created hello.txt".to_owned()),
            }]],
        );
        provider.write_file_on_call = Some(("hello.txt", "hi from worktree\n"));

        let watchdog = ScriptedAdapter::new(
            ProviderId::CLAUDE,
            vec![vec![AgentEvent::TextDelta {
                text: "VERDICT: APPROVE".to_owned(),
            }]],
        );

        let options = RunOptions {
            actor: crate::actor::ActorContext::user(),
            project_root: repo_dir.0.clone(),
            data_dir: data_dir.0.clone(),
            parent_run_id: None,
            role_name: "hunter".to_owned(),
            prompt: "Add hello.txt".into(),
            provider: ProviderId::OPENCODE,
            watchdog: Some(ProviderId::CLAUDE),
            merge_policy: MergePolicy::AutoMerge,
            isolated_worktree: false,
            max_retries: 0,
            max_tool_calls: 80,
            verify: vec![verify_file_exists_command("hello.txt")].into(),
            role_instructions: None,
            watchdog_instructions: None,
            cancel_flag: None,
            permission_policy: PermissionPolicy::default(),
            approval_handler: None,
        };

        let record = execute_run(&store, &provider, Some(&watchdog), &options, &mut |_| {})
            .expect("auto merge run");

        assert_eq!(record.status, RunStatus::Completed);
        assert!(repo_dir.0.join("hello.txt").exists());
        if let Some(wt) = record.worktree_path {
            assert!(!wt.exists());
        }
    }

    #[test]
    fn startup_failure_marks_run_failed_instead_of_leaving_it_queued() {
        let store = SqliteStore::open_in_memory().expect("open store");
        let repo_dir = TempDirGuard::new("dingo-startup-fail-repo");
        let data_dir = TempDirGuard::new("dingo-startup-fail-data");

        git_ok(&repo_dir.0, &["init", "-b", "main"]);
        fs::write(repo_dir.0.join("README.md"), "# repo\n").expect("write readme");
        git_ok(&repo_dir.0, &["add", "."]);
        git_ok(
            &repo_dir.0,
            &[
                "-c",
                "user.name=tester",
                "-c",
                "user.email=tester@local",
                "commit",
                "-m",
                "init",
            ],
        );
        // Block `<data_dir>/worktrees` so worktree creation fails before the execution loop starts.
        fs::write(data_dir.0.join("worktrees"), "not a directory").expect("block worktrees dir");

        let provider = ScriptedAdapter::new(ProviderId::OPENCODE, vec![]);
        let options = RunOptions {
            actor: crate::actor::ActorContext::user(),
            project_root: repo_dir.0.clone(),
            data_dir: data_dir.0.clone(),
            parent_run_id: None,
            role_name: "hunter".to_owned(),
            prompt: "Do work".into(),
            provider: ProviderId::OPENCODE,
            watchdog: None,
            merge_policy: MergePolicy::ManualApproval,
            isolated_worktree: false,
            max_retries: 0,
            max_tool_calls: 8,
            verify: Default::default(),
            role_instructions: None,
            watchdog_instructions: None,
            cancel_flag: None,
            permission_policy: PermissionPolicy::default(),
            approval_handler: None,
        };

        let err = execute_run(&store, &provider, None, &options, &mut |_| {})
            .expect_err("worktree creation must fail startup");
        assert!(!err.to_string().is_empty());

        let runs = store.list_runs(10).expect("list runs");
        assert_eq!(runs.len(), 1, "startup failure must keep its run row");
        assert_eq!(
            runs[0].status,
            RunStatus::Failed,
            "startup failure must not leave the run queued"
        );
        assert!(
            runs[0]
                .error
                .as_deref()
                .is_some_and(|error| !error.is_empty()),
            "failed startup must persist the error"
        );
    }

    #[test]
    fn root_session_worktree_creation_attaches_to_the_existing_worktree() {
        let store = SqliteStore::open_in_memory().expect("open store");
        let repo_dir = TempDirGuard::new("dingo-root-wt-repo");
        let data_dir = TempDirGuard::new("dingo-root-wt-data");

        git_ok(&repo_dir.0, &["init", "-b", "main"]);
        fs::write(repo_dir.0.join("README.md"), "# repo\n").expect("write readme");
        git_ok(&repo_dir.0, &["add", "."]);
        git_ok(
            &repo_dir.0,
            &[
                "-c",
                "user.name=tester",
                "-c",
                "user.email=tester@local",
                "commit",
                "-m",
                "init",
            ],
        );
        let root_id = "root-session-abc12345";
        store
            .insert_run(&guard_test_run(root_id, None, &repo_dir.0, None))
            .expect("insert root run");
        let repo = detect_git_repo(&repo_dir.0).expect("detect git repo");

        let (first, created_first) =
            create_or_attach_root_worktree(&store, &repo_dir.0, &repo, &data_dir.0, root_id)
                .expect("first child creates the session worktree");
        assert!(created_first);
        let (second, created_second) =
            create_or_attach_root_worktree(&store, &repo_dir.0, &repo, &data_dir.0, root_id)
                .expect("second child attaches to the same worktree");
        assert!(!created_second);
        assert_eq!(first.branch_name, second.branch_name);
        assert_eq!(first.worktree_path, second.worktree_path);
        assert!(first.worktree_path.exists());
    }

    #[test]
    fn review_prompt_includes_and_truncates_provider_output() {
        let short = build_review_prompt("Reply OK", "OK", &[], "", None);
        assert!(short.contains("Backend output:\nOK"));

        let long_output = "a".repeat(MAX_REVIEW_PROVIDER_OUTPUT_BYTES + 256);
        let prompt = build_review_prompt("Task", &long_output, &[], "", None);
        let section = prompt
            .split("Backend output:\n")
            .nth(1)
            .and_then(|rest| rest.split("\n\nGit diff:").next())
            .expect("provider output section present");
        // Single-line input has no line boundary to pull back to, so it keeps the full budget.
        assert!(section.starts_with(&"a".repeat(MAX_REVIEW_PROVIDER_OUTPUT_BYTES)));
        assert!(section.ends_with(&format!(
            "[output truncated: showing {MAX_REVIEW_PROVIDER_OUTPUT_BYTES} of {} bytes]",
            MAX_REVIEW_PROVIDER_OUTPUT_BYTES + 256
        )));
    }

    #[test]
    fn clip_with_marker_is_deterministic_and_line_aligned() {
        let line = "+added line of code\n";
        let diff = line.repeat(2_000);
        let a = clip_with_marker(&diff, MAX_REVIEW_DIFF_BYTES, "diff");
        let b = clip_with_marker(&diff, MAX_REVIEW_DIFF_BYTES, "diff");
        assert_eq!(a, b);
        let body = a.rsplit_once('\n').expect("marker line").0;
        assert!(body.len() <= MAX_REVIEW_DIFF_BYTES);
        assert!(body.lines().all(|l| l == line.trim_end()));
        assert!(a.contains("[diff truncated: showing "));
        assert_eq!(clip_with_marker("short", 100, "diff"), "short");

        // Multi-byte text never splits a character.
        let wide = "é".repeat(100);
        let clipped = clip_with_marker(&wide, 51, "output");
        assert!(clipped.starts_with(&"é".repeat(25)));
    }

    #[test]
    fn continue_run_reuses_session_id_and_appends_events() {
        struct RecordingAdapter {
            seen_sessions: RefCell<Vec<Option<String>>>,
        }

        impl CliAdapter for RecordingAdapter {
            fn kind(&self) -> ProviderId {
                ProviderId::CLAUDE
            }

            fn run(
                &self,
                request: &AdapterRequest,
                on_event: &mut dyn FnMut(AgentEvent),
            ) -> Result<(), AdapterError> {
                self.run_with_session(request, None, on_event)
            }

            fn run_with_session(
                &self,
                _request: &AdapterRequest,
                resume_session_id: Option<&str>,
                on_event: &mut dyn FnMut(AgentEvent),
            ) -> Result<(), AdapterError> {
                self.seen_sessions
                    .borrow_mut()
                    .push(resume_session_id.map(ToOwned::to_owned));
                on_event(AgentEvent::Started {
                    cli: ProviderId::CLAUDE,
                    model: Some("sonnet".to_owned()),
                    session_id: Some("sess-provider-1".to_owned()),
                });
                for (text, again) in [("Slow.", true), ("Slow.", true), ("Old.", false)] {
                    let text = text.to_owned();
                    on_event(AgentEvent::Notice { text, again });
                }
                on_event(AgentEvent::TextDelta {
                    text: "Follow-up ok".to_owned(),
                });
                on_event(AgentEvent::Usage {
                    input_tokens: 10,
                    output_tokens: 5,
                    cache_read_tokens: 90,
                    cache_write_tokens: 0,
                    cumulative: false,
                });
                Ok(())
            }
        }

        let store = SqliteStore::open_in_memory().expect("open store");
        let data_dir = TempDirGuard::new("dingo-cont-data");
        let work_dir = TempDirGuard::new("dingo-cont-work");

        let provider = RecordingAdapter {
            seen_sessions: RefCell::new(Vec::new()),
        };

        let first = execute_run(
            &store,
            &provider,
            None,
            &RunOptions {
                actor: crate::actor::ActorContext::user(),
                project_root: work_dir.0.clone(),
                data_dir: data_dir.0.clone(),
                parent_run_id: None,
                role_name: "hunter".to_owned(),
                prompt: "Initial".into(),
                provider: ProviderId::CLAUDE,
                watchdog: None,
                merge_policy: MergePolicy::ManualApproval,
                isolated_worktree: false,
                max_retries: 0,
                max_tool_calls: 80,
                verify: Default::default(),
                role_instructions: None,
                watchdog_instructions: None,
                cancel_flag: None,
                permission_policy: PermissionPolicy::default(),
                approval_handler: None,
            },
            &mut |_| {},
        )
        .expect("initial run");
        assert_eq!(first.session_id.as_deref(), Some("sess-provider-1"));
        assert_eq!(first.status, RunStatus::Completed);

        // A question between the time the message was written and the time it arrives.
        let ask = |now: i64| {
            let question = serde_json::json!({"title":"Which language?","recommended":"en","reversible":true,
                "options":[{"id":"en","label":"English"},{"id":"tr","label":"Turkish"}]});
            let mut features = crate::features::Features::default();
            let change = serde_json::json!({"id":crate::features::QUESTIONS,"options":{"no_answer":"continue"}});
            (features.change(&serde_json::from_value(change).unwrap())).unwrap();
            (store.decision_tool(&first.id, "ask_user", question, &features, now)).unwrap();
        };
        let written = now_ms() - 60_000;
        ask(written - 1);
        ask(written + 1);

        let second = continue_run(
            &store,
            &first.id,
            &provider,
            None,
            &ContinueOptions {
                data_dir: data_dir.0.clone(),
                follow_up_prompt: UserText::from("Continue").written_at(Some(written)),
                watchdog: None,
                max_retries: 0,
                max_tool_calls: 80,
                context_window_tokens: 200_000,
                auto_compact_threshold_pct: 80,
                verify: Default::default(),
                role_instructions: None,
                watchdog_instructions: None,
                cancel_flag: None,
                permission_policy: PermissionPolicy::default(),
                approval_handler: None,
            },
            &mut |_| {},
        )
        .expect("continue run");

        assert_eq!(second.status, RunStatus::Completed);
        assert_eq!(second.input_tokens, 20);
        assert_eq!(second.cache_read_tokens, 180);

        let seen = provider.seen_sessions.borrow();
        assert_eq!(*seen, vec![None, Some("sess-provider-1".to_owned())]);

        let events = store.list_events(&first.id).expect("list events");
        // The first one says that this folder has no repository, and is not repeated.
        assert_eq!(events.len(), 11);
        let warnings: Vec<usize> = (0..11).filter(|at| events[*at].is_warning()).collect();
        // Both turns say what can happen again, each of them once.
        assert_eq!(warnings, [0, 2, 3, 8]);
        assert_eq!(events[2].event, events[8].event);
        assert_eq!(events[6].role, "user");
        let seqs: Vec<i64> = events.iter().map(|e| e.seq).collect();
        assert_eq!(seqs, (0..11).collect::<Vec<i64>>());
        // Newest first: the later question was not there yet when the user wrote.
        let asked = store.waiting_decisions().unwrap();
        let said: Vec<_> = asked.iter().map(|one| &one["said_since"]).collect();
        assert_eq!(said, [false, true]);
    }

    #[test]
    fn continue_run_starts_fresh_session_when_exec_dir_changed() {
        struct RecordingAdapter {
            seen_sessions: RefCell<Vec<Option<String>>>,
        }

        impl CliAdapter for RecordingAdapter {
            fn kind(&self) -> ProviderId {
                ProviderId::CODEX
            }

            fn run(
                &self,
                request: &AdapterRequest,
                on_event: &mut dyn FnMut(AgentEvent),
            ) -> Result<(), AdapterError> {
                self.run_with_session(request, None, on_event)
            }

            fn run_with_session(
                &self,
                request: &AdapterRequest,
                resume_session_id: Option<&str>,
                on_event: &mut dyn FnMut(AgentEvent),
            ) -> Result<(), AdapterError> {
                self.seen_sessions
                    .borrow_mut()
                    .push(resume_session_id.map(ToOwned::to_owned));
                if self.seen_sessions.borrow().len() == 1 {
                    fs::write(request.working_dir.join("parser.txt"), "from worktree")?;
                }
                on_event(AgentEvent::Started {
                    cli: ProviderId::CODEX,
                    model: None,
                    session_id: Some(format!("sess-{}", self.seen_sessions.borrow().len())),
                });
                on_event(AgentEvent::TextDelta {
                    text: "Follow-up ok".to_owned(),
                });
                Ok(())
            }
        }

        let store = SqliteStore::open_in_memory().expect("open store");
        let data_dir = TempDirGuard::new("dingo-cont-moved-data");
        let work_dir = TempDirGuard::new("dingo-cont-moved-work");
        git_ok(&work_dir.0, &["init", "-b", "main"]);
        git_ok(&work_dir.0, &["config", "user.name", "tester"]);
        git_ok(&work_dir.0, &["config", "user.email", "tester@local"]);
        git_ok(&work_dir.0, &["commit", "--allow-empty", "-m", "init"]);
        let provider = RecordingAdapter {
            seen_sessions: RefCell::new(Vec::new()),
        };

        let first = execute_run(
            &store,
            &provider,
            None,
            &RunOptions {
                actor: crate::actor::ActorContext::user(),
                project_root: work_dir.0.clone(),
                data_dir: data_dir.0.clone(),
                parent_run_id: None,
                role_name: "hunter".to_owned(),
                prompt: "Build the parser".into(),
                provider: ProviderId::CODEX,
                watchdog: None,
                merge_policy: MergePolicy::AutoMerge,
                isolated_worktree: false,
                max_retries: 0,
                max_tool_calls: 80,
                verify: Default::default(),
                role_instructions: None,
                watchdog_instructions: None,
                cancel_flag: None,
                permission_policy: PermissionPolicy::default(),
                approval_handler: None,
            },
            &mut |_| {},
        )
        .expect("initial run");
        assert_eq!(first.status, RunStatus::Completed);

        assert!(work_dir.0.join("parser.txt").exists());
        let merged = store.get_run(&first.id).unwrap().unwrap();
        assert!(merged.worktree_path.is_none());
        assert_eq!(merged.session_id.as_deref(), Some("sess-1"));
        let old_dir = store.last_exec_dir(&first.id).unwrap().unwrap();
        assert_ne!(old_dir, work_dir.0);
        assert!(!old_dir.exists());

        let second = continue_run(
            &store,
            &first.id,
            &provider,
            None,
            &ContinueOptions {
                data_dir: data_dir.0.clone(),
                follow_up_prompt: "Continue".into(),
                watchdog: None,
                max_retries: 0,
                max_tool_calls: 80,
                context_window_tokens: 200_000,
                auto_compact_threshold_pct: 80,
                verify: Default::default(),
                role_instructions: None,
                watchdog_instructions: None,
                cancel_flag: None,
                permission_policy: PermissionPolicy::default(),
                approval_handler: None,
            },
            &mut |_| {},
        )
        .expect("continue run");
        assert_eq!(second.status, RunStatus::Completed);

        let seen = provider.seen_sessions.borrow();
        assert_eq!(seen[0], None, "first turn starts a fresh session");
        assert_eq!(
            seen[1].as_deref(),
            Some("sess-1"),
            "commit-title aside uses the active session"
        );
        assert_eq!(
            seen[2], None,
            "stale session id from the removed worktree must not be resumed"
        );

        let stored = store.get_run(&first.id).expect("get").expect("exists");
        assert_eq!(stored.session_id.as_deref(), Some("sess-3"));
        let digest = stored.compacted_context.expect("digest kept from old dir");
        assert!(digest.contains("Build the parser"), "digest: {digest}");
        assert_eq!(
            store.last_exec_dir(&first.id).expect("last exec dir"),
            Some(work_dir.0.clone())
        );
        let events = store.list_events(&first.id).expect("events");
        assert!(
            events.iter().any(|e| matches!(
                &e.event,
                AgentEvent::Completed { summary: Some(text) } if text.contains("workdir changed")
            )),
            "workdir change must be recorded"
        );
        drop(seen);

        // A lead that moves into the worktree its first subagent made keeps its thread.
        let lead = execute_run(
            &store,
            &provider,
            None,
            &alpha_options(&data_dir, &work_dir, ProviderId::CODEX),
            &mut |_| {},
        )
        .expect("lead run");
        let made = TempDirGuard::new("dingo-cont-moved-made");
        store
            .set_worktree(&lead.id, &made.0, "dingo/lead", "main")
            .unwrap();
        let options = ContinueOptions {
            data_dir: data_dir.0.clone(),
            follow_up_prompt: "Continue".into(),
            watchdog: None,
            max_retries: 0,
            max_tool_calls: 80,
            context_window_tokens: 200_000,
            auto_compact_threshold_pct: 80,
            verify: Default::default(),
            role_instructions: None,
            watchdog_instructions: None,
            cancel_flag: None,
            permission_policy: PermissionPolicy::default(),
            approval_handler: None,
        };
        continue_run(&store, &lead.id, &provider, None, &options, &mut |_| {}).expect("lead again");
        let seen = provider.seen_sessions.borrow();
        assert_eq!(seen[3..], [None, Some("sess-4".to_owned())]);
        assert_eq!(
            store.last_exec_dir(&lead.id).unwrap(),
            Some(made.0.clone()),
            "the lead did move"
        );
    }

    #[test]
    fn alpha_mode_skips_worktree_and_links_parent() {
        let store = SqliteStore::open_in_memory().expect("open store");
        let repo_dir = TempDirGuard::new("dingo-orch-repo");
        let data_dir = TempDirGuard::new("dingo-orch-data");

        git_ok(&repo_dir.0, &["init", "-b", "main"]);
        fs::write(repo_dir.0.join("README.md"), "# repo\n").expect("write readme");
        git_ok(&repo_dir.0, &["add", "."]);
        git_ok(
            &repo_dir.0,
            &[
                "-c",
                "user.name=tester",
                "-c",
                "user.email=tester@local",
                "commit",
                "-m",
                "init",
            ],
        );

        let alpha = ScriptedAdapter::new(
            ProviderId::CLAUDE,
            vec![vec![AgentEvent::TextDelta {
                text: "Let me plan this.".to_owned(),
            }]],
        );
        let mut child_provider = ScriptedAdapter::new(
            ProviderId::OPENCODE,
            vec![vec![AgentEvent::TextDelta {
                text: "Child finished.".to_owned(),
            }]],
        );
        child_provider.write_file_on_call = Some(("shared.txt", "step1\n"));

        let orch_run = execute_run(
            &store,
            &alpha,
            Some(&child_provider),
            &RunOptions {
                actor: crate::actor::ActorContext::user(),
                project_root: repo_dir.0.clone(),
                data_dir: data_dir.0.clone(),
                parent_run_id: None,
                role_name: "alpha".to_owned(),
                prompt: "Discuss architecture".into(),
                provider: ProviderId::CLAUDE,
                watchdog: Some(ProviderId::OPENCODE),
                merge_policy: MergePolicy::AutoMerge,
                isolated_worktree: false,
                max_retries: 2,
                max_tool_calls: 80,
                verify: vec![verify_fail_command()].into(),
                role_instructions: None,
                watchdog_instructions: None,
                cancel_flag: None,
                permission_policy: PermissionPolicy::default(),
                approval_handler: None,
            },
            &mut |_| {},
        )
        .expect("alpha run");

        assert_eq!(orch_run.role_name, "alpha");
        assert!(orch_run.worktree_path.is_none());
        assert_eq!(orch_run.status, RunStatus::Completed);

        let events = store.list_events(&orch_run.id).expect("events");
        assert_eq!(events[0].role, "alpha");

        let child_run = execute_run(
            &store,
            &child_provider,
            None,
            &RunOptions {
                actor: crate::actor::ActorContext::user(),
                project_root: repo_dir.0.clone(),
                data_dir: data_dir.0.clone(),
                parent_run_id: Some(orch_run.id.clone()),
                role_name: "hunter".to_owned(),
                prompt: "Implement change".into(),
                provider: ProviderId::OPENCODE,
                watchdog: None,
                merge_policy: MergePolicy::ManualApproval,
                isolated_worktree: false,
                max_retries: 0,
                max_tool_calls: 80,
                verify: Default::default(),
                role_instructions: None,
                watchdog_instructions: None,
                cancel_flag: None,
                permission_policy: PermissionPolicy::default(),
                approval_handler: None,
            },
            &mut |_| {},
        )
        .expect("child run");

        assert_eq!(
            child_run.parent_run_id.as_deref(),
            Some(orch_run.id.as_str())
        );
        assert!(child_run.worktree_path.is_none());
        assert_eq!(child_run.status, RunStatus::Completed);

        let orch_with_wt = store
            .get_run(&orch_run.id)
            .expect("reload orch")
            .expect("orch exists");
        let shared_wt = orch_with_wt
            .worktree_path
            .as_ref()
            .expect("root session owns shared worktree");
        assert!(orch_with_wt.branch_name.is_some());
        assert_eq!(
            fs::read_to_string(shared_wt.join("shared.txt")).unwrap(),
            "step1\n"
        );

        let child2_provider = ScriptedAdapter::new(
            ProviderId::OPENCODE,
            vec![vec![AgentEvent::TextDelta {
                text: "Second child finished.".to_owned(),
            }]],
        );
        let child2_run = execute_run(
            &store,
            &child2_provider,
            None,
            &RunOptions {
                actor: crate::actor::ActorContext::user(),
                project_root: repo_dir.0.clone(),
                data_dir: data_dir.0.clone(),
                parent_run_id: Some(orch_run.id.clone()),
                role_name: "hunter".to_owned(),
                prompt: "Verify shared file".into(),
                provider: ProviderId::OPENCODE,
                watchdog: None,
                merge_policy: MergePolicy::ManualApproval,
                isolated_worktree: false,
                max_retries: 0,
                max_tool_calls: 80,
                verify: vec![verify_file_exists_command("shared.txt")].into(),
                role_instructions: None,
                watchdog_instructions: None,
                cancel_flag: None,
                permission_policy: PermissionPolicy::default(),
                approval_handler: None,
            },
            &mut |_| {},
        )
        .expect("second child run");
        assert!(child2_run.worktree_path.is_none());
        assert_eq!(child2_run.status, RunStatus::Completed);

        let mut isolated_provider = ScriptedAdapter::new(
            ProviderId::OPENCODE,
            vec![vec![AgentEvent::TextDelta {
                text: "Isolated edit.".to_owned(),
            }]],
        );
        isolated_provider.write_file_on_call = Some(("isolated.txt", "solo\n"));
        let isolated_run = execute_run(
            &store,
            &isolated_provider,
            None,
            &RunOptions {
                actor: crate::actor::ActorContext::user(),
                project_root: repo_dir.0.clone(),
                data_dir: data_dir.0.clone(),
                parent_run_id: Some(orch_run.id.clone()),
                role_name: "hunter".to_owned(),
                prompt: "Experimental isolated branch".into(),
                provider: ProviderId::OPENCODE,
                watchdog: None,
                merge_policy: MergePolicy::ManualApproval,
                isolated_worktree: true,
                max_retries: 0,
                max_tool_calls: 80,
                verify: Default::default(),
                role_instructions: None,
                watchdog_instructions: None,
                cancel_flag: None,
                permission_policy: PermissionPolicy::default(),
                approval_handler: None,
            },
            &mut |_| {},
        )
        .expect("isolated child run");
        assert!(isolated_run.worktree_path.is_some());
        assert_ne!(
            isolated_run.worktree_path.as_ref(),
            orch_with_wt.worktree_path.as_ref()
        );
        assert_eq!(isolated_run.status, RunStatus::ReadyForMerge);
    }

    #[test]
    fn terminal_child_runs_notify_parent_inbox_events_and_next_turn_prompt() {
        struct PromptCaptureAdapter {
            seen_prompts: RefCell<Vec<String>>,
        }

        impl CliAdapter for PromptCaptureAdapter {
            fn kind(&self) -> ProviderId {
                ProviderId::CLAUDE
            }

            fn run(
                &self,
                request: &AdapterRequest,
                on_event: &mut dyn FnMut(AgentEvent),
            ) -> Result<(), AdapterError> {
                self.seen_prompts.borrow_mut().push(request.prompt.clone());
                on_event(AgentEvent::Started {
                    cli: ProviderId::CLAUDE,
                    model: None,
                    session_id: Some("sess-parent".to_owned()),
                });
                on_event(AgentEvent::TextDelta {
                    text: "Parent resumed after child notices.".to_owned(),
                });
                Ok(())
            }
        }

        let store = SqliteStore::open_in_memory().expect("open store");
        let data_dir = TempDirGuard::new("dingo-parent-notify-data");
        let work_dir = TempDirGuard::new("dingo-parent-notify-work");

        let parent_adapter = ScriptedAdapter::new(
            ProviderId::CLAUDE,
            vec![vec![AgentEvent::TextDelta {
                text: "Parent idle.".to_owned(),
            }]],
        );
        let parent = execute_run(
            &store,
            &parent_adapter,
            None,
            &RunOptions {
                actor: crate::actor::ActorContext::user(),
                project_root: work_dir.0.clone(),
                data_dir: data_dir.0.clone(),
                parent_run_id: None,
                role_name: "alpha".to_owned(),
                prompt: "Plan the work".into(),
                provider: ProviderId::CLAUDE,
                watchdog: None,
                merge_policy: MergePolicy::ManualApproval,
                isolated_worktree: false,
                max_retries: 0,
                max_tool_calls: 80,
                verify: Default::default(),
                role_instructions: None,
                watchdog_instructions: None,
                cancel_flag: None,
                permission_policy: PermissionPolicy::default(),
                approval_handler: None,
            },
            &mut |_| {},
        )
        .expect("parent run");
        assert_eq!(parent.status, RunStatus::Completed);

        let child_completed = execute_run(
            &store,
            &ScriptedAdapter::new(
                ProviderId::OPENCODE,
                vec![vec![AgentEvent::TextDelta {
                    text: "Child finished work.".to_owned(),
                }]],
            ),
            None,
            &RunOptions {
                actor: crate::actor::ActorContext::user(),
                project_root: work_dir.0.clone(),
                data_dir: data_dir.0.clone(),
                parent_run_id: Some(parent.id.clone()),
                role_name: "hunter".to_owned(),
                prompt: "Implement step".into(),
                provider: ProviderId::OPENCODE,
                watchdog: None,
                merge_policy: MergePolicy::ManualApproval,
                isolated_worktree: false,
                max_retries: 0,
                max_tool_calls: 80,
                verify: Default::default(),
                role_instructions: None,
                watchdog_instructions: None,
                cancel_flag: None,
                permission_policy: PermissionPolicy::default(),
                approval_handler: None,
            },
            &mut |_| {},
        )
        .expect("completed child");
        assert_eq!(
            child_completed.parent_run_id.as_deref(),
            Some(parent.id.as_str())
        );
        assert_eq!(child_completed.status, RunStatus::Completed);

        let child_failed = execute_run(
            &store,
            &ErroringAdapter,
            None,
            &RunOptions {
                actor: crate::actor::ActorContext::user(),
                project_root: work_dir.0.clone(),
                data_dir: data_dir.0.clone(),
                parent_run_id: Some(parent.id.clone()),
                role_name: "hunter".to_owned(),
                prompt: "Fail a step".into(),
                provider: ProviderId::OPENCODE,
                watchdog: None,
                merge_policy: MergePolicy::ManualApproval,
                isolated_worktree: false,
                max_retries: 0,
                max_tool_calls: 80,
                verify: Default::default(),
                role_instructions: None,
                watchdog_instructions: None,
                cancel_flag: None,
                permission_policy: PermissionPolicy::default(),
                approval_handler: None,
            },
            &mut |_| {},
        )
        .expect("failed child run record");
        assert_eq!(child_failed.status, RunStatus::Failed);

        let child_cancelled = execute_run(
            &store,
            &ScriptedAdapter::new(ProviderId::OPENCODE, vec![]),
            None,
            &RunOptions {
                actor: crate::actor::ActorContext::user(),
                project_root: work_dir.0.clone(),
                data_dir: data_dir.0.clone(),
                parent_run_id: Some(parent.id.clone()),
                role_name: "hunter".to_owned(),
                prompt: "Cancel a step".into(),
                provider: ProviderId::OPENCODE,
                watchdog: None,
                merge_policy: MergePolicy::ManualApproval,
                isolated_worktree: false,
                max_retries: 0,
                max_tool_calls: 80,
                verify: Default::default(),
                role_instructions: None,
                watchdog_instructions: None,
                cancel_flag: Some(Arc::new(AtomicBool::new(true))),
                permission_policy: PermissionPolicy::default(),
                approval_handler: None,
            },
            &mut |_| {},
        )
        .expect("cancelled child");
        assert_eq!(child_cancelled.status, RunStatus::Cancelled);

        let inbox = crate::inbox::load_inbox(&data_dir.0, &parent.id).expect("load inbox");
        assert_eq!(inbox.messages.len(), 3);
        for child in [&child_completed, &child_failed, &child_cancelled] {
            let message = inbox
                .messages
                .iter()
                .find(|m| m.id == crate::parent_notify::child_completion_message_id(&child.id))
                .unwrap_or_else(|| panic!("missing notice for {}", child.id));
            assert_eq!(message.lane, crate::inbox::DeliveryLane::Steer);
            assert!(message.wake_on_restart);
            assert!(message.body.contains(&child.id));
            assert!(message.body.contains(child.status.as_str()));
        }
        let parent_events = store.list_events(&parent.id).expect("parent events");
        let system_notices: Vec<_> = parent_events
            .iter()
            .filter(|event| {
                event.role == "system"
                    && matches!(
                        &event.event,
                        AgentEvent::TextDelta { text } if text.contains("[subagent notification]")
                    )
            })
            .collect();
        assert_eq!(system_notices.len(), 3);

        // The daemon wake path calls continue_run with an empty follow-up prompt; the durable
        // inbox notice must become the turn body and drain the queue without a user message.
        let resume_adapter = PromptCaptureAdapter {
            seen_prompts: RefCell::new(Vec::new()),
        };
        let resumed = continue_run(
            &store,
            &parent.id,
            &resume_adapter,
            None,
            &ContinueOptions {
                data_dir: data_dir.0.clone(),
                follow_up_prompt: UserText::default(),
                watchdog: None,
                max_retries: 0,
                max_tool_calls: 80,
                context_window_tokens: 200_000,
                auto_compact_threshold_pct: 80,
                verify: Default::default(),
                role_instructions: None,
                watchdog_instructions: None,
                cancel_flag: None,
                permission_policy: PermissionPolicy::default(),
                approval_handler: None,
            },
            &mut |_| {},
        )
        .expect("wake continuation");
        assert_eq!(resumed.status, RunStatus::Completed);
        let prompts = resume_adapter.seen_prompts.borrow();
        assert_eq!(prompts.len(), 1);
        for child in [&child_completed, &child_failed, &child_cancelled] {
            assert!(prompts[0].contains(&child.id), "prompt: {}", prompts[0]);
        }
        assert!(prompts[0].contains("Subagent notification"));
        assert!(prompts[0].contains("Child finished work."));
        assert!(!prompts[0].contains("User follow-up"));
        let after = crate::inbox::load_inbox(&data_dir.0, &parent.id).expect("inbox after");
        assert!(after.messages.is_empty());
    }

    #[test]
    fn a_lead_hears_why_a_subagent_was_stopped_in_circles() {
        struct Circling(std::cell::Cell<u32>);
        impl CliAdapter for Circling {
            fn kind(&self) -> ProviderId {
                ProviderId::CLAUDE
            }
            fn run(
                &self,
                _: &AdapterRequest,
                _: &mut dyn FnMut(AgentEvent),
            ) -> Result<(), AdapterError> {
                self.0.set(self.0.get() + 1);
                let why = "Dingo stopped the agent because it went in circles: `Bash`";
                Err(AdapterError::InCircles(why.to_owned()))
            }
        }
        let store = SqliteStore::open_in_memory().expect("open store");
        let dir = TempDirGuard::new("dingo-circles");
        store
            .insert_run(&guard_test_run("lead", None, &dir.0, None))
            .expect("lead");
        let options = RunOptions {
            actor: crate::actor::ActorContext::user(),
            project_root: dir.0.clone(),
            data_dir: dir.0.clone(),
            parent_run_id: Some("lead".to_owned()),
            role_name: "hunter".to_owned(),
            prompt: "Fix it".into(),
            provider: ProviderId::CLAUDE,
            watchdog: None,
            merge_policy: MergePolicy::ManualApproval,
            isolated_worktree: false,
            max_retries: 2,
            max_tool_calls: 80,
            verify: Default::default(),
            role_instructions: None,
            watchdog_instructions: None,
            cancel_flag: None,
            permission_policy: PermissionPolicy::default(),
            approval_handler: None,
        };
        let agent = Circling(Default::default());
        let child = execute_run(&store, &agent, None, &options, &mut |_| {}).expect("child");
        assert_eq!(child.status, RunStatus::Failed);
        assert_eq!(agent.0.get(), 1, "another try would go in circles as well");
        let told = crate::inbox::load_inbox(&dir.0, "lead").unwrap().messages;
        assert_eq!(told.len(), 1);
        assert!(told[0].body.contains("went in circles"), "{}", told[0].body);
    }

    #[test]
    fn a_lead_hears_again_from_a_subagent_that_went_on_after_its_message() {
        let store = SqliteStore::open_in_memory().expect("open store");
        let dir = TempDirGuard::new("dingo-heard-again");
        let mut run = guard_test_run("lead", None, &dir.0, None);
        store.insert_run(&run).expect("lead");
        run.id = "child".to_owned();
        run.parent_run_id = Some("lead".to_owned());
        run.role_name = "scout".to_owned();
        run.status = RunStatus::Completed;
        store.insert_run(&run).expect("child");
        let from_child = || {
            let taken = crate::inbox::drain_steer_messages(&dir.0, "lead").expect("inbox");
            taken.into_iter().map(|m| m.body).collect::<Vec<_>>()
        };
        notify_parent_best_effort(&store, &dir.0, "child");
        assert_eq!(from_child().len(), 1);

        let go_on = |id: &str, answer: &str| {
            let lane = crate::inbox::DeliveryLane::Steer;
            crate::inbox::enqueue_message(&dir.0, "child", id, lane, "Look again", true, 1)
                .expect("message");
            let text = answer.to_owned();
            let adapter = ScriptedAdapter::new(
                ProviderId::OPENCODE,
                vec![vec![AgentEvent::TextDelta { text }]],
            );
            let options = ContinueOptions {
                data_dir: dir.0.clone(),
                follow_up_prompt: UserText::default(),
                watchdog: None,
                max_retries: 0,
                max_tool_calls: 80,
                context_window_tokens: 200_000,
                auto_compact_threshold_pct: 80,
                verify: Default::default(),
                role_instructions: None,
                watchdog_instructions: None,
                cancel_flag: None,
                permission_policy: PermissionPolicy::default(),
                approval_handler: None,
            };
            continue_run(&store, "child", &adapter, None, &options, &mut |_| {}).expect("go on");
            from_child()
        };
        // The CLI could not take it in the turn that was ending.
        let id = format!("later-{}1", crate::inbox::FROM_LEAD);
        let heard = go_on(&id, "second result");
        assert_eq!(heard.len(), 1, "{heard:?}");
        assert!(heard[0].contains("second result"), "{heard:?}");
        // What the user talks about with a subagent is between the two.
        assert!(go_on("steer-user", "to the user").is_empty());
    }

    #[test]
    fn pending_notice_is_prepended_to_next_user_follow_up() {
        struct PromptCaptureAdapter {
            seen_prompts: RefCell<Vec<String>>,
        }

        impl CliAdapter for PromptCaptureAdapter {
            fn kind(&self) -> ProviderId {
                ProviderId::CLAUDE
            }

            fn run(
                &self,
                request: &AdapterRequest,
                on_event: &mut dyn FnMut(AgentEvent),
            ) -> Result<(), AdapterError> {
                self.seen_prompts.borrow_mut().push(request.prompt.clone());
                on_event(AgentEvent::TextDelta {
                    text: "Handled follow-up.".to_owned(),
                });
                Ok(())
            }
        }

        let store = SqliteStore::open_in_memory().expect("open store");
        let data_dir = TempDirGuard::new("dingo-notice-user-data");
        let work_dir = TempDirGuard::new("dingo-notice-user-work");
        let adapter = PromptCaptureAdapter {
            seen_prompts: RefCell::new(Vec::new()),
        };
        let parent = execute_run(
            &store,
            &adapter,
            None,
            &RunOptions {
                actor: crate::actor::ActorContext::user(),
                project_root: work_dir.0.clone(),
                data_dir: data_dir.0.clone(),
                parent_run_id: None,
                role_name: "alpha".to_owned(),
                prompt: "Initial".into(),
                provider: ProviderId::CLAUDE,
                watchdog: None,
                merge_policy: MergePolicy::ManualApproval,
                isolated_worktree: false,
                max_retries: 0,
                max_tool_calls: 80,
                verify: Default::default(),
                role_instructions: None,
                watchdog_instructions: None,
                cancel_flag: None,
                permission_policy: PermissionPolicy::default(),
                approval_handler: None,
            },
            &mut |_| {},
        )
        .expect("parent");

        crate::inbox::enqueue_message(
            &data_dir.0,
            &parent.id,
            "child-completed-manual",
            crate::inbox::DeliveryLane::Steer,
            "[subagent notification] manual child notice",
            true,
            crate::store::now_ms(),
        )
        .expect("enqueue notice");

        let _ = continue_run(
            &store,
            &parent.id,
            &adapter,
            None,
            &ContinueOptions {
                data_dir: data_dir.0.clone(),
                follow_up_prompt: "Next user task".into(),
                watchdog: None,
                max_retries: 0,
                max_tool_calls: 80,
                context_window_tokens: 200_000,
                auto_compact_threshold_pct: 80,
                verify: Default::default(),
                role_instructions: None,
                watchdog_instructions: None,
                cancel_flag: None,
                permission_policy: PermissionPolicy::default(),
                approval_handler: None,
            },
            &mut |_| {},
        )
        .expect("follow-up");
        let prompts = adapter.seen_prompts.borrow();
        let prompt = prompts.last().expect("prompt");
        assert!(prompt.contains("[subagent notification] manual child notice"));
        assert!(prompt.contains("Next user task"));
        assert!(
            prompt.find("manual child notice").unwrap() < prompt.find("Next user task").unwrap()
        );
        assert!(crate::inbox::load_inbox(&data_dir.0, &parent.id)
            .expect("inbox")
            .messages
            .is_empty());
    }

    #[test]
    fn compact_run_persists_digest_and_resets_session_for_continue() {
        struct PromptCaptureAdapter {
            seen_prompts: RefCell<Vec<String>>,
        }

        impl CliAdapter for PromptCaptureAdapter {
            fn kind(&self) -> ProviderId {
                ProviderId::CLAUDE
            }

            fn run(
                &self,
                request: &AdapterRequest,
                on_event: &mut dyn FnMut(AgentEvent),
            ) -> Result<(), AdapterError> {
                self.seen_prompts.borrow_mut().push(request.prompt.clone());
                on_event(AgentEvent::Started {
                    cli: ProviderId::CLAUDE,
                    model: None,
                    session_id: Some("sess-initial".to_owned()),
                });
                on_event(AgentEvent::TextDelta {
                    text: "Implemented auth handler.".to_owned(),
                });
                Ok(())
            }
        }

        let store = SqliteStore::open_in_memory().expect("open store");
        let data_dir = TempDirGuard::new("dingo-cmp-data");
        let work_dir = TempDirGuard::new("dingo-cmp-work");
        let provider = PromptCaptureAdapter {
            seen_prompts: RefCell::new(Vec::new()),
        };

        let first = execute_run(
            &store,
            &provider,
            None,
            &RunOptions {
                actor: crate::actor::ActorContext::user(),
                project_root: work_dir.0.clone(),
                data_dir: data_dir.0.clone(),
                parent_run_id: None,
                role_name: "alpha".to_owned(),
                prompt: "[image: /old.png] Build auth".into(),
                provider: ProviderId::CLAUDE,
                watchdog: None,
                merge_policy: MergePolicy::ManualApproval,
                isolated_worktree: false,
                max_retries: 0,
                max_tool_calls: 80,
                verify: Default::default(),
                role_instructions: None,
                watchdog_instructions: None,
                cancel_flag: None,
                permission_policy: PermissionPolicy::default(),
                approval_handler: None,
            },
            &mut |_| {},
        )
        .expect("first run");

        let digest = compact_run(&store, &first.id).expect("compact run");
        assert!(digest.contains("Build auth"));
        assert!(digest.contains("Implemented auth handler."));

        let after_compact = store.get_run(&first.id).expect("get").expect("exists");
        assert!(after_compact.session_id.is_none());
        assert_eq!(
            after_compact.compacted_context.as_deref(),
            Some(digest.as_str())
        );

        let _ = continue_run(
            &store,
            &first.id,
            &provider,
            None,
            &ContinueOptions {
                data_dir: data_dir.0.clone(),
                follow_up_prompt: "[image: /new.png] Add rate limiting".into(),
                watchdog: None,
                max_retries: 0,
                max_tool_calls: 80,
                context_window_tokens: 200_000,
                auto_compact_threshold_pct: 80,
                verify: Default::default(),
                role_instructions: None,
                watchdog_instructions: None,
                cancel_flag: None,
                permission_policy: PermissionPolicy::default(),
                approval_handler: None,
            },
            &mut |_| {},
        )
        .expect("continue after compact");

        let prompts = provider.seen_prompts.borrow();
        assert_eq!(prompts.len(), 2);
        assert!(prompts[1].contains("Compacted context from earlier turns:"));
        assert!(prompts[1].contains("Implemented auth handler."));
        assert!(prompts[1].contains("Add rate limiting"));
        // Only the picture of this message goes along, and the old one can still be found.
        assert_eq!(prompts[1].matches("[image: ").count(), 1);
        assert!(prompts[1].contains("[image: /new.png]"));
        assert!(prompts[1].contains("/old.png"));
    }

    #[test]
    fn scout_mode_is_read_only_and_skips_worktree() {
        struct PlanToolCheckAdapter;

        impl CliAdapter for PlanToolCheckAdapter {
            fn kind(&self) -> ProviderId {
                ProviderId::CLAUDE_OAUTH
            }

            fn run(
                &self,
                request: &AdapterRequest,
                on_event: &mut dyn FnMut(AgentEvent),
            ) -> Result<(), AdapterError> {
                let write_attempt = crate::tools::execute_tool(
                    &request.working_dir,
                    "write",
                    &serde_json::json!({ "path": "x.txt", "content": "nope" }),
                );
                assert!(write_attempt.is_error);
                assert!(write_attempt.output.contains("read-only plan mode"));
                on_event(AgentEvent::TextDelta {
                    text: "Step 1: inspect files.".to_owned(),
                });
                Ok(())
            }
        }

        let store = SqliteStore::open_in_memory().expect("open store");
        let repo_dir = TempDirGuard::new("dingo-plan-repo");
        let data_dir = TempDirGuard::new("dingo-plan-data");

        git_ok(&repo_dir.0, &["init", "-b", "main"]);
        fs::write(repo_dir.0.join("README.md"), "# repo\n").expect("write readme");

        let record = execute_run(
            &store,
            &PlanToolCheckAdapter,
            None,
            &RunOptions {
                actor: crate::actor::ActorContext::user(),
                project_root: repo_dir.0.clone(),
                data_dir: data_dir.0.clone(),
                parent_run_id: None,
                role_name: "scout".to_owned(),
                prompt: "Design refactor".into(),
                provider: ProviderId::CLAUDE_OAUTH,
                watchdog: Some(ProviderId::CLAUDE),
                merge_policy: MergePolicy::AutoMerge,
                isolated_worktree: false,
                max_retries: 2,
                max_tool_calls: 20,
                verify: vec![verify_fail_command()].into(),
                role_instructions: None,
                watchdog_instructions: None,
                cancel_flag: None,
                permission_policy: PermissionPolicy::default(),
                approval_handler: None,
            },
            &mut |_| {},
        )
        .expect("scout run");

        assert_eq!(record.role_name, "scout");
        assert!(record.worktree_path.is_none());
        assert_eq!(record.status, RunStatus::Completed);
        assert_eq!(record.summary.as_deref(), Some("Step 1: inspect files."));
    }

    struct ErroringAdapter;

    impl CliAdapter for ErroringAdapter {
        fn kind(&self) -> ProviderId {
            ProviderId::OPENCODE
        }

        fn run(
            &self,
            _request: &AdapterRequest,
            _on_event: &mut dyn FnMut(AgentEvent),
        ) -> Result<(), AdapterError> {
            Err(AdapterError::ProcessFailed {
                binary: "api".to_owned(),
                exit_code: Some(400),
                signal: None,
                stderr: "bad schema".to_owned(),
            })
        }
    }

    #[test]
    fn adapter_error_is_recorded_as_failed_event() {
        let store = SqliteStore::open_in_memory().expect("open store");
        let data_dir = TempDirGuard::new("dingo-adapter-err-data");
        let work_dir = TempDirGuard::new("dingo-adapter-err-work");

        let record = execute_run(
            &store,
            &ErroringAdapter,
            None,
            &RunOptions {
                actor: crate::actor::ActorContext::user(),
                project_root: work_dir.0.clone(),
                data_dir: data_dir.0.clone(),
                parent_run_id: None,
                role_name: "hunter".to_owned(),
                prompt: "Fail fast".into(),
                provider: ProviderId::OPENCODE,
                watchdog: None,
                merge_policy: MergePolicy::ManualApproval,
                isolated_worktree: false,
                max_retries: 0,
                max_tool_calls: 80,
                verify: Default::default(),
                role_instructions: None,
                watchdog_instructions: None,
                cancel_flag: None,
                permission_policy: PermissionPolicy::default(),
                approval_handler: None,
            },
            &mut |_| {},
        )
        .expect("run completes with failure");

        assert_eq!(record.status, RunStatus::Failed);
        let events = store.list_events(&record.id).expect("list events");
        assert!(events.iter().any(|e| matches!(
            &e.event,
            AgentEvent::Failed { message } if message.contains("bad schema")
        )));
    }

    #[test]
    fn cancel_flag_aborts_run_cleanly() {
        let store = SqliteStore::open_in_memory().expect("open store");
        let data_dir = TempDirGuard::new("dingo-cancel-data");
        let work_dir = TempDirGuard::new("dingo-cancel-work");
        let flag = Arc::new(AtomicBool::new(true));
        let provider = ScriptedAdapter::new(ProviderId::OPENCODE, vec![]);

        let record = execute_run(
            &store,
            &provider,
            None,
            &RunOptions {
                actor: crate::actor::ActorContext::user(),
                project_root: work_dir.0.clone(),
                data_dir: data_dir.0.clone(),
                parent_run_id: None,
                role_name: "hunter".to_owned(),
                prompt: "Should abort".into(),
                provider: ProviderId::OPENCODE,
                watchdog: None,
                merge_policy: MergePolicy::ManualApproval,
                isolated_worktree: false,
                max_retries: 2,
                max_tool_calls: 80,
                verify: Default::default(),
                role_instructions: None,
                watchdog_instructions: None,
                cancel_flag: Some(flag),
                permission_policy: PermissionPolicy::default(),
                approval_handler: None,
            },
            &mut |_| {},
        )
        .expect("cancelled run");

        assert_eq!(record.status, RunStatus::Cancelled);
        assert_eq!(record.error.as_deref(), Some("cancelled by user"));
    }

    #[test]
    fn effective_instructions_include_project_context_prefix() {
        let dir = TempDirGuard::new("dingo-eff-ctx");
        fs::write(dir.0.join("AGENTS.md"), "Always run cargo test.").expect("write AGENTS.md");
        let text = build_effective_role_instructions(&dir.0, "scout", Some("Role note"))
            .expect("instructions");
        let role_pos = text.find("Read-Only Architect/Scout").expect("scout");
        let base_pos = text.find("Role note").expect("base");
        let ctx_pos = text.find("Always run cargo test.").expect("ctx");
        assert!(role_pos < base_pos && base_pos < ctx_pos);
    }

    #[test]
    fn auto_compact_triggers_at_threshold_and_uses_summarizer_adapter() {
        let store = SqliteStore::open_in_memory().expect("open store");
        let data_dir = TempDirGuard::new("dingo-ac-data");
        let work_dir = TempDirGuard::new("dingo-ac-work");

        let adapter = ScriptedAdapter::new(
            ProviderId::CLAUDE,
            vec![
                vec![
                    AgentEvent::Started {
                        cli: ProviderId::CLAUDE,
                        model: None,
                        session_id: Some("sess-heavy".to_owned()),
                    },
                    AgentEvent::Usage {
                        input_tokens: 170_000,
                        output_tokens: 500,
                        cache_read_tokens: 0,
                        cache_write_tokens: 0,
                        cumulative: false,
                    },
                    AgentEvent::TextDelta {
                        text: "Heavy exploration turn.".to_owned(),
                    },
                ],
                vec![AgentEvent::TextDelta {
                    text: "LLM concise summary of auth module.".to_owned(),
                }],
                vec![AgentEvent::TextDelta {
                    text: "Continued freshly.".to_owned(),
                }],
            ],
        );

        let first = execute_run(
            &store,
            &adapter,
            None,
            &RunOptions {
                actor: crate::actor::ActorContext::user(),
                project_root: work_dir.0.clone(),
                data_dir: data_dir.0.clone(),
                parent_run_id: None,
                role_name: "alpha".to_owned(),
                prompt: "Explore repo".into(),
                provider: ProviderId::CLAUDE,
                watchdog: None,
                merge_policy: MergePolicy::ManualApproval,
                isolated_worktree: false,
                max_retries: 0,
                max_tool_calls: 80,
                verify: Default::default(),
                role_instructions: None,
                watchdog_instructions: None,
                cancel_flag: None,
                permission_policy: PermissionPolicy::default(),
                approval_handler: None,
            },
            &mut |_| {},
        )
        .expect("first run");
        assert_eq!(first.session_id.as_deref(), Some("sess-heavy"));

        let mut saw_system_notice = false;
        let second = continue_run(
            &store,
            &first.id,
            &adapter,
            None,
            &ContinueOptions {
                data_dir: data_dir.0.clone(),
                follow_up_prompt: "Now finalize".into(),
                watchdog: None,
                max_retries: 0,
                max_tool_calls: 80,
                context_window_tokens: 200_000,
                auto_compact_threshold_pct: 80,
                verify: Default::default(),
                role_instructions: None,
                watchdog_instructions: None,
                cancel_flag: None,
                permission_policy: PermissionPolicy::default(),
                approval_handler: None,
            },
            &mut |p| {
                if let RunProgress::Agent { role, .. } = p {
                    if role == "system" {
                        saw_system_notice = true;
                    }
                }
            },
        )
        .expect("continue with auto compact");

        assert!(saw_system_notice);
        let compacted = second
            .compacted_context
            .as_deref()
            .expect("compacted context after auto compact");
        assert!(
            compacted.contains("Run started at: "),
            "timeline header must survive summarization: {compacted}"
        );
        assert!(
            compacted.ends_with("LLM concise summary of auth module."),
            "{compacted}"
        );
    }

    #[test]
    fn rewind_run_with_options_chat_only_keeps_files_and_revert_restores_them() {
        let store = SqliteStore::open_in_memory().expect("open store");
        let repo_dir = TempDirGuard::new("dingo-rew-files-repo");
        let data_dir = TempDirGuard::new("dingo-rew-files-data");

        git_ok(&repo_dir.0, &["init", "-b", "main"]);
        fs::write(repo_dir.0.join("app.txt"), "initial\n").expect("write app.txt");
        git_ok(&repo_dir.0, &["add", "."]);
        git_ok(
            &repo_dir.0,
            &[
                "-c",
                "user.name=tester",
                "-c",
                "user.email=tester@local",
                "commit",
                "-m",
                "init",
            ],
        );

        let mut provider = ScriptedAdapter::new(
            ProviderId::CLAUDE,
            vec![vec![
                AgentEvent::Started {
                    cli: ProviderId::CLAUDE,
                    model: None,
                    session_id: Some("sess-chat-only".to_owned()),
                },
                AgentEvent::TextDelta {
                    text: "Modified app.txt".to_owned(),
                },
            ]],
        );
        provider.write_file_on_call = Some(("app.txt", "changed\n"));

        let run = execute_run(
            &store,
            &provider,
            None,
            &RunOptions {
                actor: crate::actor::ActorContext::user(),
                project_root: repo_dir.0.clone(),
                data_dir: data_dir.0.clone(),
                parent_run_id: None,
                role_name: "hunter".to_owned(),
                prompt: "Modify app".into(),
                provider: ProviderId::CLAUDE,
                watchdog: None,
                merge_policy: MergePolicy::ManualApproval,
                isolated_worktree: false,
                max_retries: 0,
                max_tool_calls: 80,
                verify: Default::default(),
                role_instructions: None,
                watchdog_instructions: None,
                cancel_flag: None,
                permission_policy: PermissionPolicy::default(),
                approval_handler: None,
            },
            &mut |_| {},
        )
        .expect("run");

        let wt = run.worktree_path.as_ref().expect("worktree");
        assert_eq!(fs::read_to_string(wt.join("app.txt")).unwrap(), "changed\n");
        store
            .save_conversation_history(&run.id, "hunter", r#"[{"role":"user","content":"hi"}]"#)
            .expect("save conversation history");

        // Chat-only rewind clears provider context but preserves worktree files and checkpoints.
        let cp = crate::rewind::rewind_run_with_options(&store, &run.id, 1, false)
            .expect("chat-only rewind");
        assert_eq!(cp.turn_seq, 1);
        assert_eq!(fs::read_to_string(wt.join("app.txt")).unwrap(), "changed\n");
        let reloaded = store.get_run(&run.id).expect("get run").expect("exists");
        assert!(
            reloaded.session_id.is_none(),
            "session_id must be cleared after chat-only rewind"
        );
        assert!(
            store
                .load_conversation_history(&run.id, "hunter")
                .expect("load conv")
                .is_none(),
            "conversation history must be cleared after chat-only rewind"
        );
        assert_eq!(
            store.list_checkpoints(&run.id).expect("checkpoints").len(),
            1,
            "chat-only rewind must keep checkpoints"
        );
        assert!(store
            .list_events(&run.id)
            .expect("events")
            .iter()
            .any(|ev| {
                ev.role == "system"
                    && matches!(
                        &ev.event,
                        AgentEvent::Completed { summary: Some(s) }
                            if s.contains("rewound conversation to turn 1")
                                && s.contains("files kept")
                    )
            }));

        // With revert_files = true the same checkpoint restores the file.
        let cp =
            crate::rewind::rewind_run_with_options(&store, &run.id, 1, true).expect("file rewind");
        assert_eq!(cp.turn_seq, 1);
        assert_eq!(fs::read_to_string(wt.join("app.txt")).unwrap(), "initial\n");
        assert!(
            store
                .list_checkpoints(&run.id)
                .expect("checkpoints")
                .is_empty(),
            "file rewind consumes checkpoints since the target"
        );
    }

    #[test]
    fn alpha_instructions_route_model_requests_through_dispatch() {
        let dir = TempDirGuard::new("dingo-eng-dispatch");
        let text =
            build_effective_role_instructions(&dir.0, "alpha", None).expect("alpha instructions");
        assert!(text.contains("You are Dingo's Main Alpha"));
        crate::role_names::assert_alpha_label(&text);
        crate::role_names::assert_alpha_label(ALPHA_DELEGATE_ONLY_LOCK);
        assert!(text.contains("dingo dispatch --parent \"$DINGO_RUN_ID\" [--role <name>]"));
        assert!(text.contains("Omit `--provider` and `--model`"));
        assert!(text.contains("Role routing is enforced for every delegation"));
        assert!(!text.contains("map it to `--provider`"));
        assert!(text.contains("Never launch `claude`, `opencode`, `agy`, or `codex` directly"));
    }

    /// The user decided who writes which code. No other sentence may say something else.
    #[test]
    fn alpha_fixes_small_things_and_hands_all_other_code_to_hunter() {
        let dir = TempDirGuard::new("dingo-eng-division");
        let told = |tools: &[String]| {
            build_effective_role_instructions_with_data_dir(
                &dir.0, &dir.0, None, "alpha", None, tools,
            )
            .expect("alpha instructions")
        };
        let with_tools = told(&["spawn_subagent".to_owned()]);
        let without = told(&[]);
        for text in [&with_tools, &without] {
            for rule in [
                "Answer, read, research, find causes, run commands, try things out, review, merge and install yourself",
                "Do not delegate a lookup just to delegate",
                "The only code you write is a small fix with a known cause in one code file",
                "Its tests, notes and documents do not count",
                "If it needs a second code file, stop, commit, and hand the rest to Hunter with what you found",
                "independent parts at the same time",
                "features, backlog items, work in several code files, fixes whose cause a short look does not show",
                "A Watchdog reviews code you wrote before you merge it into the main branch",
                "What the user tells you to do yourself, do yourself",
                "Hunter starts from your last commit",
            ] {
                assert!(text.contains(rule), "{rule}");
            }
            for old in ["a few steps", "a few files", "work is large"] {
                assert!(!text.contains(old), "{old}");
            }
        }
        assert!(with_tools.contains("All other code goes to Hunter with `spawn_subagent`"));
        assert!(with_tools.contains("pass `isolated: true` for independent tasks"));
        assert!(without.contains("All other code goes to Hunter with `dingo dispatch`"));
        assert!(!without.contains("isolated"), "only the tool has it");
    }

    #[test]
    fn alpha_is_told_only_of_tools_that_its_session_has() {
        use crate::session_tools::names_in_session;
        let dir = TempDirGuard::new("dingo-eng-told");
        let mut known = names_in_session(ProviderId::OPENAI, true, false, false);
        known.extend(names_in_session(ProviderId::CLAUDE, true, false, false));
        // It has a line of its own, which depends on whether there is a browser.
        known.retain(|name| name != crate::browser::TOOL);
        let told = |tools: &[String]| {
            build_effective_role_instructions_with_data_dir(
                &dir.0, &dir.0, None, "alpha", None, tools,
            )
            .expect("alpha instructions")
        };
        for (provider, daemon, read_only, delegate_only) in [
            (ProviderId::OPENAI, true, false, false),
            (ProviderId::CLAUDE, true, false, false),
            (ProviderId::CODEX, true, true, false),
            (ProviderId::CODEX, false, false, true),
            (ProviderId::CLAUDE, false, false, false),
        ] {
            let tools = names_in_session(provider, daemon, read_only, delegate_only);
            let text = told(&tools);
            // The rule about changing bots says itself what to do without the tools.
            let text = text.replace(
                text.lines()
                    .find(|line| line.starts_with("- Only the user and authorized Alpha"))
                    .expect("rule about bots"),
                "",
            );
            for name in &known {
                assert!(
                    tools.contains(name) || !text.contains(&format!("`{name}`")),
                    "{provider}, daemon {daemon}: it has no {name}"
                );
            }
        }
        let text = told(&names_in_session(ProviderId::CLAUDE, true, false, false));
        for named in [
            "`council`",
            "`best-of-n`",
            "`review-panel`",
            "`stop_subagent`",
        ] {
            assert!(text.contains(named), "{named}");
        }
    }

    #[test]
    fn scout_may_read_through_the_shell_and_never_write() {
        let dir = TempDirGuard::new("dingo-eng-scout");
        let text = build_effective_role_instructions(&dir.0, "scout", None).expect("scout");
        assert!(
            text.contains("use it for commands that only read"),
            "{text}"
        );
        assert!(text.contains("Do NOT edit files"), "{text}");
        assert!(!text.contains("Do NOT attempt to edit files or run shell"));
    }

    #[test]
    fn alpha_works_itself_unless_the_user_switched_that_off() {
        let config = ProjectConfig::default();
        assert!(!alpha_delegate_only_for("alpha", &config));
        let toml = "[defaults]\nalpha_solo = false\n";
        let config = ProjectConfig::from_toml_str(toml).expect("parse alpha_solo");
        assert!(alpha_delegate_only_for("alpha", &config));
        assert!(!alpha_delegate_only_for("hunter", &config));
    }

    #[test]
    fn alpha_lock_prompt_is_fixed_at_top_and_idempotent() {
        let locked = alpha_lock_prompt("Compacted context from earlier turns:\nsummary");
        assert!(locked.starts_with(ALPHA_DELEGATE_ONLY_LOCK));
        assert!(locked.contains("Compacted context from earlier turns:"));
        assert_eq!(alpha_lock_prompt(&locked), locked);
        assert_eq!(
            alpha_lock_prompt("User follow-up (at 2026-12-15T00:00:00+03:00):\nnext"),
            format!(
                "{ALPHA_DELEGATE_ONLY_LOCK}\n\nUser follow-up (at 2026-12-15T00:00:00+03:00):\nnext"
            )
        );
    }

    #[test]
    fn build_effective_role_instructions_includes_custom_roles_catalog() {
        let dir = TempDirGuard::new("dingo-eng-roles");
        crate::config::create_role(
            &dir.0,
            false,
            "designer",
            "Design systems & CSS craft",
            "Follow accessible contrast.",
            None,
            None,
        )
        .expect("create designer role");

        let built = build_effective_role_instructions(&dir.0, "alpha", None).expect("instructions");
        assert!(built.contains("list_roles"));
        assert!(built.contains("create_role"));
        assert!(built.contains("create_workflow"));
        // Dynamic role catalog lives in the per-turn user context preamble, not the frozen system prompt.
        assert!(!built.contains("Design systems & CSS craft"));

        let preamble = build_turn_context_preamble(&dir.0, None).expect("turn context preamble");
        assert!(preamble.contains("<dingo-turn-context>"));
        assert!(preamble.contains("`egm`"));
        assert!(preamble.contains("`designer`"));
        assert!(preamble.contains("Design systems & CSS craft"));
    }

    fn guard_test_run(
        id: &str,
        parent: Option<&str>,
        project_root: &Path,
        worktree_path: Option<&Path>,
    ) -> RunRecord {
        let now = now_ms();
        RunRecord {
            routing: None,
            bot_id: None,
            bot_revision_id: None,
            project_id: None,
            trigger: None,
            id: id.to_owned(),
            parent_run_id: parent.map(ToOwned::to_owned),
            role_name: "hunter".to_owned(),
            project_root: project_root.to_path_buf(),
            prompt: "Work".to_owned(),
            provider: ProviderId::OPENCODE,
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
            created_at_ms: now,
            updated_at_ms: now,
            summary: None,
            error: None,
            worktree_path: worktree_path.map(Path::to_path_buf),
            branch_name: worktree_path.map(|_| "dingo/guard".to_owned()),
            base_branch: worktree_path.map(|_| "main".to_owned()),
            name: Some("Guard".to_owned()),
        }
    }

    #[test]
    fn exec_dir_guard_rejects_project_root_when_session_worktree_is_active() {
        let store = SqliteStore::open_in_memory().expect("open store");
        let project = TempDirGuard::new("dingo-guard-proj");
        let worktree = TempDirGuard::new("dingo-guard-wt");
        store
            .insert_run(&guard_test_run(
                "guard-root-1",
                None,
                &project.0,
                Some(&worktree.0),
            ))
            .expect("insert root");
        store
            .insert_run(&guard_test_run(
                "guard-child-1",
                Some("guard-root-1"),
                &project.0,
                None,
            ))
            .expect("insert child");

        let err = ensure_exec_dir_matches_session_worktree(
            &store,
            "guard-child-1",
            &project.0,
            &project.0,
            None,
            false,
        )
        .expect_err("project root must be rejected while the worktree is active");
        assert!(matches!(err, EngineError::WorktreeExecDirMismatch { .. }));

        ensure_exec_dir_matches_session_worktree(
            &store,
            "guard-child-1",
            &project.0,
            &worktree.0,
            None,
            false,
        )
        .expect("the session worktree is a valid exec dir");
        ensure_exec_dir_matches_session_worktree(
            &store,
            "guard-child-1",
            &project.0,
            &project.0,
            None,
            true,
        )
        .expect("direct-mode roles may run in the project root");
    }

    #[test]
    fn exec_dir_guard_allows_sessions_without_a_worktree_or_with_a_missing_one() {
        let store = SqliteStore::open_in_memory().expect("open store");
        let project = TempDirGuard::new("dingo-guard-plain");
        store
            .insert_run(&guard_test_run("guard-solo-1", None, &project.0, None))
            .expect("insert solo");
        ensure_exec_dir_matches_session_worktree(
            &store,
            "guard-solo-1",
            &project.0,
            &project.0,
            None,
            false,
        )
        .expect("no worktree means the project root is fine");

        let missing = project.0.join("deleted-worktree");
        store
            .insert_run(&guard_test_run(
                "guard-root-2",
                None,
                &project.0,
                Some(&missing),
            ))
            .expect("insert root");
        ensure_exec_dir_matches_session_worktree(
            &store,
            "guard-root-2",
            &project.0,
            &project.0,
            None,
            false,
        )
        .expect("a deleted worktree keeps the existing project-root fallback");
    }

    #[test]
    fn turn_context_preamble_reports_the_working_directory() {
        let dir = TempDirGuard::new("dingo-preamble-exec");
        let cfg = ProjectConfig::default();
        let preamble = build_turn_context(&dir.0, None, &cfg, now_ms(), Some(&dir.0), None).full();
        assert!(preamble.contains(&format!("Working directory: {}", dir.0.display())));
    }

    #[test]
    fn turn_context_preamble_leads_with_pack_routing_before_custom_roles() {
        let dir = TempDirGuard::new("dingo-preamble-pack-routing");
        let data_dir = TempDirGuard::new("dingo-preamble-pack-routing-data");
        crate::config::create_role(
            &dir.0,
            false,
            "designer",
            "Design systems & CSS craft",
            "Follow accessible contrast.",
            None,
            None,
        )
        .expect("create designer role");

        let mut cfg = ProjectConfig::default();
        cfg.roles.insert(
            "hunter".to_owned(),
            RoleModelConfig {
                provider: Some(ProviderId::CLAUDE_OAUTH),
                model: Some("claude-sonnet-5-5".to_owned()),
                ..RoleModelConfig::default()
            },
        );

        let preamble =
            build_turn_context(&dir.0, None, &cfg, now_ms(), None, Some(&data_dir.0)).full();

        assert!(preamble.contains("Pack routing"));
        assert!(preamble.contains("- Hunter: "));
        assert!(preamble.contains("- Scout: "));
        assert!(preamble.contains("- Watchdog: "));
        assert!(!preamble.contains("(provider)"));
        assert!(preamble.contains("claude-sonnet-5-5"));
        assert!(preamble.contains("Custom roles (ONLY use when the user explicitly names one"));

        let pack_idx = preamble.find("Pack routing").expect("pack routing section");
        let custom_idx = preamble.find("Custom roles").expect("custom roles section");
        assert!(
            pack_idx < custom_idx,
            "pack routing must precede the custom roles catalog"
        );
        let designer_idx = preamble.find("`designer`").expect("designer role line");
        assert!(
            custom_idx < designer_idx,
            "custom roles must be labeled explicit-request-only above the catalog"
        );
    }

    #[cfg(unix)]
    #[test]
    fn on_finish_hooks_run_only_after_config_approval() {
        let store = SqliteStore::open_in_memory().expect("open store");
        let project_dir = TempDirGuard::new("dingo-hook-proj");
        let data_dir = TempDirGuard::new("dingo-hook-data");

        fs::create_dir_all(project_dir.0.join(".dingo")).expect("mkdir .dingo");
        fs::write(
            project_dir.0.join(".dingo/config.toml"),
            r#"
[hooks]
on_finish = ["printf '%s:%s' \"$DINGO_ROLE\" \"$DINGO_RUN_ID\" > finish_marker.txt"]
"#,
        )
        .expect("write config.toml");

        let marker_path = project_dir.0.join("finish_marker.txt");
        let run_once = || {
            let provider = ScriptedAdapter::new(
                ProviderId::OPENCODE,
                vec![vec![AgentEvent::TextDelta {
                    text: "Done".to_owned(),
                }]],
            );
            execute_run(
                &store,
                &provider,
                None,
                &RunOptions {
                    actor: crate::actor::ActorContext::user(),
                    project_root: project_dir.0.clone(),
                    data_dir: data_dir.0.clone(),
                    parent_run_id: None,
                    role_name: "alpha".to_owned(),
                    prompt: "Say hi".into(),
                    provider: ProviderId::OPENCODE,
                    watchdog: None,
                    merge_policy: MergePolicy::ManualApproval,
                    isolated_worktree: false,
                    max_retries: 0,
                    max_tool_calls: 20,
                    verify: Default::default(),
                    role_instructions: None,
                    watchdog_instructions: None,
                    cancel_flag: None,
                    permission_policy: PermissionPolicy::default(),
                    approval_handler: None,
                },
                &mut |_| {},
            )
            .expect("run")
        };

        run_once();
        assert!(
            !marker_path.exists(),
            "an unapproved repo on_finish hook must not execute"
        );

        crate::trust::approve_project_file(
            &data_dir.0,
            crate::trust::TrustKind::Config,
            &project_dir.0,
            None,
            1_700_000_000_000,
        )
        .expect("approve project config");
        let run = run_once();
        let marker = fs::read_to_string(&marker_path).expect("finish marker created");
        assert_eq!(marker, format!("alpha:{}", run.id));
    }

    #[test]
    fn what_a_cli_reports_is_said_once_per_run_even_when_the_text_changes() {
        struct Chatty(RefCell<u32>);
        impl CliAdapter for Chatty {
            fn kind(&self) -> ProviderId {
                ProviderId::AGY
            }
            fn run(
                &self,
                _request: &AdapterRequest,
                on_event: &mut dyn FnMut(AgentEvent),
            ) -> Result<(), AdapterError> {
                *self.0.borrow_mut() += 1;
                on_event(AgentEvent::TextDelta {
                    text: "Done".to_owned(),
                });
                Ok(())
            }
            fn take_run_notices(&self) -> Vec<String> {
                vec![format!("log line {}", self.0.borrow())]
            }
        }
        let store = SqliteStore::open_in_memory().expect("open store");
        let project = TempDirGuard::new("dingo-chatty-proj");
        let data = TempDirGuard::new("dingo-chatty-data");
        let provider = Chatty(RefCell::new(0));
        let options = alpha_options(&data, &project, ProviderId::AGY);
        let run = execute_run(&store, &provider, None, &options, &mut |_| {}).expect("run");
        for _ in 0..2 {
            let options = ContinueOptions {
                data_dir: data.0.clone(),
                follow_up_prompt: "More".into(),
                watchdog: None,
                max_retries: 0,
                max_tool_calls: 20,
                context_window_tokens: 200_000,
                auto_compact_threshold_pct: 80,
                verify: Default::default(),
                role_instructions: None,
                watchdog_instructions: None,
                cancel_flag: None,
                permission_policy: PermissionPolicy::default(),
                approval_handler: None,
            };
            continue_run(&store, &run.id, &provider, None, &options, &mut |_| {}).expect("turn");
        }
        let events = store.list_events(&run.id).expect("events");
        let warnings: Vec<_> = events
            .iter()
            .filter_map(|event| match &event.event {
                AgentEvent::TextDelta { text } if text.starts_with("[warning]") => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("log line 1"), "{warnings:?}");
    }

    #[test]
    fn warnings_do_not_push_the_conversation_out_of_the_digest() {
        let text = |text: &str| AgentEvent::TextDelta {
            text: text.to_owned(),
        };
        let (store, run, _data, _work) = run_scripted_turn(vec![text("Added the auth handler.")]);
        for _ in 0..30 {
            let seq = store.next_event_seq(&run.id).expect("seq");
            let warning = text("[warning] .dingo/config.toml is not approved");
            store
                .append_event(&run.id, seq, "system", &warning)
                .expect("append");
        }
        let digest = compact_run(&store, &run.id).expect("compact");
        assert!(digest.contains("] Added the auth handler."), "{digest}");
        assert!(!digest.contains("[warning]"), "{digest}");
    }

    #[test]
    fn a_run_says_once_that_it_skips_an_unapproved_file() {
        let store = SqliteStore::open_in_memory().expect("open store");
        let project = TempDirGuard::new("dingo-skipped-proj");
        let data = TempDirGuard::new("dingo-skipped-data");
        let write = |name: &str, body: &str| {
            fs::create_dir_all(project.0.join(".dingo")).expect("mkdir .dingo");
            fs::write(project.0.join(".dingo").join(name), body).expect("write project file");
        };
        write(
            "hooks.toml",
            "[[hooks]]\nevent = \"SessionStart\"\ncommand = \"true\"\n",
        );
        let provider = || {
            let done = AgentEvent::TextDelta {
                text: "Done".to_owned(),
            };
            ScriptedAdapter::new(ProviderId::OPENCODE, vec![vec![done]])
        };
        let options = RunOptions {
            actor: crate::actor::ActorContext::user(),
            project_root: project.0.clone(),
            data_dir: data.0.clone(),
            parent_run_id: None,
            role_name: "alpha".to_owned(),
            prompt: "Say hi".into(),
            provider: ProviderId::OPENCODE,
            watchdog: None,
            merge_policy: MergePolicy::ManualApproval,
            isolated_worktree: false,
            max_retries: 0,
            max_tool_calls: 20,
            verify: Default::default(),
            role_instructions: None,
            watchdog_instructions: None,
            cancel_flag: None,
            permission_policy: PermissionPolicy::default(),
            approval_handler: None,
        };
        let run = execute_run(&store, &provider(), None, &options, &mut |_| {}).expect("run");
        let warned_files = || {
            let events = store.list_events(&run.id).expect("events");
            let texts = events.into_iter().filter_map(|e| match e.event {
                AgentEvent::TextDelta { text } if e.role == "system" => Some(text),
                _ => None,
            });
            texts
                .filter_map(|text| {
                    Some(
                        text.strip_prefix("[warning] ")?
                            .split(' ')
                            .next()?
                            .to_owned(),
                    )
                })
                .collect::<Vec<_>>()
        };
        let follow_up = || {
            let options = ContinueOptions {
                data_dir: data.0.clone(),
                follow_up_prompt: "More".into(),
                watchdog: None,
                max_retries: 0,
                max_tool_calls: 20,
                context_window_tokens: 200_000,
                auto_compact_threshold_pct: 80,
                verify: Default::default(),
                role_instructions: None,
                watchdog_instructions: None,
                cancel_flag: None,
                permission_policy: PermissionPolicy::default(),
                approval_handler: None,
            };
            continue_run(&store, &run.id, &provider(), None, &options, &mut |_| {}).expect("turn");
        };

        assert_eq!(warned_files(), [".dingo/hooks.toml"]);
        follow_up();
        assert_eq!(warned_files(), [".dingo/hooks.toml"], "said twice");
        write("config.toml", "[hooks]\non_finish = [\"true\"]\n");
        follow_up();
        assert_eq!(warned_files(), [".dingo/hooks.toml", ".dingo/config.toml"]);
    }

    #[test]
    fn rewind_run_clears_session_id_and_records_rewind_notice() {
        let store = SqliteStore::open_in_memory().expect("open store");
        let repo_dir = TempDirGuard::new("dingo-rew-sess-repo");
        let data_dir = TempDirGuard::new("dingo-rew-sess-data");

        git_ok(&repo_dir.0, &["init", "-b", "main"]);
        fs::write(repo_dir.0.join("app.txt"), "v1\n").expect("write app.txt");
        git_ok(&repo_dir.0, &["add", "."]);
        git_ok(
            &repo_dir.0,
            &[
                "-c",
                "user.name=tester",
                "-c",
                "user.email=tester@local",
                "commit",
                "-m",
                "init",
            ],
        );

        let mut provider = ScriptedAdapter::new(
            ProviderId::CLAUDE,
            vec![vec![
                AgentEvent::Started {
                    cli: ProviderId::CLAUDE,
                    model: Some("claude-sonnet-5-5".to_owned()),
                    session_id: Some("sess-before-rewind".to_owned()),
                },
                AgentEvent::TextDelta {
                    text: "Updated app.txt".to_owned(),
                },
            ]],
        );
        provider.write_file_on_call = Some(("app.txt", "v2\n"));

        let run = execute_run(
            &store,
            &provider,
            None,
            &RunOptions {
                actor: crate::actor::ActorContext::user(),
                project_root: repo_dir.0.clone(),
                data_dir: data_dir.0.clone(),
                parent_run_id: None,
                role_name: "hunter".to_owned(),
                prompt: "Modify app".into(),
                provider: ProviderId::CLAUDE,
                watchdog: None,
                merge_policy: MergePolicy::ManualApproval,
                isolated_worktree: false,
                max_retries: 0,
                max_tool_calls: 80,
                verify: Default::default(),
                role_instructions: None,
                watchdog_instructions: None,
                cancel_flag: None,
                permission_policy: PermissionPolicy::default(),
                approval_handler: None,
            },
            &mut |_| {},
        )
        .expect("run");

        assert_eq!(run.session_id.as_deref(), Some("sess-before-rewind"));
        store
            .save_conversation_history(&run.id, "hunter", r#"[{"role":"user","content":"hi"}]"#)
            .expect("save conversation history");

        let cp = crate::rewind::rewind_run_with_options(&store, &run.id, 1, true).expect("rewind");
        assert_eq!(cp.label, "turn 1");

        let reloaded = store.get_run(&run.id).expect("get run").expect("exists");
        assert!(
            reloaded.session_id.is_none(),
            "session_id must be cleared after rewind"
        );
        assert!(
            store
                .load_conversation_history(&run.id, "hunter")
                .expect("load conv")
                .is_none(),
            "conversation history must be cleared after rewind"
        );

        let events = store.list_events(&run.id).expect("list events");
        assert!(events.iter().any(|ev| {
            ev.role == "system"
                && matches!(
                    &ev.event,
                    AgentEvent::Completed { summary: Some(s) }
                        if s.contains("rewound to turn 1") && s.contains("session reset")
                )
        }));
    }

    #[test]
    fn approved_routes_are_ordered_and_distinguish_models_on_one_backend() {
        let cfg = ProjectConfig::from_toml_str(
            r#"
            [defaults]
            fallback_providers = ["claude"]
            [defaults.role_fallbacks]
            Hunter = ["claude", "openai:@local/primary", "openai:@local/backup", "opencode:last"]
            Alpha = []
        "#,
        )
        .unwrap();
        let routes = cfg.defaults.approved_fallbacks("hunter");
        assert!(cfg.defaults.approved_fallbacks("alpha").is_empty());
        let mut tried = HashSet::from([(ProviderId::OPENAI, Some("@local/primary".to_owned()))]);
        let backup = next_approved_route(&routes, &tried, None).unwrap();
        assert_eq!(
            backup,
            (ProviderId::OPENAI, Some("@local/backup".to_owned()))
        );
        tried.insert(backup);
        assert_eq!(
            next_approved_route(&routes, &tried, None),
            Some((ProviderId::OPENCODE, Some("last".to_owned())))
        );
        assert!(next_approved_route(&[], &tried, None).is_none());
    }

    #[test]
    fn retry_backoff_and_fallback_provider_selection_on_rate_limit() {
        // 1. Backoff computation & Retry-After clamping.
        let rl_with_after = AdapterError::RateLimited {
            retry_after: Some(Duration::from_secs(12)),
            message: "429".to_owned(),
        };
        assert_eq!(
            compute_retry_delay(&rl_with_after, 0, 1_000, 30_000),
            Duration::from_secs(12)
        );
        let rl_huge = AdapterError::RateLimited {
            retry_after: Some(Duration::from_secs(120)),
            message: "429".to_owned(),
        };
        assert_eq!(
            compute_retry_delay(&rl_huge, 0, 1_000, 30_000),
            Duration::from_secs(30)
        );
        let transient = AdapterError::Transient("503".to_owned());
        assert_eq!(
            compute_retry_delay(&transient, 0, 1_000, 30_000),
            Duration::from_secs(1)
        );
        assert_eq!(
            compute_retry_delay(&transient, 1, 1_000, 30_000),
            Duration::from_secs(2)
        );
        assert_eq!(
            compute_retry_delay(&transient, 2, 1_000, 30_000),
            Duration::from_secs(4)
        );

        // 2. Quota-aware fallback candidate selection skips tried and exhausted providers.
        let snapshot = QuotaSnapshot {
            fetched_at_ms: now_ms(),
            providers: vec![
                crate::quota::ProviderQuotaStatus {
                    provider: "claude".to_owned(),
                    windows: vec![crate::quota::QuotaWindow {
                        label: "5h".to_owned(),
                        used_pct: 100,
                        remaining_pct: 0,
                        reset_at: None,
                    }],
                    models: vec![],
                    summary: None,
                    local_5h: Default::default(),
                    local_7d: Default::default(),
                    error: None,
                },
                crate::quota::ProviderQuotaStatus {
                    provider: "antigravity".to_owned(),
                    windows: vec![crate::quota::QuotaWindow {
                        label: "gemini_min".to_owned(),
                        used_pct: 20,
                        remaining_pct: 80,
                        reset_at: None,
                    }],
                    models: vec![],
                    summary: None,
                    local_5h: Default::default(),
                    local_7d: Default::default(),
                    error: None,
                },
            ],
        };
        let fallbacks = vec![
            "opencode".to_owned(),
            "claude-oauth".to_owned(),
            "antigravity:gemini-2.5-pro".to_owned(),
        ];
        let mut tried = HashSet::new();
        tried.insert(ProviderId::OPENCODE);
        let chosen = select_fallback_provider(&fallbacks, &tried, Some(&snapshot));
        assert_eq!(
            chosen,
            Some((ProviderId::ANTIGRAVITY, Some("gemini-2.5-pro".to_owned())))
        );

        // 3. End-to-end RunContext retry + fallback failover on AdapterError::RateLimited.
        struct AlwaysRateLimitedAdapter {
            kind: ProviderId,
            calls: RefCell<u32>,
            seen_sessions: RefCell<Vec<Option<String>>>,
            fail_count: u32,
        }

        impl CliAdapter for AlwaysRateLimitedAdapter {
            fn kind(&self) -> ProviderId {
                self.kind
            }

            fn keeps_context(&self, _session_id: &str, _live: bool) -> bool {
                true
            }

            fn run(
                &self,
                request: &AdapterRequest,
                on_event: &mut dyn FnMut(AgentEvent),
            ) -> Result<(), AdapterError> {
                self.run_with_session(request, None, on_event)
            }

            fn run_with_session(
                &self,
                _request: &AdapterRequest,
                resume_session_id: Option<&str>,
                on_event: &mut dyn FnMut(AgentEvent),
            ) -> Result<(), AdapterError> {
                let mut calls = self.calls.borrow_mut();
                *calls += 1;
                self.seen_sessions
                    .borrow_mut()
                    .push(resume_session_id.map(ToOwned::to_owned));
                if *calls <= self.fail_count {
                    on_event(AgentEvent::Started {
                        cli: self.kind,
                        model: None,
                        session_id: Some("sess-preserve-me".to_owned()),
                    });
                    return Err(AdapterError::RateLimited {
                        retry_after: Some(Duration::from_millis(2)),
                        message: "429 too many requests".to_owned(),
                    });
                }
                on_event(AgentEvent::TextDelta {
                    text: "Recovered on retry".to_owned(),
                });
                Ok(())
            }
        }

        let store = SqliteStore::open_in_memory().expect("open store");
        let work_dir = TempDirGuard::new("dingo-fb-work");
        let data_dir = TempDirGuard::new("dingo-fb-data");
        let run_id = "run-retry-fb-1".to_owned();
        store
            .insert_run(&RunRecord {
                routing: None,
                bot_id: None,
                bot_revision_id: None,
                project_id: None,
                trigger: None,
                id: run_id.clone(),
                parent_run_id: None,
                role_name: "hunter".to_owned(),
                project_root: work_dir.0.clone(),
                prompt: "Task".to_owned(),
                provider: ProviderId::OPENCODE,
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
                created_at_ms: now_ms(),
                updated_at_ms: now_ms(),
                summary: None,
                error: None,
                worktree_path: None,
                branch_name: None,
                base_branch: None,
                name: Some("Atlas".to_owned()),
            })
            .expect("insert run");

        // 3a. Succeeds on retry while preserving session_id.
        let mut cfg = ProjectConfig::default();
        let retry_adapter = AlwaysRateLimitedAdapter {
            kind: ProviderId::OPENCODE,
            calls: RefCell::new(0),
            seen_sessions: RefCell::new(Vec::new()),
            fail_count: 1,
        };
        let policy = PermissionPolicy::default();
        let mut progress_log = Vec::new();
        let mut on_prog = |p: RunProgress| progress_log.push(p);
        let mut ctx = RunContext {
            place: &Place::undecided(),
            store: &store,
            config: &cfg,
            run_id: &run_id,
            role_name: "hunter",
            data_dir: &data_dir.0,
            project_root: &work_dir.0,
            seq: 0,
            max_attempts: 1,
            max_tool_calls: 20,
            cancel_flag: None,
            permission_policy: &policy,
            approval_handler: None,
            session_id: None,
            shortened: false,
            cached_quota_snapshot: None,
            fetch_live_quota_for_fallback: false,
            adapter_retry_max: 2,
            backoff_base_ms: 1,
            backoff_cap_ms: 10,
            fallback_adapter_factory: None,
            alpha_delegate_only: false,
            actor: ActorContext::user(),
            turn_end: TurnEnd::default(),
            on_progress: &mut on_prog,
        };
        let req = AdapterRequest {
            prompt: "Do work".to_owned(),
            working_dir: work_dir.0.clone(),
            role_instructions: None,
        };
        let res = ctx
            .run_agent("hunter", &retry_adapter, &req, None, None, None)
            .expect("retry succeeds");
        assert!(res.error.is_none());
        assert_eq!(res.output_text, "Recovered on retry");
        assert_eq!(
            *retry_adapter.seen_sessions.borrow(),
            vec![None, Some("sess-preserve-me".to_owned())]
        );

        // Trying a used-up subscription again is useless. The run hears when it works again.
        struct UsedUp(RefCell<u32>);
        impl CliAdapter for UsedUp {
            fn kind(&self) -> ProviderId {
                ProviderId::OPENCODE
            }
            fn run(
                &self,
                _: &AdapterRequest,
                _: &mut dyn FnMut(AgentEvent),
            ) -> Result<(), AdapterError> {
                *self.0.borrow_mut() += 1;
                Err(AdapterError::UsageLimit {
                    resets_at_ms: 77,
                    message: "session limit".to_owned(),
                })
            }
        }
        let used_up = UsedUp(RefCell::new(0));
        let res = ctx
            .run_agent("hunter", &used_up, &req, None, None, None)
            .unwrap();
        assert_eq!(res.limit_resets_at, Some(77));
        assert_eq!(*used_up.0.borrow(), 1);

        drop(ctx);

        // 3b. Exhausted retries fail over to healthy fallback agent and switch to full prompt.
        cfg.defaults.fallback_providers = vec!["claude-oauth".to_owned(), "antigravity".to_owned()];
        let always_rl = AlwaysRateLimitedAdapter {
            kind: ProviderId::OPENCODE,
            calls: RefCell::new(0),
            seen_sessions: RefCell::new(Vec::new()),
            fail_count: 99,
        };
        let captured_fallback_prompts =
            Arc::new(std::sync::Mutex::new(Vec::<(ProviderId, String)>::new()));
        let cap_clone = Arc::clone(&captured_fallback_prompts);
        let factory = move |kind: ProviderId, _model: Option<&str>| -> Box<dyn CliAdapter> {
            struct CapturingFallback {
                kind: ProviderId,
                captured: Arc<std::sync::Mutex<Vec<(ProviderId, String)>>>,
            }
            impl CliAdapter for CapturingFallback {
                fn kind(&self) -> ProviderId {
                    self.kind
                }
                fn run(
                    &self,
                    request: &AdapterRequest,
                    on_event: &mut dyn FnMut(AgentEvent),
                ) -> Result<(), AdapterError> {
                    self.captured
                        .lock()
                        .unwrap()
                        .push((self.kind, request.prompt.clone()));
                    on_event(AgentEvent::Started {
                        cli: self.kind,
                        model: None,
                        session_id: Some("backup-only".into()),
                    });
                    on_event(AgentEvent::TextDelta {
                        text: format!("Completed via {}", self.kind),
                    });
                    Ok(())
                }
            }
            Box::new(CapturingFallback {
                kind,
                captured: Arc::clone(&cap_clone),
            })
        };

        let mut progress_fb = Vec::new();
        let mut on_prog_fb = |p: RunProgress| progress_fb.push(p);
        let mut ctx_fb = RunContext {
            place: &Place::undecided(),
            store: &store,
            config: &cfg,
            run_id: &run_id,
            role_name: "hunter",
            data_dir: &data_dir.0,
            project_root: &work_dir.0,
            seq: store.next_event_seq(&run_id).unwrap(),
            max_attempts: 1,
            max_tool_calls: 20,
            cancel_flag: None,
            permission_policy: &policy,
            approval_handler: None,
            session_id: Some("sess-old-provider".to_owned()),
            shortened: false,
            cached_quota_snapshot: Some(snapshot),
            fetch_live_quota_for_fallback: false,
            adapter_retry_max: 1,
            backoff_base_ms: 1,
            backoff_cap_ms: 10,
            fallback_adapter_factory: Some(&factory),
            alpha_delegate_only: false,
            actor: ActorContext::user(),
            turn_end: TurnEnd::default(),
            on_progress: &mut on_prog_fb,
        };
        let delta_req = AdapterRequest {
            prompt: "Delta feedback only".to_owned(),
            working_dir: work_dir.0.clone(),
            role_instructions: None,
        };
        let fb_res = ctx_fb
            .run_agent(
                "hunter",
                &always_rl,
                &delta_req,
                Some("FULL TASK + feedback"),
                Some("sess-old-provider"),
                None,
            )
            .expect("fallback succeeds");
        assert!(fb_res.error.is_none());
        assert!(ctx_fb.session_id.is_none());
        assert!(store
            .get_run(&run_id)
            .unwrap()
            .unwrap()
            .session_id
            .is_none());
        assert_eq!(fb_res.output_text, "Completed via antigravity");
        // An approved fallback comes before waiting.
        let res = ctx_fb
            .run_agent("hunter", &used_up, &delta_req, Some("FULL"), None, None)
            .unwrap();
        assert_eq!(res.output_text, "Completed via antigravity");
        assert_eq!((res.error, res.limit_resets_at), (None, None));
        drop(ctx_fb);
        let captured = captured_fallback_prompts.lock().unwrap();
        assert_eq!(captured.len(), 2);
        assert_eq!(captured[0].0, ProviderId::ANTIGRAVITY);
        assert_eq!(captured[0].1, "FULL TASK + feedback");
        assert!(progress_fb.iter().any(|p| matches!(
            p,
            RunProgress::Agent {
                role,
                event: AgentEvent::TextDelta { text }
            } if role == "system" && text.contains("[fallback]") && text.contains("antigravity")
        )));
        drop(captured);

        // 3c. A session that got only what is new passes everything on to the fallback agent.
        store
            .transition_run_status(&run_id, RunStatus::Failed, None, None)
            .expect("end the turn");
        let session = "sess-old-provider";
        let mut ignore = |_: RunProgress| {};
        let mut ctx = RunContext {
            place: &Place::undecided(),
            store: &store,
            config: &cfg,
            run_id: &run_id,
            role_name: "hunter",
            data_dir: &data_dir.0,
            project_root: &work_dir.0,
            seq: store.next_event_seq(&run_id).unwrap(),
            max_attempts: 1,
            max_tool_calls: 20,
            cancel_flag: None,
            permission_policy: &policy,
            approval_handler: None,
            session_id: Some(session.to_owned()),
            shortened: false,
            cached_quota_snapshot: None,
            fetch_live_quota_for_fallback: false,
            adapter_retry_max: 0,
            backoff_base_ms: 1,
            backoff_cap_ms: 10,
            fallback_adapter_factory: Some(&factory),
            alpha_delegate_only: false,
            actor: ActorContext::user(),
            turn_end: TurnEnd::default(),
            on_progress: &mut ignore,
        };
        let told = build_turn_context(
            &work_dir.0,
            Some(&store),
            &cfg,
            0,
            Some(&work_dir.0),
            Some(&data_dir.0),
        );
        let listener = ctx.listener(ProviderId::OPENCODE, session);
        told.heard_by(listener).keep(&data_dir.0, &run_id);
        run_execution_loop(
            &mut ctx,
            &always_rl,
            None,
            &LoopParams {
                initial_status: RunStatus::Failed,
                primary_role: "hunter",
                raw_task_prompt: "Go on",
                turn_body: "Go on",
                said: None,
                run_started_ms: 0,
                exec_dir: &work_dir.0,
                worktree_handle: None,
                owns_worktree: false,
                initial_project_porcelain: None,
                verify: &VerifyConfig::default(),
                role_instructions: None,
                watchdog_instructions: None,
            },
        )
        .expect("fallback turn");
        let captured = captured_fallback_prompts.lock().unwrap();
        let (_, passed_on) = captured.last().expect("a fallback prompt");
        assert!(passed_on.contains("Pack routing ("), "{passed_on}");
        assert!(!data_dir
            .0
            .join("turn-context")
            .join(format!("{run_id}.json"))
            .exists());
    }

    #[test]
    fn frozen_system_prompt_stays_stable_while_turn_context_updates() {
        struct CaptureBothAdapter {
            seen_system: RefCell<Vec<Option<String>>>,
            seen_prompts: RefCell<Vec<String>>,
        }

        impl CliAdapter for CaptureBothAdapter {
            fn kind(&self) -> ProviderId {
                ProviderId::CLAUDE
            }

            fn run(
                &self,
                request: &AdapterRequest,
                on_event: &mut dyn FnMut(AgentEvent),
            ) -> Result<(), AdapterError> {
                self.seen_system
                    .borrow_mut()
                    .push(request.role_instructions.clone());
                self.seen_prompts.borrow_mut().push(request.prompt.clone());
                on_event(AgentEvent::Started {
                    cli: ProviderId::CLAUDE,
                    model: Some("claude-sonnet-5-5".to_owned()),
                    session_id: Some("sess-frozen".to_owned()),
                });
                on_event(AgentEvent::TextDelta {
                    text: "Ack".to_owned(),
                });
                Ok(())
            }
        }

        let store = SqliteStore::open_in_memory().expect("open store");
        let project_dir = TempDirGuard::new("dingo-frozen-proj");
        let data_dir = TempDirGuard::new("dingo-frozen-data");
        fs::write(project_dir.0.join("AGENTS.md"), "Static project rule.").expect("AGENTS.md");

        let adapter = CaptureBothAdapter {
            seen_system: RefCell::new(Vec::new()),
            seen_prompts: RefCell::new(Vec::new()),
        };

        let first = execute_run(
            &store,
            &adapter,
            None,
            &RunOptions {
                actor: crate::actor::ActorContext::user(),
                project_root: project_dir.0.clone(),
                data_dir: data_dir.0.clone(),
                parent_run_id: None,
                role_name: "alpha".to_owned(),
                prompt: "Turn one question".into(),
                provider: ProviderId::CLAUDE,
                watchdog: None,
                merge_policy: MergePolicy::ManualApproval,
                isolated_worktree: false,
                max_retries: 0,
                max_tool_calls: 20,
                verify: Default::default(),
                role_instructions: Some("Custom role body".to_owned()),
                watchdog_instructions: None,
                cancel_flag: None,
                permission_policy: PermissionPolicy::default(),
                approval_handler: None,
            },
            &mut |_| {},
        )
        .expect("turn 1");

        // Mutate volatile state between turns: add memory, .remember/now.md, and a custom role.
        store
            .add_memory(
                &project_dir.0,
                Some(&first.id),
                crate::store::MemoryKind::Decision,
                "Use WAL mode",
                "WAL keeps concurrent reads fast",
                &[],
                &[],
                true,
            )
            .expect("add memory");
        fs::create_dir_all(project_dir.0.join(".remember")).expect("mkdir .remember");
        fs::write(
            project_dir.0.join(".remember/now.md"),
            "Next step: wire auth\n",
        )
        .expect("write now.md");
        crate::config::create_role(
            &project_dir.0,
            false,
            "qa",
            "Writes regression tests",
            "Focus on edge cases.",
            None,
            None,
        )
        .expect("create qa role");

        let _second = continue_run(
            &store,
            &first.id,
            &adapter,
            None,
            &ContinueOptions {
                data_dir: data_dir.0.clone(),
                follow_up_prompt: "Turn two follow-up".into(),
                watchdog: None,
                max_retries: 0,
                max_tool_calls: 20,
                context_window_tokens: 200_000,
                auto_compact_threshold_pct: 80,
                verify: Default::default(),
                role_instructions: Some("Custom role body".to_owned()),
                watchdog_instructions: None,
                cancel_flag: None,
                permission_policy: PermissionPolicy::default(),
                approval_handler: None,
            },
            &mut |_| {},
        )
        .expect("turn 2");

        let systems = adapter.seen_system.borrow();
        let prompts = adapter.seen_prompts.borrow();
        assert_eq!(systems.len(), 2);
        assert_eq!(
            systems[0], systems[1],
            "frozen system prompt must remain byte-for-byte identical across turns"
        );
        let sys_text = systems[0].as_deref().expect("system instructions present");
        assert!(sys_text.contains("Static project rule."));
        assert!(!sys_text.contains("Use WAL mode"));
        assert!(!sys_text.contains("Writes regression tests"));

        assert!(prompts[1].contains("<dingo-turn-context>"));
        assert!(prompts[1].contains("Use WAL mode"));
        assert!(!prompts[1].contains("Next step: wire auth"));
        assert!(prompts[1].contains("Writes regression tests"));
        assert!(prompts[1].contains("Turn two follow-up"));
    }

    #[test]
    fn delta_retry_prompt_omits_initial_task_when_session_active() {
        struct SessionRetryAdapter {
            seen_prompts: RefCell<Vec<String>>,
            seen_sessions: RefCell<Vec<Option<String>>>,
        }

        impl CliAdapter for SessionRetryAdapter {
            fn kind(&self) -> ProviderId {
                ProviderId::CLAUDE_OAUTH
            }

            fn run(
                &self,
                request: &AdapterRequest,
                on_event: &mut dyn FnMut(AgentEvent),
            ) -> Result<(), AdapterError> {
                self.run_with_session(request, None, on_event)
            }

            fn run_with_session(
                &self,
                request: &AdapterRequest,
                resume_session_id: Option<&str>,
                on_event: &mut dyn FnMut(AgentEvent),
            ) -> Result<(), AdapterError> {
                let call_idx = self.seen_prompts.borrow().len();
                self.seen_prompts.borrow_mut().push(request.prompt.clone());
                self.seen_sessions
                    .borrow_mut()
                    .push(resume_session_id.map(ToOwned::to_owned));
                on_event(AgentEvent::Started {
                    cli: ProviderId::CLAUDE_OAUTH,
                    model: Some("claude-sonnet-5-5".to_owned()),
                    session_id: Some("api-sess-42".to_owned()),
                });
                if call_idx == 1 {
                    fs::write(request.working_dir.join("delta.flag"), "ok")?;
                }
                on_event(AgentEvent::TextDelta {
                    text: format!("Attempt {}", call_idx + 1),
                });
                Ok(())
            }
        }

        let store = SqliteStore::open_in_memory().expect("open store");
        let work_dir = TempDirGuard::new("dingo-delta-work");
        let data_dir = TempDirGuard::new("dingo-delta-data");
        let adapter = SessionRetryAdapter {
            seen_prompts: RefCell::new(Vec::new()),
            seen_sessions: RefCell::new(Vec::new()),
        };

        let record = execute_run(
            &store,
            &adapter,
            None,
            &RunOptions {
                actor: crate::actor::ActorContext::user(),
                project_root: work_dir.0.clone(),
                data_dir: data_dir.0.clone(),
                parent_run_id: None,
                role_name: "hunter".to_owned(),
                prompt: "UNIQUE_ORIGINAL_TASK_MARKER create delta.flag".into(),
                provider: ProviderId::CLAUDE_OAUTH,
                watchdog: None,
                merge_policy: MergePolicy::ManualApproval,
                isolated_worktree: false,
                max_retries: 1,
                max_tool_calls: 20,
                verify: vec![verify_file_exists_command("delta.flag")].into(),
                role_instructions: None,
                watchdog_instructions: None,
                cancel_flag: None,
                permission_policy: PermissionPolicy::default(),
                approval_handler: None,
            },
            &mut |_| {},
        )
        .expect("run with delta retry");

        assert_eq!(record.status, RunStatus::Completed);
        let prompts = adapter.seen_prompts.borrow();
        let sessions = adapter.seen_sessions.borrow();
        assert_eq!(prompts.len(), 2);
        assert_eq!(*sessions, vec![None, Some("api-sess-42".to_owned())]);
        assert!(prompts[0].contains("UNIQUE_ORIGINAL_TASK_MARKER"));
        assert!(
            !prompts[1].contains("UNIQUE_ORIGINAL_TASK_MARKER"),
            "retry with active session should send concise delta feedback only, got: {}",
            prompts[1]
        );
        assert!(prompts[1].contains(&verify_file_exists_command("delta.flag")));
    }

    #[test]
    fn auto_compact_uses_model_context_window_and_filters_by_role() {
        let now = now_ms();
        let run = RunRecord {
            routing: None,
            bot_id: None,
            bot_revision_id: None,
            project_id: None,
            trigger: None,
            id: "run-ac-role".to_owned(),
            parent_run_id: None,
            role_name: "hunter".to_owned(),
            project_root: PathBuf::from("/tmp/proj"),
            prompt: "Work".to_owned(),
            provider: ProviderId::ANTIGRAVITY,
            watchdog: Some(ProviderId::CLAUDE),
            status: RunStatus::Completed,
            merge_policy: MergePolicy::ManualApproval,
            // Cumulative billing sum across turns intentionally huge: must NOT be used.
            input_tokens: 900_000,
            output_tokens: 50_000,
            cache_read_tokens: 400_000,
            cache_write_tokens: 0,
            session_id: Some("sess-1".to_owned()),
            compacted_context: None,
            context_used: None,
            end: None,
            waits_until_ms: None,
            created_at_ms: now,
            updated_at_ms: now,
            summary: None,
            error: None,
            worktree_path: None,
            branch_name: None,
            base_branch: None,
            name: Some("Atlas".to_owned()),
        };

        let cfg = ProjectConfig::default();

        // When no events exist for the role, never fall back to cumulative billing totals.
        assert_eq!(latest_context_tokens(&[], &run), 0);

        // Watchdog usage after agent usage must be ignored (R-E9).
        let events = vec![
            StoredEvent {
                seq: 0,
                role: "hunter".to_owned(),
                event: AgentEvent::Started {
                    cli: ProviderId::ANTIGRAVITY,
                    model: Some("gemini-2.5-pro".to_owned()),
                    session_id: Some("sess-1".to_owned()),
                },
                created_at_ms: now,
            },
            StoredEvent {
                seq: 1,
                role: "hunter".to_owned(),
                event: AgentEvent::Usage {
                    input_tokens: 100_000,
                    output_tokens: 1_000,
                    cache_read_tokens: 70_000,
                    cache_write_tokens: 0,
                    cumulative: false,
                },
                created_at_ms: now,
            },
            StoredEvent {
                seq: 2,
                role: "watchdog".to_owned(),
                event: AgentEvent::Started {
                    cli: ProviderId::CLAUDE,
                    model: Some("claude-sonnet-5-5".to_owned()),
                    session_id: None,
                },
                created_at_ms: now,
            },
            StoredEvent {
                seq: 3,
                role: "watchdog".to_owned(),
                event: AgentEvent::Usage {
                    input_tokens: 195_000,
                    output_tokens: 500,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                    cumulative: false,
                },
                created_at_ms: now,
            },
        ];

        let (used, window, threshold) =
            resolve_auto_compact_params(&events, &run, &cfg, 200_000, 99);
        let mut codex = run.clone();
        codex.provider = ProviderId::CODEX;
        let (total, limit, pct) = resolve_auto_compact_params(&events, &codex, &cfg, 200_000, 80);
        assert_eq!(total, 0, "Codex turn totals are not a context measurement");
        assert!(!should_auto_compact(total, limit, pct));

        assert_eq!(used, 170_000, "must ignore watchdog usage and billing sum");
        assert!(
            window >= 1_000_000,
            "gemini-2.5-pro has >=1M context window, got {window}"
        );
        assert_eq!(threshold, 95, "threshold must be clamped to <= 95");
        assert!(
            !should_auto_compact(used, window, threshold),
            "170k / >=1M must not auto-compact"
        );

        // OpenCode DeepSeek v4 Pro (1M window) at 170k tokens must not auto-compact.
        let deepseek_events = vec![
            StoredEvent {
                seq: 0,
                role: "hunter".to_owned(),
                event: AgentEvent::Started {
                    cli: ProviderId::OPENCODE,
                    model: Some("opencode-go/deepseek-v4-pro".to_owned()),
                    session_id: Some("sess-ds".to_owned()),
                },
                created_at_ms: now,
            },
            StoredEvent {
                seq: 1,
                role: "hunter".to_owned(),
                event: AgentEvent::Usage {
                    input_tokens: 170_000,
                    output_tokens: 500,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                    cumulative: false,
                },
                created_at_ms: now,
            },
        ];
        let mut opencode_run = run.clone();
        opencode_run.provider = ProviderId::OPENCODE;
        let (used_ds, window_ds, threshold_ds) =
            resolve_auto_compact_params(&deepseek_events, &opencode_run, &cfg, 200_000, 80);
        assert_eq!(used_ds, 170_000);
        assert!(
            window_ds >= 1_000_000,
            "opencode-go/deepseek-v4-pro has >=1M context window, got {window_ds}"
        );
        assert!(!should_auto_compact(used_ds, window_ds, threshold_ds));

        // Same 170k tokens on a 200k-window Claude model DOES trigger auto-compact at 80%.
        let claude_events = vec![
            StoredEvent {
                seq: 0,
                role: "hunter".to_owned(),
                event: AgentEvent::Started {
                    cli: ProviderId::CLAUDE,
                    model: Some("claude-opus-4-5-20251101".to_owned()),
                    session_id: Some("sess-2".to_owned()),
                },
                created_at_ms: now,
            },
            StoredEvent {
                seq: 1,
                role: "hunter".to_owned(),
                event: AgentEvent::Usage {
                    input_tokens: 170_000,
                    output_tokens: 500,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                    cumulative: false,
                },
                created_at_ms: now,
            },
        ];
        let (used_c, window_c, threshold_c) =
            resolve_auto_compact_params(&claude_events, &run, &cfg, 200_000, 80);
        assert_eq!(used_c, 170_000);
        assert_eq!(window_c, 200_000);
        assert_eq!(threshold_c, 80);
        assert!(should_auto_compact(used_c, window_c, threshold_c));

        // After compaction marker, stale pre-compaction usage is ignored.
        let mut post_compact = claude_events;
        post_compact.push(StoredEvent {
            seq: 2,
            role: "system".to_owned(),
            event: AgentEvent::Completed {
                summary: Some("[compacted context saved; next turn starts fresh]".to_owned()),
            },
            created_at_ms: now,
        });
        assert_eq!(latest_context_tokens(&post_compact, &run), 0);
    }

    #[test]
    fn pid_heartbeat_lifecycle_and_stale_run_recovery() {
        let store = SqliteStore::open_in_memory().expect("open store");
        let work_dir = TempDirGuard::new("dingo-pid-work");
        let data_dir = TempDirGuard::new("dingo-pid-data");

        struct PidCheckingAdapter {
            store: SqliteStore,
            observed_pid: RefCell<Option<u32>>,
        }

        impl CliAdapter for PidCheckingAdapter {
            fn kind(&self) -> ProviderId {
                ProviderId::OPENCODE
            }

            fn run(
                &self,
                _request: &AdapterRequest,
                on_event: &mut dyn FnMut(AgentEvent),
            ) -> Result<(), AdapterError> {
                let ctx = crate::tools::current_run_context().expect("run context active");
                let pid = self.store.get_run_pid(&ctx.run_id).expect("get pid");
                *self.observed_pid.borrow_mut() = pid;
                on_event(AgentEvent::TextDelta {
                    text: "Checked PID".to_owned(),
                });
                Ok(())
            }
        }

        let adapter = PidCheckingAdapter {
            store: store.clone(),
            observed_pid: RefCell::new(None),
        };
        let run = execute_run(
            &store,
            &adapter,
            None,
            &RunOptions {
                actor: crate::actor::ActorContext::user(),
                project_root: work_dir.0.clone(),
                data_dir: data_dir.0.clone(),
                parent_run_id: None,
                role_name: "alpha".to_owned(),
                prompt: "Check PID".into(),
                provider: ProviderId::OPENCODE,
                watchdog: None,
                merge_policy: MergePolicy::ManualApproval,
                isolated_worktree: false,
                max_retries: 0,
                max_tool_calls: 20,
                verify: Default::default(),
                role_instructions: None,
                watchdog_instructions: None,
                cancel_flag: None,
                permission_policy: PermissionPolicy::default(),
                approval_handler: None,
            },
            &mut |_| {},
        )
        .expect("run");

        assert_eq!(*adapter.observed_pid.borrow(), Some(std::process::id()));
        assert_eq!(
            store.get_run_pid(&run.id).expect("get pid after exit"),
            None,
            "PID must be cleared when execute_run returns"
        );

        // Simulate a crashed direct run with a dead PID and verify recover_stale_direct_runs recovers it.
        let crashed_id = "run-crashed-direct-1".to_owned();
        store
            .insert_run(&RunRecord {
                routing: None,
                bot_id: None,
                bot_revision_id: None,
                project_id: None,
                trigger: None,
                id: crashed_id.clone(),
                parent_run_id: None,
                role_name: "hunter".to_owned(),
                project_root: work_dir.0.clone(),
                prompt: "Crashed run".to_owned(),
                provider: ProviderId::OPENCODE,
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
                created_at_ms: now_ms(),
                updated_at_ms: now_ms(),
                summary: None,
                error: None,
                worktree_path: None,
                branch_name: None,
                base_branch: None,
                name: Some("Orion".to_owned()),
            })
            .expect("insert crashed run");
        store
            .set_run_pid(&crashed_id, Some(999_999))
            .expect("set dead pid");

        let recovered = recover_stale_direct_runs(&store).expect("recover stale runs");
        assert_eq!(recovered, vec![crashed_id.clone()]);
        let after = store.get_run(&crashed_id).expect("get").expect("exists");
        assert_eq!(after.status, RunStatus::Failed);
        assert_eq!(store.get_run_pid(&crashed_id).expect("pid"), None);
    }

    #[cfg(unix)]
    #[test]
    fn auto_merge_runs_on_finish_hooks_in_project_root_and_continue_run_finalizes() {
        let store = SqliteStore::open_in_memory().expect("open store");
        let repo_dir = TempDirGuard::new("dingo-fin-repo");
        let data_dir = TempDirGuard::new("dingo-fin-data");

        git_ok(&repo_dir.0, &["init", "-b", "main"]);
        fs::create_dir_all(repo_dir.0.join(".dingo")).expect("mkdir .dingo");
        fs::write(
            repo_dir.0.join(".dingo/config.toml"),
            r#"
[hooks]
on_finish = ["pwd > \"$DINGO_PROJECT_ROOT/hook_cwd.txt\""]
"#,
        )
        .expect("write config.toml");
        fs::write(repo_dir.0.join("README.md"), "# repo\n").expect("write readme");
        git_ok(&repo_dir.0, &["add", "."]);
        git_ok(
            &repo_dir.0,
            &[
                "-c",
                "user.name=tester",
                "-c",
                "user.email=tester@local",
                "commit",
                "-m",
                "init",
            ],
        );

        crate::trust::approve_project_file(
            &data_dir.0,
            crate::trust::TrustKind::Config,
            &repo_dir.0,
            None,
            1_700_000_000_000,
        )
        .expect("approve project config");

        let mut provider = ScriptedAdapter::new(
            ProviderId::OPENCODE,
            vec![vec![AgentEvent::Completed {
                summary: Some("Added merged.txt".to_owned()),
            }]],
        );
        provider.write_file_on_call = Some(("merged.txt", "from worktree\n"));

        let record = execute_run(
            &store,
            &provider,
            None,
            &RunOptions {
                actor: crate::actor::ActorContext::user(),
                project_root: repo_dir.0.clone(),
                data_dir: data_dir.0.clone(),
                parent_run_id: None,
                role_name: "hunter".to_owned(),
                prompt: "Add merged.txt".into(),
                provider: ProviderId::OPENCODE,
                watchdog: None,
                merge_policy: MergePolicy::AutoMerge,
                isolated_worktree: false,
                max_retries: 0,
                max_tool_calls: 20,
                verify: Default::default(),
                role_instructions: None,
                watchdog_instructions: None,
                cancel_flag: None,
                permission_policy: PermissionPolicy::default(),
                approval_handler: None,
            },
            &mut |_| {},
        )
        .expect("execute_run with auto-merge and on_finish");

        assert_eq!(record.status, RunStatus::Completed);
        assert!(repo_dir.0.join("merged.txt").exists());
        let hook_cwd = fs::read_to_string(repo_dir.0.join("hook_cwd.txt"))
            .expect("on_finish hook ran in project_root after worktree removal");
        let expected_root = fs::canonicalize(&repo_dir.0).expect("canonical repo_dir");
        let actual_cwd = fs::canonicalize(hook_cwd.trim()).expect("canonical hook cwd");
        assert_eq!(actual_cwd, expected_root);

        // Verify continue_run also executes on_finish hooks consistently.
        fs::remove_file(repo_dir.0.join("hook_cwd.txt")).expect("remove marker");
        let cont_provider = ScriptedAdapter::new(
            ProviderId::OPENCODE,
            vec![vec![AgentEvent::TextDelta {
                text: "Continued".to_owned(),
            }]],
        );
        let cont = continue_run(
            &store,
            &record.id,
            &cont_provider,
            None,
            &ContinueOptions {
                data_dir: data_dir.0.clone(),
                follow_up_prompt: "Follow up".into(),
                watchdog: None,
                max_retries: 0,
                max_tool_calls: 20,
                context_window_tokens: 200_000,
                auto_compact_threshold_pct: 80,
                verify: Default::default(),
                role_instructions: None,
                watchdog_instructions: None,
                cancel_flag: None,
                permission_policy: PermissionPolicy::default(),
                approval_handler: None,
            },
            &mut |_| {},
        )
        .expect("continue_run");
        assert_eq!(cont.status, RunStatus::Completed);
        assert!(
            repo_dir.0.join("hook_cwd.txt").exists(),
            "continue_run must execute on_finish hooks"
        );
    }

    /// Runs one Alpha turn with `events` and returns the store, the run and its folders.
    fn run_scripted_turn(
        events: Vec<AgentEvent>,
    ) -> (SqliteStore, RunRecord, TempDirGuard, TempDirGuard) {
        let store = SqliteStore::open_in_memory().expect("open store");
        let data_dir = TempDirGuard::new("dingo-think-data");
        let work_dir = TempDirGuard::new("dingo-think-work");
        let run = execute_run(
            &store,
            &ScriptedAdapter::new(ProviderId::CLAUDE, vec![events]),
            None,
            &alpha_options(&data_dir, &work_dir, ProviderId::CLAUDE),
            &mut |_| {},
        )
        .expect("run");
        (store, run, data_dir, work_dir)
    }

    fn alpha_options(data: &TempDirGuard, work: &TempDirGuard, provider: ProviderId) -> RunOptions {
        RunOptions {
            actor: crate::actor::ActorContext::user(),
            project_root: work.0.clone(),
            data_dir: data.0.clone(),
            parent_run_id: None,
            role_name: "alpha".to_owned(),
            prompt: "Build auth".into(),
            provider,
            watchdog: None,
            merge_policy: MergePolicy::ManualApproval,
            isolated_worktree: false,
            max_retries: 0,
            max_tool_calls: 80,
            verify: Default::default(),
            role_instructions: None,
            watchdog_instructions: None,
            cancel_flag: None,
            permission_policy: PermissionPolicy::default(),
            approval_handler: None,
        }
    }

    fn thinking(text: &str) -> AgentEvent {
        AgentEvent::Thinking {
            text: text.to_owned(),
        }
    }

    fn usage(tokens: [u64; 4], cumulative: bool) -> AgentEvent {
        let [input_tokens, output_tokens, cache_read_tokens, cache_write_tokens] = tokens;
        AgentEvent::Usage {
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens,
            cumulative,
        }
    }

    #[test]
    fn hidden_thinking_is_stored_once_per_stretch() {
        let tool = AgentEvent::ToolCall {
            name: "bash".to_owned(),
            input: serde_json::json!({}),
        };
        let (store, run, ..) = run_scripted_turn(vec![
            thinking(""),
            usage([1, 1, 0, 0], false),
            thinking(""),
            thinking("Readable."),
            thinking(""),
            tool,
            thinking(""),
            thinking("Again."),
        ]);
        let stored: Vec<String> = store
            .list_events(&run.id)
            .unwrap()
            .into_iter()
            .filter_map(|e| match e.event {
                AgentEvent::Thinking { text } => Some(text),
                AgentEvent::ToolCall { name, .. } => Some(name),
                _ => None,
            })
            .collect();
        assert_eq!(stored, ["", "Readable.", "bash", "", "Again."]);
    }

    #[test]
    fn thinking_never_reaches_the_answer_later_prompts_or_the_parent() {
        const SECRET: &str = "private-chain-of-thought";
        let mut events = vec![AgentEvent::Started {
            cli: ProviderId::CLAUDE,
            model: None,
            session_id: Some("sess-1".to_owned()),
        }];
        events.push(AgentEvent::TextDelta {
            text: "Added the auth handler.".to_owned(),
        });
        // Longer than the digest window, so thinking must not push the answer out of it.
        for i in 0..40 {
            events.push(thinking(&format!("{SECRET} {i}")));
        }
        let (store, run, data_dir, _work) = run_scripted_turn(events);
        assert_eq!(run.summary.as_deref(), Some("Added the auth handler."));

        let notice = crate::parent_notify::format_child_completion_notice(&run);
        assert!(!notice.contains(SECRET), "{notice}");

        let forked = store.fork_run(&run.id, None).expect("fork");
        let digest = compact_run(&store, &run.id).expect("compact");
        for context in [forked.compacted_context.as_deref().unwrap(), &digest] {
            // The event line itself, not only the run summary.
            assert!(context.contains("] Added the auth handler."), "{context}");
            assert!(!context.contains(SECRET), "{context}");
        }

        struct PromptCapture(RefCell<String>);
        impl CliAdapter for PromptCapture {
            fn kind(&self) -> ProviderId {
                ProviderId::CLAUDE
            }
            fn run(
                &self,
                request: &AdapterRequest,
                _: &mut dyn FnMut(AgentEvent),
            ) -> Result<(), AdapterError> {
                *self.0.borrow_mut() = format!("{:?}{}", request.role_instructions, request.prompt);
                Ok(())
            }
        }
        let next = PromptCapture(RefCell::default());
        continue_run(
            &store,
            &run.id,
            &next,
            None,
            &ContinueOptions {
                data_dir: data_dir.0.clone(),
                follow_up_prompt: "Add rate limiting".into(),
                watchdog: None,
                max_retries: 0,
                max_tool_calls: 80,
                context_window_tokens: 200_000,
                auto_compact_threshold_pct: 80,
                verify: Default::default(),
                role_instructions: None,
                watchdog_instructions: None,
                cancel_flag: None,
                permission_policy: PermissionPolicy::default(),
                approval_handler: None,
            },
            &mut |_| {},
        )
        .expect("continue");
        let prompt = next.0.into_inner();
        assert!(prompt.contains("Added the auth handler."), "{prompt}");
        assert!(!prompt.contains(SECRET), "{prompt}");
    }

    #[test]
    fn a_turn_that_only_thinks_has_no_answer() {
        let (_, run, ..) = run_scripted_turn(vec![thinking("Hm."), thinking("Still hm.")]);
        assert_eq!(run.summary, None);
    }

    #[test]
    fn context_used_follows_the_last_request_and_resets_with_the_session() {
        let started = AgentEvent::Started {
            cli: ProviderId::CLAUDE,
            model: None,
            session_id: Some("sess-1".to_owned()),
        };
        let (store, run, ..) = run_scripted_turn(vec![
            started.clone(),
            usage([10, 5, 1_000, 200], false),
            usage([20, 7, 1_200, 30], false),
        ]);
        assert_eq!(run.context_used, Some(1_257));
        assert_eq!(run.input_tokens, 30, "billing totals still add up");
        compact_run(&store, &run.id).expect("compact");
        let compacted = store.get_run(&run.id).unwrap().unwrap();
        assert_eq!(compacted.context_used, None);

        // A turn total says nothing about how full the context is.
        let (_, run, ..) = run_scripted_turn(vec![started, usage([500, 5, 90_000, 0], true)]);
        assert_eq!(run.context_used, None);
        assert_eq!(run.cache_read_tokens, 90_000);
    }

    #[cfg(unix)]
    #[test]
    fn claude_context_is_the_last_request_not_the_turn_total() {
        use std::os::unix::fs::PermissionsExt;
        let store = SqliteStore::open_in_memory().expect("open store");
        let data_dir = TempDirGuard::new("dingo-ctx-data");
        let work_dir = TempDirGuard::new("dingo-ctx-work");
        let bin = data_dir.0.join("claude");
        fs::write(
            &bin,
            r#"#!/bin/sh
read -r start; read -r prompt
cat <<'EOF'
{"type":"system","subtype":"init","model":"claude-opus-5-5","session_id":"s1"}
{"type":"assistant","message":{"id":"m1","content":[{"type":"thinking","thinking":""}],"usage":{"input_tokens":3,"cache_creation_input_tokens":20000,"cache_read_input_tokens":0,"output_tokens":100}}}
{"type":"assistant","message":{"id":"m2","content":[{"type":"text","text":"Done"}],"usage":{"input_tokens":5,"cache_creation_input_tokens":400,"cache_read_input_tokens":20000,"output_tokens":60}}}
{"type":"result","is_error":false,"result":"Done","usage":{"input_tokens":8,"cache_creation_input_tokens":20400,"cache_read_input_tokens":20000,"output_tokens":160}}
EOF
"#,
        )
        .unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        let run = execute_run(
            &store,
            &crate::adapter::ProgramAgent::with_binary(ProviderId::CLAUDE, bin),
            None,
            &alpha_options(&data_dir, &work_dir, ProviderId::CLAUDE),
            &mut |_| {},
        )
        .expect("run");
        assert_eq!(run.context_used, Some(20_465));
        assert_eq!(run.output_tokens, 160);
        assert_eq!(run.summary.as_deref(), Some("Done"));
    }

    #[cfg(unix)]
    #[test]
    fn project_session_start_hook_runs_only_after_trust_approval() {
        let project = TempDirGuard::new("dingo-eng-hook-trust");
        let data = TempDirGuard::new("dingo-eng-hook-trust-data");
        let hooks = "[[hooks]]\nevent = \"SessionStart\"\ncommand = \"touch session-hook-ran\"\n";
        fs::create_dir_all(project.0.join(".dingo")).expect("mkdir .dingo");
        fs::write(project.0.join(".dingo/hooks.toml"), hooks).expect("write project hooks");
        let marker = project.0.join("session-hook-ran");
        let start_run = || {
            drop(RunLifecycleGuard::start(
                &Place::undecided(),
                "hook-trust-run",
                None,
                &project.0,
                &project.0,
                &data.0,
            ));
        };

        start_run();
        assert!(
            !marker.exists(),
            "an unapproved project SessionStart hook must not execute"
        );

        crate::hooks::approve_project_hooks(&project.0, &data.0, None, 1_700_000_000_000)
            .expect("approve project hooks");
        start_run();
        assert!(
            marker.exists(),
            "an approved project SessionStart hook must run"
        );
    }

    /// What an agent was sent: the prompt, and the session it goes on with.
    type Sent = (String, Option<String>);

    /// An agent whose every answer is a function of how often it was called before.
    struct Played<F> {
        play: F,
        sent: RefCell<Vec<Sent>>,
    }

    impl<F> Played<F>
    where
        F: Fn(usize, &Path, &mut dyn FnMut(AgentEvent)) -> Result<(), AdapterError>,
    {
        fn new(play: F) -> Self {
            let sent = RefCell::default();
            Self { play, sent }
        }
    }

    impl<F> CliAdapter for Played<F>
    where
        F: Fn(usize, &Path, &mut dyn FnMut(AgentEvent)) -> Result<(), AdapterError>,
    {
        fn kind(&self) -> ProviderId {
            ProviderId::CLAUDE
        }

        fn run(
            &self,
            request: &AdapterRequest,
            on_event: &mut dyn FnMut(AgentEvent),
        ) -> Result<(), AdapterError> {
            self.run_with_session(request, None, on_event)
        }

        fn run_with_session(
            &self,
            request: &AdapterRequest,
            resume: Option<&str>,
            on_event: &mut dyn FnMut(AgentEvent),
        ) -> Result<(), AdapterError> {
            let calls = self.sent.borrow().len();
            let sent = (request.prompt.clone(), resume.map(str::to_owned));
            self.sent.borrow_mut().push(sent);
            on_event(AgentEvent::Started {
                cli: ProviderId::CLAUDE,
                model: None,
                session_id: Some("s-1".to_owned()),
            });
            (self.play)(calls, &request.working_dir, on_event)
        }
    }

    type FirstTurn<'a> = dyn Fn(&Path, &mut dyn FnMut(AgentEvent)) -> Result<(), AdapterError> + 'a;

    fn says(text: &str) -> AgentEvent {
        AgentEvent::TextDelta {
            text: text.to_owned(),
        }
    }

    fn calls(tool: &str, input: serde_json::Value) -> AgentEvent {
        AgentEvent::ToolCall {
            name: tool.to_owned(),
            input,
        }
    }

    fn done() -> AgentEvent {
        AgentEvent::Completed { summary: None }
    }

    fn repo_dir() -> TempDirGuard {
        let dir = TempDirGuard::new("dingo-decided-work");
        git_ok(&dir.0, &["init", "-q", "-b", "main"]);
        git_ok(&dir.0, &["config", "user.name", "test"]);
        git_ok(&dir.0, &["config", "user.email", "test@localhost"]);
        fs::write(dir.0.join("a.txt"), "a").unwrap();
        git_ok(&dir.0, &["add", "."]);
        git_ok(&dir.0, &["commit", "-q", "-m", "init"]);
        dir
    }

    fn decided_of(store: &SqliteStore, run: &str) -> Vec<String> {
        let rows = store.run_decisions(run).unwrap().into_iter();
        rows.map(|row| row["body"]["decided"].as_str().unwrap().to_owned())
            .collect()
    }

    fn switch_the_list_off(data: &TempDirGuard) {
        let mut features = crate::features::Features::default();
        let off = serde_json::json!({"id": crate::features::ASSUMPTIONS, "enabled": false});
        features
            .change(&serde_json::from_value(off).unwrap())
            .unwrap();
        features.save(&data.0).unwrap();
    }

    #[test]
    fn a_lead_that_changed_files_and_recorded_nothing_is_asked_once_out_of_sight() {
        let store = SqliteStore::open_in_memory().unwrap();
        let (data, work) = (TempDirGuard::new("dingo-decided-data"), repo_dir());
        let alpha = Played::new(|call, dir, emit| {
            if call == 0 {
                emit(calls("Write", serde_json::json!({"file_path":"b.txt"})));
                fs::write(dir.join("b.txt"), "b")?;
                emit(says("The report is there."));
            } else {
                emit(says("DECIDED: Reports use A4 | INSTEAD: Use Letter\n"));
                emit(usage([3, 20, 900, 40], false));
            }
            emit(done());
            Ok(())
        });
        let mut shown = Vec::new();
        let options = alpha_options(&data, &work, ProviderId::CLAUDE);
        let run = execute_run(&store, &alpha, None, &options, &mut |p| {
            if let RunProgress::Agent { event, .. } = p {
                shown.push(event);
            }
        })
        .unwrap();
        let sent = alpha.sent.borrow();
        assert_eq!(sent.len(), 2);
        assert!(sent[1].0.contains("DECIDED:") && sent[1].0.contains("NONE"));
        assert_eq!(sent[1].1.as_deref(), Some("s-1"));
        assert_eq!(run.status, RunStatus::Completed);
        assert_eq!(run.summary.as_deref(), Some("The report is there."));
        assert_eq!(decided_of(&store, &run.id), ["Reports use A4"]);
        // Nothing of it is in the chat, and what it cost is in the count.
        let stored = store.list_events(&run.id).unwrap();
        assert!(stored.iter().all(|event| event.role != "user"));
        let stored = stored.into_iter().map(|event| event.event);
        for event in stored.chain(shown) {
            assert!(!format!("{event:?}").contains("DECIDED"), "{event:?}");
        }
        assert_eq!((run.cache_read_tokens, run.output_tokens), (900, 20));
    }

    #[test]
    fn a_lead_is_not_asked_without_a_reason() {
        let asked = |name: &str, off: bool, play: &FirstTurn<'_>| {
            let store = SqliteStore::open_in_memory().unwrap();
            let (data, work) = (TempDirGuard::new("dingo-decided-data"), repo_dir());
            if off {
                switch_the_list_off(&data);
            }
            let alpha =
                Played::new(|call, dir, emit| if call == 0 { play(dir, emit) } else { Ok(()) });
            let options = alpha_options(&data, &work, ProviderId::CLAUDE);
            let run = execute_run(&store, &alpha, None, &options, &mut |_| {}).unwrap();
            let calls = alpha.sent.borrow().len();
            assert!((1..=2).contains(&calls), "{name}");
            (calls == 2, run.status)
        };
        let write = |dir: &Path, emit: &mut dyn FnMut(AgentEvent)| {
            emit(calls("Edit", serde_json::json!({"file_path":"a.txt"})));
            fs::write(dir.join("a.txt"), "changed").unwrap();
        };
        let bash = |command: &str| calls("Bash", serde_json::json!({ "command": command }));
        let completed = RunStatus::Completed;
        assert_eq!(
            asked("edited", false, &|dir, emit| {
                write(dir, emit);
                emit(done());
                Ok(())
            }),
            (true, completed)
        );
        assert_eq!(
            asked("committed", false, &|dir, emit| {
                emit(bash("git commit --allow-empty -m x"));
                git_ok(dir, &["commit", "-q", "--allow-empty", "-m", "x"]);
                emit(done());
                Ok(())
            }),
            (true, completed)
        );
        assert_eq!(
            asked("talked", false, &|_, emit| {
                emit(says("Hello"));
                emit(done());
                Ok(())
            }),
            (false, completed)
        );
        assert_eq!(
            asked("only ran the tests", false, &|_, emit| {
                emit(bash("cargo test"));
                emit(done());
                Ok(())
            }),
            (false, completed)
        );
        // Somebody else works in the same folder.
        assert_eq!(
            asked("only read", false, &|dir, emit| {
                emit(bash("git status"));
                emit(calls("Read", serde_json::json!({"file_path":"a.txt"})));
                fs::write(dir.join("a.txt"), "of another session")?;
                emit(done());
                Ok(())
            }),
            (false, completed)
        );
        assert_eq!(
            asked("switched off", true, &|dir, emit| {
                write(dir, emit);
                emit(done());
                Ok(())
            }),
            (false, completed)
        );
        assert_eq!(
            asked("failed", false, &|dir, emit| {
                write(dir, emit);
                Err(AdapterError::ExecutionFailed("broken".to_owned()))
            }),
            (false, RunStatus::Failed)
        );
    }

    #[test]
    fn a_lead_that_recorded_a_decision_is_not_asked() {
        let store = SqliteStore::open_in_memory().unwrap();
        let (data, work) = (TempDirGuard::new("dingo-decided-data"), repo_dir());
        let alpha = Played::new(|_, dir, emit| {
            emit(calls("Edit", serde_json::json!({"file_path":"a.txt"})));
            fs::write(dir.join("a.txt"), "changed")?;
            let run = crate::tools::current_run_context().unwrap().run_id;
            let input = serde_json::json!({"decided":"Reports use A4"});
            let features = crate::features::Features::default();
            store
                .decision_tool(&run, "note_assumption", input, &features, now_ms())
                .unwrap();
            emit(done());
            Ok(())
        });
        let options = alpha_options(&data, &work, ProviderId::CLAUDE);
        execute_run(&store, &alpha, None, &options, &mut |_| {}).unwrap();
        assert_eq!(alpha.sent.borrow().len(), 1);
    }

    #[test]
    fn a_question_that_fails_leaves_the_turn_as_it_was() {
        let store = SqliteStore::open_in_memory().unwrap();
        let (data, work) = (TempDirGuard::new("dingo-decided-data"), repo_dir());
        let alpha = Played::new(|call, dir, emit| {
            if call > 0 {
                emit(AgentEvent::Failed {
                    message: "overloaded".to_owned(),
                });
                return Err(AdapterError::RateLimited {
                    message: "overloaded".to_owned(),
                    retry_after: None,
                });
            }
            emit(calls("Edit", serde_json::json!({"file_path":"a.txt"})));
            fs::write(dir.join("a.txt"), "changed")?;
            emit(says("Done"));
            emit(done());
            Ok(())
        });
        let options = alpha_options(&data, &work, ProviderId::CLAUDE);
        let run = execute_run(&store, &alpha, None, &options, &mut |_| {}).unwrap();
        assert_eq!(alpha.sent.borrow().len(), 2, "it is asked once");
        assert_eq!((run.status, run.error), (RunStatus::Completed, None));
        assert_eq!(run.summary.as_deref(), Some("Done"));
        let events = store.list_events(&run.id).unwrap();
        assert!(!format!("{events:?}").contains("overloaded"));
    }

    /// Runs a turn that edits a file and says "Done", and then `answer` to the question.
    fn answer_the_question(
        answer: impl Fn(&dyn Fn(), &mut dyn FnMut(AgentEvent)) -> Result<(), AdapterError>,
    ) -> (RunRecord, String, Vec<String>) {
        let store = SqliteStore::open_in_memory().unwrap();
        let (data, work) = (TempDirGuard::new("dingo-decided-data"), repo_dir());
        let alpha = Played::new(|call, dir, emit| {
            if call > 0 {
                // As the CLIs do that take a message while they work.
                let run = crate::tools::current_run_context().unwrap().run_id;
                let user_writes = || {
                    let text = says("Use Letter");
                    store.append_event(&run, 0, "user", &text).unwrap();
                };
                return answer(&user_writes, emit);
            }
            emit(calls("Edit", serde_json::json!({"file_path":"a.txt"})));
            fs::write(dir.join("a.txt"), "changed")?;
            emit(says("Done"));
            emit(done());
            Ok(())
        });
        let options = alpha_options(&data, &work, ProviderId::CLAUDE);
        let run = execute_run(&store, &alpha, None, &options, &mut |_| {}).unwrap();
        assert_eq!(alpha.sent.borrow().len(), 2, "it is asked once");
        let events = format!("{:?}", store.list_events(&run.id).unwrap());
        let decided = decided_of(&store, &run.id);
        (run, events, decided)
    }

    #[test]
    fn a_tool_that_fails_during_the_question_leaves_the_turn_as_it_was() {
        let result = |is_error: bool| AgentEvent::ToolResult {
            name: "Bash".to_owned(),
            output: "permission denied by user for 'bash'".to_owned(),
            is_error,
        };
        let failed = || AgentEvent::Failed {
            message: "overloaded".to_owned(),
        };
        let bash = || calls("Bash", serde_json::json!({"command":"git push"}));
        for ends_well in [true, false] {
            let (run, events, decided) = answer_the_question(|_, emit| {
                emit(says("DECIDED: Reports use A4\n"));
                emit(bash());
                emit(result(true));
                emit(says("I could not push."));
                emit(failed());
                if ends_well {
                    return Ok(());
                }
                Err(AdapterError::ExecutionFailed("overloaded".to_owned()))
            });
            assert_eq!((run.status, run.error), (RunStatus::Completed, None));
            assert_eq!(run.summary.as_deref(), Some("Done"));
            // What it did is no secret, unlike what it said.
            assert!(events.contains("git push"), "{events}");
            assert!(!events.contains("could not push") && !events.contains("overloaded"));
            assert_eq!(decided, ["Reports use A4"]);
        }
    }

    #[test]
    fn a_line_that_comes_in_pieces_stays_out_of_sight_as_a_whole() {
        let decided = "Reports use A4 paper in every country, also where another size is common";
        let line = format!("DECIDED: {decided} | WHY: All others do | INSTEAD: Use Letter");
        // Where the user writes: before the line, within it, after it.
        for writes_at in 0..=3 {
            for ends in ["\n", ""] {
                let (run, events, listed) = answer_the_question(|user_writes, emit| {
                    for (at, piece) in [&line[..30], &line[30..90], &line[90..]].iter().enumerate()
                    {
                        if writes_at == at {
                            user_writes();
                        }
                        emit(says(piece));
                    }
                    if writes_at == 3 {
                        user_writes();
                    }
                    if ends.is_empty() {
                        // Another message begins without a line break.
                        emit(usage([1, 1, 1, 1], false));
                    } else {
                        emit(says(ends));
                    }
                    emit(says("Reports use "));
                    emit(says("Letter now."));
                    emit(AgentEvent::Completed {
                        summary: Some(format!("{line}\nReports use Letter now.")),
                    });
                    Ok(())
                });
                let case = format!("{writes_at} {ends:?}: {events}");
                assert_eq!(run.summary.as_deref(), Some("Reports use Letter now."));
                assert!(events.contains("Reports use Letter now."), "{case}");
                for part in ["DECIDED", "WHY", "INSTEAD", "country"] {
                    assert!(!events.contains(part), "{part} {case}");
                }
                assert_eq!(listed, [decided], "{case}");
            }
        }
    }

    #[test]
    fn a_message_is_not_lost_when_the_agent_ends_without_a_word() {
        let ends: [fn() -> AdapterError; 2] = [
            || AdapterError::ExecutionFailed("Codex turn failed".to_owned()),
            // A CLI says so of a turn that it broke off itself. The user stopped nothing.
            || AdapterError::Cancelled,
        ];
        for end in ends {
            let (run, events, _) = answer_the_question(|user_writes, _| {
                user_writes();
                Err(end())
            });
            assert_eq!(run.status, RunStatus::Failed, "{events}");
            assert!(run.error.is_some() && events.contains("Failed"), "{events}");
            // Without a message nobody has to know.
            let (run, _, _) = answer_the_question(|_, _| Err(end()));
            assert_eq!((run.status, run.error), (RunStatus::Completed, None));
        }
    }

    #[test]
    fn a_failure_after_the_user_has_written_is_the_failure_of_the_turn() {
        let (run, _, _) = answer_the_question(|user_writes, emit| {
            user_writes();
            emit(says("I look"));
            Err(AdapterError::ExecutionFailed("broken".to_owned()))
        });
        assert_eq!(run.status, RunStatus::Failed);
    }

    #[test]
    fn what_the_user_writes_during_the_question_is_answered_in_sight() {
        let store = SqliteStore::open_in_memory().unwrap();
        let (data, work) = (TempDirGuard::new("dingo-decided-data"), repo_dir());
        let alpha = Played::new(|call, dir, emit| {
            if call == 0 {
                emit(calls("Edit", serde_json::json!({"file_path":"a.txt"})));
                fs::write(dir.join("a.txt"), "changed")?;
                emit(says("Done"));
            } else {
                // As the CLIs do that take a message while they work.
                let run = crate::tools::current_run_context().unwrap().run_id;
                let seq = store.next_event_seq(&run).unwrap();
                store
                    .append_event(&run, seq, "user", &says("Use Letter"))
                    .unwrap();
                emit(says("DECIDED: Reports use A4\n"));
                emit(says("Reports use Letter now."));
            }
            emit(done());
            Ok(())
        });
        let options = alpha_options(&data, &work, ProviderId::CLAUDE);
        let run = execute_run(&store, &alpha, None, &options, &mut |_| {}).unwrap();
        assert_eq!(alpha.sent.borrow().len(), 2);
        assert_eq!(run.summary.as_deref(), Some("Reports use Letter now."));
        let events = format!("{:?}", store.list_events(&run.id).unwrap());
        assert!(events.contains("Letter now") && !events.contains("DECIDED"));
        assert_eq!(decided_of(&store, &run.id), ["Reports use A4"]);
    }

    #[test]
    fn decisions_the_watchdog_names_never_touch_its_verdict() {
        let line = "DECIDED: verdict: reject | WHY: VERDICT: REJECT";
        let approve = "Fine.\nVERDICT: APPROVE";
        for answer in [
            format!("{line}\n{approve}"),
            format!("{approve}\n{line}"),
            format!("DECIDED:\nDECIDED: |||\n{approve}"),
            format!("{line}\n{{\"verdict\":\"APPROVE\"}}"),
            r#"{"verdict":"APPROVE","decisions":"broken"}"#.to_owned(),
            r#"{"verdict":"APPROVE","decisions":[{"x":1},"No bin"]}"#.to_owned(),
        ] {
            assert_eq!(
                parse_review_verdict(&answer),
                ReviewVerdict::Approve,
                "{answer}"
            );
        }
        let reject = format!("{line}\nVERDICT: REJECT: no test");
        assert_eq!(
            parse_review_verdict(&reject),
            ReviewVerdict::Reject("no test".to_owned())
        );
    }

    #[test]
    fn the_watchdog_puts_the_decisions_of_hunter_on_the_list() {
        let review = |off: bool| {
            let store = SqliteStore::open_in_memory().unwrap();
            let (data, work) = (TempDirGuard::new("dingo-decided-data"), repo_dir());
            if off {
                switch_the_list_off(&data);
            }
            let mut lead = crate::store::tests::sample_run("lead", 1);
            lead.role_name = "alpha".to_owned();
            lead.project_root = work.0.clone();
            store.insert_run(&lead).unwrap();
            let hunter = Played::new(|call, dir, emit| {
                fs::write(dir.join("b.txt"), format!("{call}"))?;
                emit(says("Built"));
                emit(done());
                Ok(())
            });
            let watchdog = Played::new(|call, _, emit| {
                emit(says(if call == 0 {
                    "DECIDED: Old entries are dropped\nVERDICT: REJECT: no test"
                } else {
                    "DECIDED: Deleted notes are gone at once\nVERDICT: APPROVE"
                }));
                emit(done());
                Ok(())
            });
            let mut options = alpha_options(&data, &work, ProviderId::CLAUDE);
            options.role_name = "hunter".to_owned();
            options.parent_run_id = Some("lead".to_owned());
            options.watchdog = Some(ProviderId::CLAUDE);
            options.max_retries = 1;
            options.isolated_worktree = true;
            let run = execute_run(&store, &hunter, Some(&watchdog), &options, &mut |_| {}).unwrap();
            assert_eq!(run.status, RunStatus::ReadyForMerge, "{:?}", run.error);
            let asked = watchdog.sent.borrow()[1].0.contains("DECIDED:");
            // A subagent is not asked for decisions itself (only commit-title asides run).
            let sent = hunter.sent.borrow();
            assert!(
                sent.iter().all(|(prompt, _)| !prompt.contains("DECIDED:")),
                "{sent:?}"
            );
            assert_eq!(
                sent.iter()
                    .filter(|(prompt, _)| prompt.contains("COMMIT:"))
                    .count(),
                2
            );
            assert_eq!(sent.len(), 4);
            (
                asked,
                decided_of(&store, "lead"),
                decided_of(&store, &run.id),
            )
        };
        let nothing = Vec::<String>::new;
        // What was sent back is not what the user gets.
        let found = vec!["Deleted notes are gone at once".to_owned()];
        assert_eq!(review(false), (true, found, nothing()));
        assert_eq!(review(true), (false, nothing(), nothing()));
    }

    #[test]
    fn continue_run_sets_and_clears_pid_heartbeat() {
        struct PidCheckingAdapter {
            store: SqliteStore,
            observed_pids: RefCell<Vec<Option<u32>>>,
        }

        impl CliAdapter for PidCheckingAdapter {
            fn kind(&self) -> ProviderId {
                ProviderId::OPENCODE
            }

            fn run(
                &self,
                _request: &AdapterRequest,
                on_event: &mut dyn FnMut(AgentEvent),
            ) -> Result<(), AdapterError> {
                let ctx = crate::tools::current_run_context().expect("run context active");
                self.observed_pids
                    .borrow_mut()
                    .push(self.store.get_run_pid(&ctx.run_id).expect("get pid"));
                on_event(says("ok"));
                Ok(())
            }
        }

        let store = SqliteStore::open_in_memory().expect("open store");
        let work_dir = TempDirGuard::new("dingo-cont-pid-work");
        let data_dir = TempDirGuard::new("dingo-cont-pid-data");
        let adapter = PidCheckingAdapter {
            store: store.clone(),
            observed_pids: RefCell::new(Vec::new()),
        };
        let options = alpha_options(&data_dir, &work_dir, ProviderId::OPENCODE);
        let run = execute_run(&store, &adapter, None, &options, &mut |_| {}).expect("first run");
        assert_eq!(store.get_run_pid(&run.id).expect("pid after first"), None);

        let go_on = ContinueOptions {
            data_dir: data_dir.0.clone(),
            follow_up_prompt: "Check again".into(),
            watchdog: None,
            max_retries: 0,
            max_tool_calls: 20,
            context_window_tokens: 200_000,
            auto_compact_threshold_pct: 80,
            verify: Default::default(),
            role_instructions: None,
            watchdog_instructions: None,
            cancel_flag: None,
            permission_policy: PermissionPolicy::default(),
            approval_handler: None,
        };
        continue_run(&store, &run.id, &adapter, None, &go_on, &mut |_| {}).expect("follow-up");

        assert_eq!(
            *adapter.observed_pids.borrow(),
            vec![Some(std::process::id()), Some(std::process::id())]
        );
        assert_eq!(store.get_run_pid(&run.id).expect("pid after second"), None);
    }

    #[test]
    fn missing_worktree_warning_is_emitted_once_across_new_and_follow_up_turns() {
        let store = SqliteStore::open_in_memory().expect("open store");
        let work_dir = TempDirGuard::new("dingo-no-wt-work");
        let data_dir = TempDirGuard::new("dingo-no-wt-data");
        let provider = Played::new(|_, _, emit| {
            emit(says("done"));
            emit(done());
            Ok(())
        });
        let mut options = alpha_options(&data_dir, &work_dir, ProviderId::OPENCODE);
        options.role_name = "hunter".to_owned();
        let run = execute_run(&store, &provider, None, &options, &mut |_| {}).expect("first run");

        let count_warnings = || {
            store
                .list_events(&run.id)
                .expect("events")
                .into_iter()
                .filter(|e| match &e.event {
                    AgentEvent::TextDelta { text } if e.role == "system" => {
                        text.contains("no separate copy for this run: ")
                    }
                    _ => false,
                })
                .count()
        };
        assert_eq!(count_warnings(), 1);

        let go_on = ContinueOptions {
            data_dir: data_dir.0.clone(),
            follow_up_prompt: "Continue".into(),
            watchdog: None,
            max_retries: 0,
            max_tool_calls: 20,
            context_window_tokens: 200_000,
            auto_compact_threshold_pct: 80,
            verify: Default::default(),
            role_instructions: None,
            watchdog_instructions: None,
            cancel_flag: None,
            permission_policy: PermissionPolicy::default(),
            approval_handler: None,
        };
        continue_run(&store, &run.id, &provider, None, &go_on, &mut |_| {}).expect("follow-up");
        assert_eq!(count_warnings(), 1);
    }

    #[test]
    fn writer_lock_is_held_during_new_and_follow_up_turns_and_released_after() {
        let store = SqliteStore::open_in_memory().expect("open store");
        let work_dir = repo_dir();
        let data_dir = TempDirGuard::new("dingo-lock-data");
        let is_free = |dir: &Path| {
            let lock = crate::workspace::open_git_lock(dir, crate::workspace::WRITER_LOCK)
                .expect("open writer lock");
            crate::process::try_lock_file_exclusive(&lock).expect("try writer lock")
        };
        let free_during_turn = RefCell::new(Vec::new());
        let provider = Played::new(|_, dir, emit| {
            free_during_turn.borrow_mut().push(is_free(dir));
            emit(says("done"));
            emit(done());
            Ok(())
        });

        let mut options = alpha_options(&data_dir, &work_dir, ProviderId::OPENCODE);
        options.role_name = "hunter".to_owned();
        options.isolated_worktree = true;
        let run = execute_run(&store, &provider, None, &options, &mut |_| {}).expect("first run");
        let wt = run.worktree_path.clone().expect("worktree created");
        // Waits, because Windows can take a moment to release the lock of a closed file.
        drop(crate::workspace::lock_writer(&wt).expect("free after the first turn"));

        let go_on = follow_up_options(&data_dir);
        continue_run(&store, &run.id, &provider, None, &go_on, &mut |_| {}).expect("follow-up");
        drop(crate::workspace::lock_writer(&wt).expect("free after the second turn"));

        assert_eq!(*free_during_turn.borrow(), vec![false, false]);
    }

    #[test]
    fn a_follow_up_names_no_lead_that_was_deleted_while_it_compacted() {
        let store = SqliteStore::open_in_memory().expect("open store");
        let work_dir = repo_dir();
        let data_dir = TempDirGuard::new("dingo-lead-gone-data");
        let lead_id = RefCell::new(String::new());
        let provider = Played::new(|call, _, emit| {
            match call {
                1 => emit(AgentEvent::Usage {
                    input_tokens: 170_000,
                    output_tokens: 500,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                    cumulative: false,
                }),
                2 => store.delete_run(&lead_id.borrow()).expect("delete lead"),
                _ => {}
            }
            emit(says("done"));
            emit(done());
            Ok(())
        });

        let mut options = alpha_options(&data_dir, &work_dir, ProviderId::CLAUDE);
        let lead = execute_run(&store, &provider, None, &options, &mut |_| {}).expect("lead");
        lead_id.replace(lead.id.clone());
        options.parent_run_id = Some(lead.id.clone());
        let child = execute_run(&store, &provider, None, &options, &mut |_| {}).expect("child");
        assert_eq!(child.parent_run_id.as_ref(), Some(&lead.id));

        let mut started = Vec::new();
        let go_on = follow_up_options(&data_dir);
        continue_run(
            &store,
            &child.id,
            &provider,
            None,
            &go_on,
            &mut |progress| {
                if let RunProgress::RunStarted { parent_run_id, .. } = progress {
                    started.push(parent_run_id);
                }
            },
        )
        .expect("follow-up");
        assert!(store.get_run(&lead.id).expect("read").is_none());
        assert_eq!(started, vec![None]);
    }

    fn follow_up_options(data_dir: &TempDirGuard) -> ContinueOptions {
        ContinueOptions {
            data_dir: data_dir.0.clone(),
            follow_up_prompt: "Again".into(),
            watchdog: None,
            max_retries: 0,
            max_tool_calls: 20,
            context_window_tokens: 200_000,
            auto_compact_threshold_pct: 80,
            verify: Default::default(),
            role_instructions: None,
            watchdog_instructions: None,
            cancel_flag: None,
            permission_policy: PermissionPolicy::default(),
            approval_handler: None,
        }
    }

    #[test]
    fn bot_profile_read_only_limits_policy_and_keeps_current_tool_list_behavior() {
        let store = SqliteStore::open_in_memory().expect("open store");
        let work_dir = TempDirGuard::new("dingo-bot-ro-work");
        let data_dir = TempDirGuard::new("dingo-bot-ro-data");
        let base = store.bot_snapshot("alpha", None).expect("alpha snapshot");
        let mut profile = base.profile;
        profile.read_only = true;
        store
            .change_bot(
                &crate::actor::ActorContext::user(),
                crate::store::profiles::BotChange::Save {
                    id: "alpha".to_owned(),
                    base: Some(base.id),
                    profile: Box::new(profile),
                },
            )
            .expect("save read-only alpha");

        let observed = RefCell::new(Vec::<(crate::permissions::PermissionMode, String)>::new());
        struct InspectAdapter<'a> {
            observed: &'a RefCell<Vec<(crate::permissions::PermissionMode, String)>>,
        }
        impl CliAdapter for InspectAdapter<'_> {
            fn kind(&self) -> ProviderId {
                ProviderId::CLAUDE
            }
            fn run(
                &self,
                request: &AdapterRequest,
                on_event: &mut dyn FnMut(AgentEvent),
            ) -> Result<(), AdapterError> {
                let ctx = crate::tools::current_run_context().expect("run context");
                self.observed.borrow_mut().push((
                    ctx.permission_policy.mode,
                    request.role_instructions.clone().unwrap_or_default(),
                ));
                on_event(says("ok"));
                Ok(())
            }
        }
        let adapter = InspectAdapter {
            observed: &observed,
        };
        let mut options = alpha_options(&data_dir, &work_dir, ProviderId::CLAUDE);
        options.approval_handler = Some(Arc::new(|_| true));
        options.permission_policy = PermissionPolicy {
            mode: crate::permissions::PermissionMode::Auto,
            ..PermissionPolicy::default()
        };
        let run = execute_run(&store, &adapter, None, &options, &mut |_| {}).expect("first run");

        let go_on = ContinueOptions {
            data_dir: data_dir.0.clone(),
            follow_up_prompt: "Again".into(),
            watchdog: None,
            max_retries: 0,
            max_tool_calls: 20,
            context_window_tokens: 200_000,
            auto_compact_threshold_pct: 80,
            verify: Default::default(),
            role_instructions: None,
            watchdog_instructions: None,
            cancel_flag: None,
            permission_policy: PermissionPolicy {
                mode: crate::permissions::PermissionMode::Auto,
                ..PermissionPolicy::default()
            },
            approval_handler: Some(Arc::new(|_| true)),
        };
        continue_run(&store, &run.id, &adapter, None, &go_on, &mut |_| {}).expect("follow-up");

        let seen = observed.borrow();
        assert_eq!(seen.len(), 2);
        // Both turns have their runtime policy limited to ReadOnly.
        assert_eq!(seen[0].0, crate::permissions::PermissionMode::ReadOnly);
        assert_eq!(seen[1].0, crate::permissions::PermissionMode::ReadOnly);
        // Current (unclear) difference preserved: new turn checks options.permission_policy.mode
        // before begin_bot_turn limits `policy`, while follow-up checks the limited `policy.mode`.
        assert!(
            seen[0].1.contains("`spawn_subagent`"),
            "new turn currently passes pre-limit mode to names_in_session"
        );
        assert!(
            !seen[1].1.contains("`spawn_subagent`"),
            "follow-up currently passes post-limit mode to names_in_session"
        );
    }

    struct Ta {
        calls: RefCell<Vec<(Option<String>, String)>>,
        files: &'static [(&'static str, &'static str)],
        sid: Option<&'static str>,
        aside: Result<&'static str, Option<&'static str>>,
        saw: RefCell<bool>,
        cancel: Option<Arc<AtomicBool>>,
    }
    impl CliAdapter for Ta {
        fn kind(&self) -> ProviderId {
            ProviderId::CLAUDE
        }
        fn run(
            &self,
            r: &AdapterRequest,
            on: &mut dyn FnMut(AgentEvent),
        ) -> Result<(), AdapterError> {
            self.run_with_session(r, None, on)
        }
        fn run_with_session(
            &self,
            r: &AdapterRequest,
            sid: Option<&str>,
            on: &mut dyn FnMut(AgentEvent),
        ) -> Result<(), AdapterError> {
            let first = self.calls.borrow().is_empty();
            self.calls
                .borrow_mut()
                .push((sid.map(ToOwned::to_owned), r.prompt.clone()));
            if first {
                *self.saw.borrow_mut() = r.working_dir.join("user_dirty.txt").exists();
                if let Some(s) = self.sid {
                    on(AgentEvent::Started {
                        cli: ProviderId::CLAUDE,
                        model: None,
                        session_id: Some(s.into()),
                    });
                }
                for (n, b) in self.files {
                    fs::write(r.working_dir.join(n), b).unwrap();
                }
                on(AgentEvent::TextDelta {
                    text: "Karar: RED\nIndividual quota reached".into(),
                });
                return Ok(());
            }
            if let Some(flag) = &self.cancel {
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            if self.aside == Ok("COMMIT: I did it") {
                git(&r.working_dir, &["commit", "-m", "own commit"]);
            }
            if self.aside == Ok("COMMIT: feat: add new") {
                fs::write(r.working_dir.join("written_while_answering.txt"), "x").unwrap();
            }
            self.aside
                .map(|t| on(AgentEvent::TextDelta { text: t.into() }))
                .map_err(|m| {
                    m.map_or(AdapterError::Cancelled, |m| AdapterError::UsageLimit {
                        message: m.into(),
                        resets_at_ms: 0,
                    })
                })
        }
    }
    fn ta(
        files: &'static [(&'static str, &'static str)],
        sid: Option<&'static str>,
        aside: Result<&'static str, Option<&'static str>>,
    ) -> Ta {
        Ta {
            calls: Default::default(),
            files,
            sid,
            aside,
            saw: Default::default(),
            cancel: None,
        }
    }
    fn git(d: &Path, a: &[&str]) -> String {
        crate::workspace::run_git(d, a).unwrap()
    }
    fn evs(st: &SqliteStore, id: &str) -> String {
        st.list_events(id)
            .unwrap()
            .into_iter()
            .filter_map(|e| {
                if let AgentEvent::TextDelta { text } = e.event {
                    Some(text)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
    fn rh(st: &SqliteStore, pr: &TempDirGuard, da: &TempDirGuard, a: &Ta) -> RunRecord {
        let mut o = alpha_options(da, pr, ProviderId::CLAUDE);
        o.role_name = "hunter".into();
        execute_run(st, a, None, &o, &mut |_| {}).unwrap()
    }
    fn env() -> (SqliteStore, TempDirGuard, TempDirGuard) {
        (
            SqliteStore::open_in_memory().unwrap(),
            repo_dir(),
            TempDirGuard::new("dingo-t"),
        )
    }
    #[test]
    fn commit_title_aside_and_no_chat_leak() {
        let (st, pr, da) = env();
        let a = ta(
            &[("new.rs", "fn b(){}")],
            Some("s1"),
            Ok("COMMIT: feat: add new"),
        );
        let r = rh(&st, &pr, &da, &a);
        let wt = r.worktree_path.as_deref().unwrap();
        let msg = git(wt, &["log", "-1", "--format=%B"]);
        assert!(
            a.calls.borrow().len() == 2
                && a.calls.borrow()[1].0.as_deref() == Some("s1")
                && msg.starts_with("feat: add new\n")
                && msg.contains("- new.rs")
                && !msg.contains("Karar: RED")
                && !msg.contains("quota")
                && msg.contains("- written_while_answering.txt")
                && git(wt, &["status", "--porcelain"]).is_empty()
                && !evs(&st, &r.id).contains("COMMIT:")
        );
    }
    #[test]
    fn commit_that_the_agent_makes_itself_is_enough() {
        let (st, pr, da) = env();
        let a = ta(&[("x.rs", "x")], Some("s"), Ok("COMMIT: I did it"));
        let r = rh(&st, &pr, &da, &a);
        let wt = r.worktree_path.as_deref().unwrap();
        assert_ne!(r.status, RunStatus::Failed, "{:?}", r.error);
        assert_eq!(git(wt, &["log", "-1", "--format=%s"]), "own commit");
        assert!(git(wt, &["status", "--porcelain"]).is_empty());
    }
    #[test]
    fn commit_names_checks_only_when_nothing_changed_since() {
        for (answer, is_named) in [("COMMIT: Plain", true), ("COMMIT: feat: add new", false)] {
            let (st, pr, da) = env();
            let mut o = alpha_options(&da, &pr, ProviderId::CLAUDE);
            (o.role_name, o.verify) = ("hunter".into(), vec!["git --version".to_owned()].into());
            let a = ta(&[("x.rs", "x")], Some("s"), Ok(answer));
            let r = execute_run(&st, &a, None, &o, &mut |_| {}).unwrap();
            let body = git(
                r.worktree_path.as_deref().unwrap(),
                &["log", "-1", "--format=%b"],
            );
            assert_eq!(body.contains("git --version"), is_named, "{body}");
        }
    }
    #[test]
    fn commit_falls_back_on_bad_error_cancel_and_no_session() {
        for (sid, aside, n) in [
            (Some("s1"), Ok("bad"), 2),
            (Some("s2"), Err(Some("q")), 2),
            (Some("s3"), Err(None), 2),
            (None, Ok("COMMIT: x"), 1),
        ] {
            let (st, pr, da) = env();
            let (fl, c) = (Arc::new(AtomicBool::new(false)), aside == Err(None));
            let mut a = ta(&[("x.rs", "fn x(){}")], sid, aside);
            a.cancel = c.then_some(fl.clone());
            let mut o = alpha_options(&da, &pr, ProviderId::CLAUDE);
            o.role_name = "hunter".into();
            o.merge_policy = if c {
                MergePolicy::AutoMerge
            } else {
                MergePolicy::ManualApproval
            };
            o.cancel_flag = Some(fl);
            let r = execute_run(&st, &a, None, &o, &mut |_| {}).unwrap();
            let wt = r.worktree_path.as_deref().unwrap();
            let rng = format!(
                "{}..{}",
                r.base_branch.as_deref().unwrap(),
                r.branch_name.as_deref().unwrap()
            );
            assert_eq!(
                (
                    a.calls.borrow().len(),
                    git(wt, &["rev-list", "--count", &rng]).as_str(),
                    git(wt, &["log", "-1", "--format=%s"]).as_str()
                ),
                (n, "1", "Add x.rs")
            );
            assert!(
                !evs(&st, &r.id).contains("COMMIT:")
                    && !pr.0.join("x.rs").exists()
                    && (r.status == RunStatus::Cancelled) == c
            );
        }
    }
    #[test]
    fn nothing_staged_skips_question() {
        let (st, pr, da) = env();
        let a = ta(&[], Some("s1"), Ok("COMMIT: nope"));
        assert!(
            rh(&st, &pr, &da, &a).status == RunStatus::Completed && a.calls.borrow().len() == 1
        );
    }
    #[test]
    fn commit_body_lists_only_this_commit() {
        let (st, pr, da) = env();
        let r = rh(
            &st,
            &pr,
            &da,
            &ta(&[("old.txt", "o")], Some("s"), Ok("COMMIT: Old")),
        );
        let f = ContinueOptions {
            data_dir: da.0.clone(),
            follow_up_prompt: "n".into(),
            watchdog: None,
            max_retries: 0,
            max_tool_calls: 20,
            context_window_tokens: 200_000,
            auto_compact_threshold_pct: 80,
            verify: Default::default(),
            role_instructions: None,
            watchdog_instructions: None,
            cancel_flag: None,
            permission_policy: Default::default(),
            approval_handler: None,
        };
        let r = continue_run(
            &st,
            &r.id,
            &ta(&[("new.txt", "n")], Some("s"), Ok("COMMIT: New")),
            None,
            &f,
            &mut |_| {},
        )
        .unwrap();
        let body = git(
            r.worktree_path.as_deref().unwrap(),
            &["log", "-1", "--format=%B"],
        );
        assert!(body.contains("- new.txt") && !body.contains("old.txt") && !body.contains("a.txt"));
    }
    #[test]
    fn review_and_readonly_skip_commit_warn_and_see_dirty() {
        use crate::permissions::PermissionMode as Pm;
        let (st, pr, da) = env();
        let p = rh(
            &st,
            &pr,
            &da,
            &ta(&[("p.rs", "fn p(){}")], Some("ps"), Ok("COMMIT: Add p")),
        );
        let wt = p.worktree_path.as_deref().unwrap();
        for d in [wt, pr.0.as_path()] {
            fs::write(d.join("user_dirty.txt"), "d").unwrap();
        }
        // In the user's own folder the files are the user's, and nobody warns of them.
        for (role, mode, warns) in [
            ("watchdog", Pm::Auto, true),
            ("hunter", Pm::ReadOnly, false),
        ] {
            let a = ta(&[], Some("s"), Ok("COMMIT: nope"));
            let mut o = alpha_options(&da, &pr, ProviderId::CLAUDE);
            (o.role_name, o.parent_run_id, o.permission_policy.mode) = (
                role.into(),
                (role == "watchdog").then(|| p.id.clone()),
                mode,
            );
            let r = execute_run(&st, &a, None, &o, &mut |_| {}).unwrap();
            let said = evs(&st, &r.id);
            assert!(*a.saw.borrow() && a.calls.borrow().len() == 1);
            assert_eq!(said.contains("A review does not commit."), warns, "{said}");
            assert!(!warns || said.contains(&format!("1 file in {} is not", wt.display())));
        }
        let rng = format!(
            "{}..{}",
            p.base_branch.as_deref().unwrap(),
            p.branch_name.as_deref().unwrap()
        );
        assert_eq!(
            (
                git(wt, &["rev-list", "--count", &rng]).as_str(),
                git(&pr.0, &["rev-list", "--count", "HEAD"]).as_str()
            ),
            ("1", "1")
        );
    }
}
