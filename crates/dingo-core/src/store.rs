//! Persistence layer and models for local SQLite run state (`state.db`).

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::adapter::{AgentEvent, ProviderId};
use crate::engine::RunStatus;
use crate::private_chat::{refuse_to_keep, Accepted, UserText};
use crate::workspace::{MergePolicy, VerificationResult};

pub mod board;
pub(crate) mod decided;
pub mod decisions;
pub mod endpoints;
pub mod ends;
pub mod identity;
pub mod old_names;
pub mod profiles;
pub mod rooms;
pub mod routines;
pub mod scoped;
const CURRENT_SCHEMA_VERSION: i32 = 28;

/// What the agent knew when messages were taken back, for as long as they can come back.
const TAKEN_BACK_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS taken_back (
    run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    seq INTEGER NOT NULL,
    turn INTEGER NOT NULL,
    provider TEXT NOT NULL,
    exec_dir TEXT,
    session_id TEXT,
    context_used INTEGER,
    compacted_context TEXT,
    summary TEXT,
    error TEXT,
    conversations TEXT NOT NULL,
    PRIMARY KEY (run_id, seq)
);
";

/// Stored where versions up to 0.1.0-beta.1 look for the commit to reset the work tree to.
/// Those would move the user's branch and delete untracked files, so this is no name git can
/// resolve, and the error git prints with it says what to do.
const NO_COMMIT_FOR_OLD_VERSIONS: &str = "this turn can only be undone by a newer Dingo";

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS runs (
    id TEXT PRIMARY KEY,
    parent_run_id TEXT,
    role_name TEXT NOT NULL DEFAULT 'hunter',
    project_root TEXT NOT NULL,
    prompt TEXT NOT NULL,
    provider TEXT NOT NULL,
    watchdog TEXT,
    status TEXT NOT NULL,
    merge_policy TEXT NOT NULL,
    input_tokens INTEGER NOT NULL DEFAULT 0,
    output_tokens INTEGER NOT NULL DEFAULT 0,
    cache_read_tokens INTEGER NOT NULL DEFAULT 0,
    cache_write_tokens INTEGER NOT NULL DEFAULT 0,
    session_id TEXT,
    compacted_context TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    summary TEXT,
    error TEXT,
    worktree_path TEXT,
    branch_name TEXT,
    base_branch TEXT,
    name TEXT,
    pid INTEGER,
    heartbeat_at_ms INTEGER,
    routing_json TEXT,
    last_exec_dir TEXT,
    bot_id TEXT,
    bot_revision_id INTEGER,
    project_id INTEGER,
    trigger TEXT,
    context_used INTEGER
);

CREATE TABLE IF NOT EXISTS projects (
    id INTEGER PRIMARY KEY,
    root TEXT NOT NULL UNIQUE,
    name TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS bots (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    role_id TEXT NOT NULL,
    provider TEXT,
    model TEXT,
    effort TEXT,
    soul TEXT,
    approval_mode TEXT NOT NULL DEFAULT 'auto' CHECK(approval_mode IN ('auto','ask')),
    status TEXT NOT NULL DEFAULT 'active' CHECK(status IN ('active','napping','archived')),
    active_revision INTEGER,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS bot_revisions (
    id INTEGER PRIMARY KEY,
    bot_id TEXT NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
    version INTEGER NOT NULL,
    config_json TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending' CHECK(status IN ('pending','active','rejected','superseded')),
    author TEXT NOT NULL CHECK(author IN ('user','alpha')),
    parent_revision INTEGER,
    base_revision INTEGER,
    created_at_ms INTEGER NOT NULL,
    UNIQUE(bot_id, version)
);

CREATE TABLE IF NOT EXISTS bot_projects (
    bot_id TEXT NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
    project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    role_override TEXT,
    soul_override TEXT,
    enabled INTEGER NOT NULL DEFAULT 1,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY(bot_id, project_id)
);

CREATE TABLE IF NOT EXISTS follow_receipts (
    run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    message_id TEXT NOT NULL,
    accepted INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY(run_id, message_id)
);

CREATE TABLE IF NOT EXISTS events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    seq INTEGER NOT NULL DEFAULT 0,
    role TEXT NOT NULL DEFAULT 'hunter',
    event_type TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS verifications (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    command TEXT NOT NULL,
    exit_code INTEGER NOT NULL,
    stdout TEXT NOT NULL,
    stderr TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_verifications_run ON verifications(run_id, id);

CREATE TABLE IF NOT EXISTS checkpoints (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    turn_seq INTEGER NOT NULL,
    ref_name TEXT NOT NULL,
    commit_sha TEXT NOT NULL,
    label TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    exec_dir TEXT,
    end_sha TEXT,
    start_sha TEXT,
    problem TEXT
);

CREATE INDEX IF NOT EXISTS idx_checkpoints_run ON checkpoints(run_id, id DESC);

CREATE TABLE IF NOT EXISTS todos (
    run_id TEXT PRIMARY KEY REFERENCES runs(id) ON DELETE CASCADE,
    items_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS run_conversations (
    run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    role TEXT NOT NULL,
    messages_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (run_id, role)
);

CREATE TABLE IF NOT EXISTS memories (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    project_root TEXT NOT NULL,
    run_id TEXT,
    kind TEXT NOT NULL,
    title TEXT NOT NULL,
    body TEXT NOT NULL,
    tags_json TEXT NOT NULL DEFAULT '[]',
    files_json TEXT NOT NULL DEFAULT '[]',
    pinned INTEGER NOT NULL DEFAULT 0,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    bot_id TEXT,
    source TEXT NOT NULL DEFAULT 'human'
);

CREATE INDEX IF NOT EXISTS idx_memories_project
    ON memories(project_root, pinned DESC, updated_at_ms DESC, id DESC);

CREATE TABLE IF NOT EXISTS workflow_runs (
    id TEXT PRIMARY KEY,
    workflow_name TEXT NOT NULL,
    task TEXT NOT NULL,
    project_root TEXT NOT NULL,
    parent_run_id TEXT,
    status TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    finished_at_ms INTEGER,
    bot_id TEXT,
    project_id INTEGER
);

CREATE INDEX IF NOT EXISTS idx_workflow_runs_parent
    ON workflow_runs(parent_run_id, created_at_ms DESC);

CREATE TABLE IF NOT EXISTS workflow_step_runs (
    workflow_run_id TEXT NOT NULL REFERENCES workflow_runs(id) ON DELETE CASCADE,
    step_id TEXT NOT NULL,
    role TEXT NOT NULL,
    depends_on_json TEXT NOT NULL DEFAULT '[]',
    wave INTEGER NOT NULL DEFAULT 0,
    ord INTEGER NOT NULL DEFAULT 0,
    status TEXT NOT NULL,
    run_id TEXT,
    queued_at_ms INTEGER NOT NULL,
    started_at_ms INTEGER,
    finished_at_ms INTEGER,
    error TEXT,
    PRIMARY KEY (workflow_run_id, step_id)
);

CREATE INDEX IF NOT EXISTS idx_workflow_step_runs_run
    ON workflow_step_runs(run_id);

CREATE TABLE IF NOT EXISTS runtime_requests (
    id TEXT PRIMARY KEY,
    run_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    tool_name TEXT,
    summary TEXT NOT NULL,
    response_capability TEXT NOT NULL,
    status TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    resolved_at_ms INTEGER
);

CREATE INDEX IF NOT EXISTS idx_runtime_requests_run
    ON runtime_requests(run_id, created_at_ms DESC);
"#;

const RUN_SELECT_COLS: &str = "id, parent_run_id, role_name, project_root, prompt, provider, watchdog, status, merge_policy, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, session_id, compacted_context, created_at_ms, updated_at_ms, summary, error, worktree_path, branch_name, base_branch, name, routing_json, bot_id, bot_revision_id, project_id, trigger, context_used, ended_at_ms, exit_code, signal, last_error, stopped_by, waits_until_ms";

const MEMORY_SELECT_COLS: &str = "m.id, m.project_root, m.run_id, m.kind, m.title, m.body, m.tags_json, m.files_json, m.pinned, m.created_at_ms, m.updated_at_ms, m.bot_id, m.source";
const CURATED_MEMORY: &str = "m.kind != 'handoff' AND m.source NOT IN ('auto_lesson','archived')";
const MEMORY_CHARS: &str = "length(m.title) + length(m.body)";

const CALLSIGN_POOL: &[&str] = &[
    "Atlas",
    "Valkyrie",
    "Zephyr",
    "Hyperion",
    "Kestrel",
    "Cipher",
    "Solstice",
    "Ronin",
    "Aether",
    "Onyx",
    "Borealis",
    "Orion",
    "Phoenix",
    "Sovereign",
    "Tempest",
    "Aegis",
    "Mirage",
    "Vortex",
    "Helios",
    "Specter",
    "Nautilus",
    "Cobalt",
    "Astral",
    "Sentinel",
    "Rift",
    "Draco",
    "Nova",
    "Cinder",
    "Strider",
    "Vanguard",
    "Echo",
    "Griffin",
    "Prism",
    "Talon",
    "Lyra",
    "Chronos",
    "Pulse",
    "Nimbus",
    "Obsidian",
    "Falcon",
    "Quasar",
    "Ember",
    "Zenith",
    "Vector",
    "Polaris",
    "Mantis",
    "Siren",
    "Warden",
];

/// Generates a deterministic, unique callsign from `seed` avoiding `existing_lower`.
pub fn generate_callsign(seed: &str, existing_lower: &HashSet<String>) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in seed.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    let start = (hash as usize) % CALLSIGN_POOL.len();
    for offset in 0..CALLSIGN_POOL.len() {
        let candidate = CALLSIGN_POOL[(start + offset) % CALLSIGN_POOL.len()];
        if !existing_lower.contains(&candidate.to_ascii_lowercase()) {
            return candidate.to_owned();
        }
    }
    let base = CALLSIGN_POOL[start];
    let mut suffix = 2usize;
    loop {
        let candidate = format!("{base}-{suffix}");
        if !existing_lower.contains(&candidate.to_ascii_lowercase()) {
            return candidate;
        }
        suffix += 1;
    }
}

fn default_provider_role() -> String {
    "hunter".to_owned()
}

/// Persisted metadata for a single orchestration run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRecord {
    /// Pinned settings for the next turn. Agent remains the owner of session_id.
    #[serde(default)]
    pub routing: Option<crate::config::RoleModelConfig>,
    pub bot_id: Option<String>,
    pub bot_revision_id: Option<i64>,
    pub project_id: Option<i64>,
    pub trigger: Option<String>,
    pub id: String,
    #[serde(default)]
    pub parent_run_id: Option<String>,
    #[serde(default = "default_provider_role")]
    pub role_name: String,
    pub project_root: PathBuf,
    pub prompt: String,
    pub provider: ProviderId,
    pub watchdog: Option<ProviderId>,
    pub status: RunStatus,
    pub merge_policy: MergePolicy,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub session_id: Option<String>,
    #[serde(default)]
    pub compacted_context: Option<String>,
    /// Tokens the last model request held in context (prompt and reply). `None` when unknown
    /// or when the next turn starts a fresh provider session.
    #[serde(default)]
    pub context_used: Option<u64>,
    /// Why the last turn broke off. `None` when it did not, or nobody recorded it.
    #[serde(default)]
    pub end: Option<ends::RunEnd>,
    /// When Dingo lets the run go on by itself. Only while it is [`RunStatus::Waiting`].
    #[serde(default)]
    pub waits_until_ms: Option<i64>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub summary: Option<String>,
    pub error: Option<String>,
    pub worktree_path: Option<PathBuf>,
    pub branch_name: Option<String>,
    pub base_branch: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
}

impl RunRecord {
    /// Returns the human-friendly callsign if assigned, otherwise the 8-char short ID.
    pub fn display_name(&self) -> String {
        self.name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| self.id.chars().take(8).collect())
    }

    /// `true` when the name came from [`generate_callsign`] or is missing, so it says nothing
    /// about the work and a client may show the task instead.
    pub fn has_generated_name(&self) -> bool {
        let Some(name) = self
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return true;
        };
        let base = match name.rsplit_once('-') {
            Some((base, n)) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => base,
            _ => name,
        };
        CALLSIGN_POOL.contains(&base)
    }
}

/// Persisted event entry returned from `state.db`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredEvent {
    #[serde(default)]
    pub seq: i64,
    #[serde(default = "default_provider_role")]
    pub role: String,
    pub event: AgentEvent,
    pub created_at_ms: i64,
}

/// Persisted pre-turn git checkpoint metadata for `/rewind`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointRecord {
    pub id: i64,
    pub run_id: String,
    pub turn_seq: u32,
    pub ref_name: String,
    /// Snapshot of the files before the turn; empty when there is none.
    pub commit_sha: String,
    pub label: String,
    pub created_at_ms: i64,
    /// Work tree the turn worked in; the only place its files may be restored.
    #[serde(default)]
    pub exec_dir: Option<PathBuf>,
    /// Commit that lists what the turn changed. `None` while the turn runs, after a crash, and
    /// for turns recorded by an older version. Such a turn cannot restore files.
    #[serde(default)]
    pub end_sha: Option<String>,
    /// Why the turn could not be recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

/// Completion state of a persistent session checklist item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Pending,
    InProgress,
    Completed,
    Cancelled,
}

/// Persistent session checklist entry stored in `todos`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    pub id: String,
    pub content: String,
    pub status: TodoStatus,
}

/// Classification of a persisted cross-session memory entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryKind {
    Observation,
    Decision,
    Gotcha,
    Handoff,
    Preference,
}

impl MemoryKind {
    /// Returns the canonical snake_case storage string.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Observation => "observation",
            Self::Decision => "decision",
            Self::Gotcha => "gotcha",
            Self::Handoff => "handoff",
            Self::Preference => "preference",
        }
    }
}

impl std::fmt::Display for MemoryKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for MemoryKind {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "observation" => Ok(Self::Observation),
            "decision" => Ok(Self::Decision),
            "gotcha" => Ok(Self::Gotcha),
            "handoff" => Ok(Self::Handoff),
            "preference" => Ok(Self::Preference),
            other => Err(format!(
                "unknown memory kind '{other}' (expected observation|decision|gotcha|handoff|preference)"
            )),
        }
    }
}

fn default_memory_source() -> String {
    "human".to_owned()
}

/// Persistent cross-session memory entry stored in `memories`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryEntry {
    pub bot_id: Option<String>,
    #[serde(default = "default_memory_source")]
    pub source: String,
    pub id: i64,
    pub project_root: PathBuf,
    pub run_id: Option<String>,
    pub kind: MemoryKind,
    pub title: String,
    pub body: String,
    pub tags: Vec<String>,
    pub files: Vec<String>,
    pub pinned: bool,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Whether a persisted runtime request can still be answered by a client.
///
/// `Live` requests are wired to a blocked daemon callback and die with the process.
/// `Message` requests only need a queued reply, so they survive a reconnect, and
/// `NotResumable` records are historical after a daemon restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponseCapability {
    Live,
    Message,
    NotResumable,
}

impl ResponseCapability {
    /// Returns the canonical snake_case storage string.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Message => "message",
            Self::NotResumable => "not_resumable",
        }
    }
}

impl fmt::Display for ResponseCapability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ResponseCapability {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "live" => Ok(Self::Live),
            "message" => Ok(Self::Message),
            "not_resumable" => Ok(Self::NotResumable),
            other => Err(format!(
                "unknown response capability '{other}' (expected live|message|not_resumable)"
            )),
        }
    }
}

/// Lifecycle state of a persisted runtime request (approval prompt).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeRequestStatus {
    Pending,
    Approved,
    Denied,
    Expired,
}

impl RuntimeRequestStatus {
    /// Returns the canonical snake_case storage string.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Denied => "denied",
            Self::Expired => "expired",
        }
    }

    /// Returns `true` once no client decision can change the request any more.
    pub const fn is_terminal(self) -> bool {
        !matches!(self, Self::Pending)
    }
}

impl fmt::Display for RuntimeRequestStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RuntimeRequestStatus {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "pending" => Ok(Self::Pending),
            "approved" => Ok(Self::Approved),
            "denied" => Ok(Self::Denied),
            "expired" => Ok(Self::Expired),
            other => Err(format!(
                "unknown runtime request status '{other}' (expected pending|approved|denied|expired)"
            )),
        }
    }
}

/// Persistent record of one runtime request (tool approval prompt) bound to a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeRequestRecord {
    pub id: String,
    pub run_id: String,
    pub kind: String,
    #[serde(default)]
    pub tool_name: Option<String>,
    pub summary: String,
    pub response_capability: ResponseCapability,
    pub status: RuntimeRequestStatus,
    pub created_at_ms: i64,
    #[serde(default)]
    pub resolved_at_ms: Option<i64>,
}

/// Aggregated local token usage per backend CLI since a cutoff timestamp.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderUsageRollup {
    pub provider: ProviderId,
    pub runs: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
}

/// Aggregation window for local `/usage` summaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageScope {
    /// The session's root run and all of its descendant subagent runs.
    Session,
    /// Every run recorded for the active project root.
    Project,
    /// Every run created since the start of the current UTC day (all projects).
    Today,
}

impl UsageScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Project => "project",
            Self::Today => "today",
        }
    }
}

/// Local consumption totals for one backend CLI, including persisted tool-call counts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageRow {
    pub provider: ProviderId,
    pub runs: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub tool_calls: u64,
}

/// What to do about a run that is in the way because it still works.
pub const HOW_TO_STOP_A_RUN: &str = "wait for it, or stop it with /cancel in `dingo`, Cancel in \
     the web UI, or Ctrl-C in the terminal it runs in";

/// Errors returned by [`SqliteStore`].
#[derive(Debug, Error)]
pub enum StoreError {
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("I/O error while opening state database: {0}")]
    Io(#[from] std::io::Error),

    #[error("invalid persisted data in state.db: {0}")]
    InvalidData(String),

    #[error("run '{0}' was not found")]
    RunNotFound(String),

    #[error("run '{0}' is active in this session's worktree; {HOW}", HOW = HOW_TO_STOP_A_RUN)]
    WorktreeInUse(String),

    #[error("run '{run_id}': {source}")]
    InvalidTransition {
        run_id: String,
        #[source]
        source: crate::engine::InvalidRunTransition,
    },

    #[error("a newer Dingo has upgraded your data, and this is Dingo {}. Use {needed}. If you just updated, restart Dingo", env!("CARGO_PKG_VERSION"))]
    NewerDatabase { needed: String },

    #[error("run id prefix '{0}' matches multiple runs; provide more characters")]
    AmbiguousRunId(String),
}

/// Crash-safe SQLite store backed by `state.db`.
#[derive(Clone)]
pub struct SqliteStore {
    conn: Arc<Mutex<Connection>>,
    data_dir: Option<PathBuf>,
}

impl fmt::Debug for SqliteStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqliteStore").finish_non_exhaustive()
    }
}

impl SqliteStore {
    /// Reserve before dispatch. A concurrent retry can only read the existing receipt.
    pub(crate) fn claim_follow(&self, run: &str, id: &str) -> Result<Option<bool>, StoreError> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if tx.execute(
            "INSERT OR IGNORE INTO follow_receipts(run_id,message_id) VALUES (?1,?2)",
            params![run, id],
        )? == 1
        {
            tx.commit()?;
            return Ok(None);
        }
        let accepted: bool = tx.query_row(
            "SELECT accepted FROM follow_receipts WHERE run_id=?1 AND message_id=?2",
            params![run, id],
            |row| row.get(0),
        )?;
        tx.commit()?;
        Ok(Some(accepted))
    }

    pub(crate) fn finish_follow(
        &self,
        run: &str,
        id: &str,
        accepted: bool,
    ) -> Result<(), StoreError> {
        let query = if accepted {
            "UPDATE follow_receipts SET accepted=1 WHERE run_id=?1 AND message_id=?2"
        } else {
            "DELETE FROM follow_receipts WHERE run_id=?1 AND message_id=?2 AND accepted=0"
        };
        self.lock_conn()?.execute(query, params![run, id])?;
        Ok(())
    }

    /// Opens (or creates) a SQLite store at `path` with WAL mode enabled.
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut conn = Connection::open(path)?;
        // Set busy_timeout BEFORE any journal_mode check/switch so concurrent readers
        // (e.g. `dingo web` polling while `dingo serve` writes) never fail immediately
        // with SQLITE_BUSY (busy_timeout=0).
        conn.execute_batch("PRAGMA busy_timeout = 5000; PRAGMA foreign_keys = ON;")?;
        use_wal(&conn)?;
        match read_user_version(&conn)? {
            CURRENT_SCHEMA_VERSION => {}
            older if older < CURRENT_SCHEMA_VERSION => {
                if (1..25).contains(&older) {
                    old_names::keep_a_copy(&conn, path);
                }
                migrate_schema(&mut conn)?;
                if let Some(data_dir) = path.parent() {
                    old_names::convert_routing_file(data_dir);
                }
            }
            // A daemon that was running before the upgrade finishes its runs, for which it
            // opens the database again and again.
            _ if opened_before(path) => {}
            // Older code would misread it, and an undo could then destroy work.
            _ => {
                let writer: Option<String> = conn
                    .query_row("SELECT dingo_version FROM schema_writer", [], |r| r.get(0))
                    .optional()
                    .unwrap_or_default();
                return Err(StoreError::NewerDatabase {
                    // Builds between two releases have the same number.
                    needed: writer
                        .filter(|version| version != env!("CARGO_PKG_VERSION"))
                        .map_or("the newest version".to_owned(), |version| {
                            format!("Dingo {version} or later")
                        }),
                });
            }
        }
        opened_databases().insert(path.to_path_buf());
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            data_dir: path.parent().map(Path::to_path_buf),
        })
    }

    /// Returns the directory containing `state.db`, when backed by a file.
    pub fn data_dir(&self) -> Option<&Path> {
        self.data_dir.as_deref()
    }

    /// Opens an isolated in-memory SQLite store for tests.
    pub fn open_in_memory() -> Result<Self, StoreError> {
        let mut conn = Connection::open_in_memory()?;
        conn.execute_batch("PRAGMA busy_timeout = 5000; PRAGMA foreign_keys = ON;")?;
        if read_user_version(&conn)? < CURRENT_SCHEMA_VERSION {
            migrate_schema(&mut conn)?;
        }
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            data_dir: None,
        })
    }

    /// Returns the current SQLite `PRAGMA user_version` schema version.
    pub fn schema_version(&self) -> Result<i32, StoreError> {
        let conn = self.lock_conn()?;
        read_user_version(&conn)
    }

    fn lock_conn(&self) -> Result<MutexGuard<'_, Connection>, StoreError> {
        self.conn
            .lock()
            .map_err(|_| StoreError::InvalidData("sqlite connection mutex poisoned".to_owned()))
    }

    /// Inserts a new run record.
    pub fn insert_run(&self, record: &RunRecord) -> Result<(), StoreError> {
        let conn = self.lock_conn()?;
        insert_run_conn(&conn, record)
    }

    /// Update one preference without racing independent model and effort requests.
    pub fn update_routing(
        &self,
        id: &str,
        update: impl FnOnce(&mut crate::config::RoleModelConfig),
    ) -> Result<(), StoreError> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let run = match get_run_conn(&tx, id)? {
            Some(run) => run,
            None => {
                let mut stmt = tx.prepare(
                    "SELECT id FROM runs WHERE id LIKE ?1 ESCAPE '\\' ORDER BY created_at_ms DESC LIMIT 2",
                )?;
                let escaped = id
                    .replace('\\', "\\\\")
                    .replace('%', "\\%")
                    .replace('_', "\\_");
                let pattern = format!("{escaped}%");
                let ids: Vec<String> = stmt
                    .query_map(params![pattern], |row| row.get(0))?
                    .collect::<Result<_, _>>()?;
                match ids.as_slice() {
                    [only] => get_run_conn(&tx, only)?
                        .ok_or_else(|| StoreError::RunNotFound(id.to_owned()))?,
                    _ => return Err(StoreError::RunNotFound(id.to_owned())),
                }
            }
        };
        let mut routing = run.routing.unwrap_or_default();
        routing.provider.get_or_insert(run.provider);
        update(&mut routing);
        tx.execute(
            "UPDATE runs SET routing_json = ?2, updated_at_ms = ?3 WHERE id = ?1",
            params![run.id, serde_json::to_string(&routing)?, now_ms()],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Persists the effective runtime model reported by `AgentEvent::Started` when
    /// `routing_json.model` is still missing or `null`.
    pub fn set_run_routing_model_if_missing(
        &self,
        run_id: &str,
        model: &str,
    ) -> Result<(), StoreError> {
        let model = model.trim();
        if model.is_empty() {
            return Ok(());
        }
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(run) = get_run_conn(&tx, run_id)? else {
            return Ok(());
        };
        let mut routing = run.routing.unwrap_or_default();
        if routing
            .model
            .as_deref()
            .is_some_and(|m| !m.trim().is_empty())
        {
            return Ok(());
        }
        routing.provider.get_or_insert(run.provider);
        routing.model = Some(model.to_owned());
        tx.execute(
            "UPDATE runs SET routing_json = ?2 WHERE id = ?1",
            params![run.id, serde_json::to_string(&routing)?],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Records the isolated git worktree location and branch names for a run.
    pub fn set_worktree(
        &self,
        run_id: &str,
        worktree_path: &Path,
        branch_name: &str,
        base_branch: &str,
    ) -> Result<(), StoreError> {
        let conn = self.lock_conn()?;
        let updated_at_ms = now_ms();
        let changed = conn.execute(
            r#"
            UPDATE runs
            SET worktree_path = ?2,
                branch_name = ?3,
                base_branch = ?4,
                updated_at_ms = ?5
            WHERE id = ?1
            "#,
            params![
                run_id,
                worktree_path.to_string_lossy().as_ref(),
                branch_name,
                base_branch,
                updated_at_ms,
            ],
        )?;
        if changed == 0 {
            return Err(StoreError::RunNotFound(run_id.to_owned()));
        }
        Ok(())
    }

    /// The id and branch of each run whose base is `branch`.
    pub(crate) fn branches_based_on(
        &self,
        branch: &str,
    ) -> Result<Vec<(String, String)>, StoreError> {
        let conn = self.lock_conn()?;
        let mut runs = conn.prepare(
            "SELECT id, branch_name FROM runs WHERE base_branch = ?1 AND branch_name IS NOT NULL",
        )?;
        let runs = runs.query_map([branch], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(runs.collect::<Result<_, _>>()?)
    }

    pub(crate) fn has_run_on_branch(&self, branch: &str) -> Result<bool, StoreError> {
        Ok(self.lock_conn()?.query_row(
            "SELECT EXISTS (SELECT 1 FROM runs WHERE branch_name = ?1)",
            [branch],
            |row| row.get(0),
        )?)
    }

    /// Changes the base of a run from `old` to `new`. One that has another base by now keeps it.
    pub(crate) fn move_base_branch(
        &self,
        run_id: &str,
        old: &str,
        new: &str,
    ) -> Result<(), StoreError> {
        self.lock_conn()?.execute(
            "UPDATE runs SET base_branch = ?3 WHERE id = ?1 AND base_branch = ?2",
            params![run_id, old, new],
        )?;
        Ok(())
    }

    /// Whether any run other than `run_id` still uses `worktree_path`.
    pub fn is_worktree_shared(
        &self,
        run_id: &str,
        worktree_path: &Path,
    ) -> Result<bool, StoreError> {
        let conn = self.lock_conn()?;
        Ok(conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM runs WHERE worktree_path = ?1 AND id <> ?2)",
            params![worktree_path.to_string_lossy().as_ref(), run_id],
            |row| row.get(0),
        )?)
    }

    /// The id of an unfinished run, other than its owner `run_id`, that works in
    /// `worktree_path`. A delegated run works in its parent's worktree without recording it as
    /// its own; only `last_exec_dir` tells. A child still choosing its directory counts too.
    pub fn active_run_in_worktree(
        &self,
        run_id: &str,
        worktree_path: &Path,
    ) -> Result<Option<String>, StoreError> {
        let conn = self.lock_conn()?;
        Ok(conn
            .query_row(
                r#"
                SELECT id FROM runs
                WHERE id <> ?2
                  AND status IN ('queued', 'running', 'verifying', 'reviewing', 'waiting')
                  AND (last_exec_dir = ?1 OR (last_exec_dir IS NULL AND parent_run_id = ?2))
                LIMIT 1
                "#,
                params![worktree_path.to_string_lossy().as_ref(), run_id],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Whether another run also owns the worktree of `run`, so deleting `run` must leave it. An
    /// error while a run works in it: deleting its owner would orphan it or pull it away.
    pub fn worktree_shared_for_delete(&self, run: &RunRecord) -> Result<bool, StoreError> {
        let Some(worktree) = run.worktree_path.as_deref() else {
            return Ok(false);
        };
        if let Some(active) = self.active_run_in_worktree(&run.id, worktree)? {
            return Err(StoreError::WorktreeInUse(active));
        }
        self.is_worktree_shared(&run.id, worktree)
    }

    /// Records the directory the run's last turn executed in.
    pub fn set_last_exec_dir(&self, run_id: &str, exec_dir: &Path) -> Result<(), StoreError> {
        let conn = self.lock_conn()?;
        let updated_at_ms = now_ms();
        let changed = conn.execute(
            "UPDATE runs SET last_exec_dir = ?2, updated_at_ms = ?3 WHERE id = ?1",
            params![run_id, exec_dir.to_string_lossy(), updated_at_ms],
        )?;
        if changed == 0 {
            return Err(StoreError::RunNotFound(run_id.to_owned()));
        }
        Ok(())
    }

    /// Returns the directory that issued the run's current provider session id, if known.
    pub fn last_exec_dir(&self, run_id: &str) -> Result<Option<PathBuf>, StoreError> {
        let conn = self.lock_conn()?;
        conn.query_row(
            "SELECT last_exec_dir FROM runs WHERE id = ?1",
            params![run_id],
            |row| Ok(row.get::<_, Option<String>>(0)?.map(PathBuf::from)),
        )
        .map_err(|err| match err {
            rusqlite::Error::QueryReturnedNoRows => StoreError::RunNotFound(run_id.to_owned()),
            other => other.into(),
        })
    }

    /// Clears persisted worktree and branch metadata from a run (e.g., after merge cleanup).
    /// Call [`crate::stacked::Stacked::forget`] instead, which also moves the runs based on it.
    /// Also drops every run's checkpoints of that worktree: its path is reused, so restoring
    /// one later could only damage the next worktree there. Checkpoints the run took in other
    /// directories stay.
    pub fn clear_worktree(&self, run_id: &str) -> Result<(), StoreError> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let updated_at_ms = now_ms();
        let worktree_path: Option<String> = tx
            .query_row(
                "SELECT worktree_path FROM runs WHERE id = ?1",
                params![run_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        let changed = tx.execute(
            r#"
            UPDATE runs
            SET last_exec_dir = COALESCE(last_exec_dir, worktree_path),
                worktree_path = NULL,
                branch_name = NULL,
                base_branch = NULL,
                updated_at_ms = ?2
            WHERE id = ?1
            "#,
            params![run_id, updated_at_ms],
        )?;
        if changed == 0 {
            return Err(StoreError::RunNotFound(run_id.to_owned()));
        }
        let deleted = match worktree_path {
            Some(dir) => delete_checkpoints_in(&tx, Path::new(&dir))?,
            None => Vec::new(),
        };
        tx.commit()?;
        drop(conn);
        delete_checkpoint_refs(&deleted);
        Ok(())
    }

    /// Updates a run's status and optional summary/error fields.
    pub fn update_run_status(
        &self,
        run_id: &str,
        status: RunStatus,
        summary: Option<&str>,
        error: Option<&str>,
    ) -> Result<(), StoreError> {
        let conn = self.lock_conn()?;
        let updated_at_ms = now_ms();
        let changed = conn.execute(
            r#"
            UPDATE runs
            SET status = ?2,
                updated_at_ms = ?3,
                summary = COALESCE(?4, summary),
                error = CASE
                    WHEN ?2 IN ('running', 'ready_for_merge', 'completed') AND ?5 IS NULL THEN NULL
                    ELSE COALESCE(?5, error)
                END
            WHERE id = ?1
            "#,
            params![run_id, status.as_str(), updated_at_ms, summary, error],
        )?;
        if changed == 0 {
            return Err(StoreError::RunNotFound(run_id.to_owned()));
        }
        ends::follow_status(&conn, run_id, status, error)?;
        if summary.is_some() {
            refresh_run_fts_by_id(&conn, run_id);
        }
        Ok(())
    }

    /// Like [`update_run_status`](Self::update_run_status) but only applies lifecycle-valid
    /// transitions, checking the stored status under the same connection lock.
    ///
    /// Re-applying the current status is a no-op, so repeated merges stay idempotent.
    pub fn transition_run_status(
        &self,
        run_id: &str,
        to: RunStatus,
        summary: Option<&str>,
        error: Option<&str>,
    ) -> Result<(), StoreError> {
        {
            let conn = self.lock_conn()?;
            let current = get_run_conn(&conn, run_id)?
                .ok_or_else(|| StoreError::RunNotFound(run_id.to_owned()))?
                .status;
            if current == to {
                return Ok(());
            }
            current
                .transition_to(to)
                .map_err(|source| StoreError::InvalidTransition {
                    run_id: run_id.to_owned(),
                    source,
                })?;
        }
        self.update_run_status(run_id, to, summary, error)
    }

    /// Increments token usage counters for an existing run.
    pub fn add_usage(
        &self,
        run_id: &str,
        input_tokens: u64,
        output_tokens: u64,
        cache_read_tokens: u64,
        cache_write_tokens: u64,
    ) -> Result<(), StoreError> {
        self.record_usage(
            run_id,
            None,
            [
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_write_tokens,
            ],
        )
    }

    pub(crate) fn record_usage(
        &self,
        run_id: &str,
        backend: Option<&str>,
        tokens: [u64; 4],
    ) -> Result<(), StoreError> {
        let [input_tokens, output_tokens, cache_read_tokens, cache_write_tokens] = tokens;
        let mut db = self.lock_conn()?;
        let conn = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // A continued legacy run can have a balance before its first timestamped sample.
        conn.execute("INSERT INTO usage_samples SELECT id,provider,created_at_ms,input_tokens,output_tokens,cache_read_tokens,cache_write_tokens FROM runs WHERE id=? AND (input_tokens+output_tokens+cache_read_tokens+cache_write_tokens)>0 AND NOT EXISTS(SELECT 1 FROM usage_samples WHERE run_id=runs.id)",[run_id])?;
        let updated_at_ms = now_ms();
        let changed = conn.execute(
            r#"
            UPDATE runs
            SET input_tokens = input_tokens + ?2,
                output_tokens = output_tokens + ?3,
                cache_read_tokens = cache_read_tokens + ?4,
                cache_write_tokens = cache_write_tokens + ?5,
                updated_at_ms = ?6
            WHERE id = ?1
            "#,
            params![
                run_id,
                input_tokens as i64,
                output_tokens as i64,
                cache_read_tokens as i64,
                cache_write_tokens as i64,
                updated_at_ms
            ],
        )?;
        if changed == 0 {
            return Err(StoreError::RunNotFound(run_id.to_owned()));
        }
        conn.execute(
            "INSERT INTO usage_samples SELECT id,COALESCE(?,provider),?,?,?,?,? FROM runs WHERE id=?",
            params![
                backend,
                updated_at_ms,
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_write_tokens,
                run_id
            ],
        )?;
        conn.commit()?;
        Ok(())
    }

    /// Records how many tokens the latest model request held in context.
    pub(crate) fn set_context_used(
        &self,
        run_id: &str,
        used: Option<u64>,
    ) -> Result<(), StoreError> {
        self.lock_conn()?.execute(
            "UPDATE runs SET context_used = ?2 WHERE id = ?1",
            params![run_id, used],
        )?;
        Ok(())
    }

    /// Persists the provider session id for later continuation (`--resume` / `--session`).
    pub fn set_session_id(&self, run_id: &str, session_id: &str) -> Result<(), StoreError> {
        let conn = self.lock_conn()?;
        let updated_at_ms = now_ms();
        let changed = conn.execute(
            "UPDATE runs SET session_id = ?2, updated_at_ms = ?3 WHERE id = ?1",
            params![run_id, session_id, updated_at_ms],
        )?;
        if changed == 0 {
            return Err(StoreError::RunNotFound(run_id.to_owned()));
        }
        Ok(())
    }

    /// Clears the provider session id on a run (e.g., after `/rewind`).
    pub fn clear_run_session_id(&self, run_id: &str) -> Result<(), StoreError> {
        let conn = self.lock_conn()?;
        let updated_at_ms = now_ms();
        let changed = conn.execute(
            "UPDATE runs SET session_id = NULL, context_used = NULL, updated_at_ms = ?2 WHERE id = ?1",
            params![run_id, updated_at_ms],
        )?;
        if changed == 0 {
            return Err(StoreError::RunNotFound(run_id.to_owned()));
        }
        Ok(())
    }

    /// Saves compacted context digest and clears `session_id` so the next turn starts fresh.
    pub fn set_compacted_context(&self, run_id: &str, summary: &str) -> Result<(), StoreError> {
        let conn = self.lock_conn()?;
        let updated_at_ms = now_ms();
        let changed = conn.execute(
            "UPDATE runs SET compacted_context = ?2, session_id = NULL, context_used = NULL, updated_at_ms = ?3 WHERE id = ?1",
            params![run_id, summary, updated_at_ms],
        )?;
        if changed == 0 {
            return Err(StoreError::RunNotFound(run_id.to_owned()));
        }
        Ok(())
    }

    /// Switches a run to a new provider backend in one atomic update.
    ///
    /// The compacted digest replaces `compacted_context` and `session_id` is cleared because
    /// the stored id belongs to the previous backend's CLI and must never be resumed by the
    /// new one.
    pub fn switch_run_backend(
        &self,
        run_id: &str,
        provider: ProviderId,
        compacted_context: &str,
    ) -> Result<(), StoreError> {
        let conn = self.lock_conn()?;
        let updated_at_ms = now_ms();
        let changed = conn.execute(
            r#"
            UPDATE runs
            SET provider = ?2,
                compacted_context = ?3,
                session_id = NULL,
                context_used = NULL,
                updated_at_ms = ?4
            WHERE id = ?1
            "#,
            params![run_id, provider.name(), compacted_context, updated_at_ms],
        )?;
        if changed == 0 {
            return Err(StoreError::RunNotFound(run_id.to_owned()));
        }
        Ok(())
    }

    /// Records or clears the active OS process ID for a direct CLI run.
    /// When `pid` is `Some`, also updates `heartbeat_at_ms = now_ms()`.
    pub fn set_run_pid(&self, run_id: &str, pid: Option<u32>) -> Result<(), StoreError> {
        let conn = self.lock_conn()?;
        let now = now_ms();
        let changed = match pid {
            Some(p) => conn.execute(
                "UPDATE runs SET pid = ?2, heartbeat_at_ms = ?3, updated_at_ms = ?3 WHERE id = ?1",
                params![run_id, i64::from(p), now],
            )?,
            None => conn.execute(
                "UPDATE runs SET pid = NULL, updated_at_ms = ?2 WHERE id = ?1",
                params![run_id, now],
            )?,
        };
        if changed == 0 {
            return Err(StoreError::RunNotFound(run_id.to_owned()));
        }
        Ok(())
    }

    /// Updates `heartbeat_at_ms` for an active run to prove liveness.
    pub fn touch_run_heartbeat(&self, run_id: &str) -> Result<(), StoreError> {
        let conn = self.lock_conn()?;
        let now = now_ms();
        let changed = conn.execute(
            "UPDATE runs SET heartbeat_at_ms = ?2, updated_at_ms = ?2 WHERE id = ?1",
            params![run_id, now],
        )?;
        if changed == 0 {
            return Err(StoreError::RunNotFound(run_id.to_owned()));
        }
        Ok(())
    }

    /// Fetches the recorded OS process ID for a run, if any.
    pub fn get_run_pid(&self, run_id: &str) -> Result<Option<u32>, StoreError> {
        let conn = self.lock_conn()?;
        let pid_opt: Option<Option<i64>> = conn
            .query_row(
                "SELECT pid FROM runs WHERE id = ?1",
                params![run_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(pid_opt.flatten().and_then(|p| u32::try_from(p).ok()))
    }

    /// Whether a turn of `run_id` is under way in a live process.
    pub fn is_run_working(&self, run_id: &str) -> Result<bool, StoreError> {
        let conn = self.lock_conn()?;
        let cutoff = now_ms() - crate::engine::DEFAULT_STALE_HEARTBEAT_MS;
        let pid: Option<u32> = conn
            .query_row(
                "SELECT pid FROM runs WHERE id = ?1 AND pid IS NOT NULL AND heartbeat_at_ms >= ?2",
                params![run_id, cutoff],
                |row| row.get(0),
            )
            .optional()?;
        Ok(pid.is_some_and(crate::process::is_process_alive))
    }

    /// Remembers that the user stopped the run, before the run itself has noticed. It may never
    /// do so, when Dingo is closed right after.
    pub fn note_cancel(&self, run_id: &str) -> Result<(), StoreError> {
        self.lock_conn()?.execute(
            "UPDATE runs SET error = 'cancelled by user'
             WHERE id = ?1 AND status IN ('queued', 'running', 'verifying', 'reviewing')",
            [run_id],
        )?;
        self.note_stopped_by(run_id, ends::StoppedBy::User)
    }

    /// When the run last showed that it was working.
    pub fn last_heartbeat(&self, run_id: &str) -> Result<Option<i64>, StoreError> {
        let conn = self.lock_conn()?;
        Ok(conn
            .query_row(
                "SELECT heartbeat_at_ms FROM runs WHERE id = ?1",
                [run_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten())
    }

    /// Recovers direct CLI runs stuck in active non-terminal statuses (`running`, `verifying`,
    /// `reviewing`) whose recorded process is no longer alive or whose heartbeat is older than
    /// `stale_heartbeat_ms`. Marks each recovered run `failed`, appends a crash recovery event,
    /// and returns the recovered run IDs.
    pub fn recover_stale_direct_runs(
        &self,
        stale_heartbeat_ms: i64,
    ) -> Result<Vec<String>, StoreError> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = now_ms();
        let cutoff = now.saturating_sub(stale_heartbeat_ms.max(0));

        let candidates: Vec<(String, Option<i64>, Option<i64>)> = {
            let mut stmt = tx.prepare(
                r#"
                SELECT id, pid, heartbeat_at_ms
                FROM runs
                WHERE status IN ('running', 'verifying', 'reviewing')
                  AND (pid IS NOT NULL OR heartbeat_at_ms IS NOT NULL)
                ORDER BY created_at_ms ASC, rowid ASC
                "#,
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<i64>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                ))
            })?;
            let mut items = Vec::new();
            for row in rows {
                items.push(row?);
            }
            items
        };

        let last_daemon = self.data_dir().and_then(crate::orphans::last_daemon);
        let mut recovered = Vec::new();
        for (run_id, pid_opt, heartbeat_opt) in candidates {
            let pid_u32 = pid_opt.and_then(|p| u32::try_from(p).ok());
            let dead_pid = pid_u32.is_some_and(|pid| !crate::process::is_process_alive(pid));
            let stale_hb = heartbeat_opt.is_some_and(|hb| hb < cutoff);
            if !dead_pid && !stale_hb {
                continue;
            }

            let reason = if dead_pid {
                format!(
                    "crash recovery: direct CLI process (pid {}) is no longer alive",
                    pid_u32.unwrap_or(0)
                )
            } else {
                format!(
                    "crash recovery: run heartbeat expired (stale > {}ms)",
                    stale_heartbeat_ms
                )
            };

            tx.execute(
                r#"
                UPDATE runs
                SET status = 'failed',
                    error = COALESCE(error, ?2),
                    pid = NULL,
                    updated_at_ms = ?3
                WHERE id = ?1
                "#,
                params![run_id, reason, now],
            )?;
            let by = if dead_pid && pid_u32 == last_daemon {
                ends::StoppedBy::DaemonShutdown
            } else {
                ends::StoppedBy::Unknown
            };
            ends::lost(&tx, &run_id, by)?;
            append_event_conn(
                &tx,
                &run_id,
                0,
                "system",
                &AgentEvent::Failed { message: reason },
            )?;
            recovered.push(run_id);
        }

        tx.commit()?;
        Ok(recovered)
    }

    /// Marks `queued` runs `failed` that no live process has, when nothing has touched them for
    /// `stale_ms`: the process that was to start them is gone. Returns their ids.
    pub fn recover_unstarted_runs(&self, stale_ms: i64) -> Result<Vec<String>, StoreError> {
        const NEVER_STARTED: &str =
            "crash recovery: the process that was to start this run is gone";
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = now_ms();
        let untouched: Vec<(String, Option<u32>)> = tx
            .prepare("SELECT id, pid FROM runs WHERE status = 'queued' AND updated_at_ms < ?1")?
            .query_map([now.saturating_sub(stale_ms)], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<Result<_, _>>()?;
        let mut recovered = Vec::new();
        for (run_id, pid) in untouched {
            if pid.is_some_and(crate::process::is_process_alive) {
                continue;
            }
            tx.execute(
                "UPDATE runs SET status = 'failed', error = COALESCE(error, ?2), pid = NULL,
                    updated_at_ms = ?3 WHERE id = ?1",
                params![run_id, NEVER_STARTED, now],
            )?;
            ends::lost(&tx, &run_id, ends::StoppedBy::Unknown)?;
            let message = NEVER_STARTED.to_owned();
            append_event_conn(&tx, &run_id, 0, "system", &AgentEvent::Failed { message })?;
            recovered.push(run_id);
        }
        tx.commit()?;
        Ok(recovered)
    }

    /// Persists or updates the serialized conversation message history for `(run_id, role)`.
    pub fn save_conversation_history(
        &self,
        run_id: &str,
        role: &str,
        messages_json: &str,
    ) -> Result<(), StoreError> {
        let conn = self.lock_conn()?;
        let updated_at_ms = now_ms();
        conn.execute(
            r#"
            INSERT INTO run_conversations (run_id, role, messages_json, updated_at_ms)
            VALUES (?1, ?2, ?3, ?4)
            ON CONFLICT(run_id, role) DO UPDATE SET
                messages_json = excluded.messages_json,
                updated_at_ms = excluded.updated_at_ms
            "#,
            params![run_id, role, messages_json, updated_at_ms],
        )?;
        Ok(())
    }

    /// Loads the serialized conversation message history for `(run_id, role)`, if persisted.
    pub fn load_conversation_history(
        &self,
        run_id: &str,
        role: &str,
    ) -> Result<Option<String>, StoreError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(
            "SELECT messages_json FROM run_conversations WHERE run_id = ?1 AND role = ?2",
        )?;
        let raw: Option<String> = stmt
            .query_row(params![run_id, role], |row| row.get(0))
            .optional()?;
        Ok(raw)
    }

    /// Clears all persisted conversation message histories for `run_id`.
    pub fn clear_conversation_history(&self, run_id: &str) -> Result<(), StoreError> {
        let conn = self.lock_conn()?;
        conn.execute(
            "DELETE FROM run_conversations WHERE run_id = ?1",
            params![run_id],
        )?;
        Ok(())
    }

    /// Returns the next free event sequence number for a run (for continuation runs).
    pub fn next_event_seq(&self, run_id: &str) -> Result<i64, StoreError> {
        let conn = self.lock_conn()?;
        let mut stmt =
            conn.prepare("SELECT COALESCE(MAX(seq), -1) + 1 FROM events WHERE run_id = ?1")?;
        let seq: i64 = stmt.query_row(params![run_id], |row| row.get(0))?;
        Ok(seq)
    }

    /// Appends a normalized [`AgentEvent`] to the `events` table with its source `role`.
    /// Sequence numbers are assigned monotonically per `run_id` inside SQLite.
    pub fn append_event(
        &self,
        run_id: &str,
        seq: i64,
        role: &str,
        event: &AgentEvent,
    ) -> Result<(), StoreError> {
        let conn = self.lock_conn()?;
        append_event_conn(&conn, run_id, seq, role, event)
    }

    /// Puts a message of the user into the chat.
    pub fn append_user_message(
        &self,
        run_id: &str,
        seq: i64,
        message: &Accepted,
    ) -> Result<(), StoreError> {
        self.append_written(run_id, seq, message.text(), message.written_ms())
    }

    /// The same for text that has been accepted before. `written_ms` is when the user wrote it,
    /// which is earlier than now for a message that had to wait.
    pub(crate) fn append_written(
        &self,
        run_id: &str,
        _seq: i64,
        text: &str,
        written_ms: Option<i64>,
    ) -> Result<(), StoreError> {
        let text = text.to_owned();
        let conn = self.lock_conn()?;
        let event = AgentEvent::TextDelta { text };
        insert_event_conn(&conn, run_id, "user", &event, written_ms)
    }

    /// Preserve raw events for audit, but atomically advance the active transcript and set
    /// aside any provider state that contains the abandoned suffix.
    pub(crate) fn record_message_rewind(
        &self,
        run_id: &str,
        last_seq: i64,
        context: &str,
        marker: &str,
        turn: u32,
    ) -> Result<(), StoreError> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT OR REPLACE INTO taken_back
             SELECT id, ?2, ?3, provider, last_exec_dir, session_id, context_used, compacted_context, summary, error,
                (SELECT json_group_object(role, messages_json) FROM run_conversations WHERE run_id=?1)
             FROM runs WHERE id=?1",
            params![run_id, last_seq + 1, turn],
        )?;
        let changed = tx.execute(
            "UPDATE runs SET session_id=NULL, context_used=NULL, compacted_context=NULLIF(?2,''), summary=NULL, error=NULL, updated_at_ms=?3
             WHERE id=?1 AND (SELECT COALESCE(MAX(seq),-1) FROM events WHERE run_id=?1)=?4",
            params![run_id,context,now_ms(),last_seq])?;
        if changed != 1 {
            return Err(StoreError::InvalidData(
                "Something new came into this chat. Read it, then try again.".into(),
            ));
        }
        tx.execute("DELETE FROM run_conversations WHERE run_id=?1", [run_id])?;
        // Only the newest undo can be undone.
        tx.execute(
            "DELETE FROM taken_back WHERE run_id=?1 AND seq<>?2",
            params![run_id, last_seq + 1],
        )?;
        end_transcript(tx, run_id, last_seq + 1, marker, turn)
    }

    /// Takes back [`Self::record_message_rewind`], which wrote the event `marker`: the messages
    /// count again, and the agent goes on in the session it had. Only the provider that issued a
    /// session can go on with it, and only in the same directory; when either has changed since,
    /// the agent gets `digest` instead. `false` when the messages are gone.
    pub(crate) fn record_messages_back(
        &self,
        run_id: &str,
        marker: i64,
        last_seq: i64,
        digest: &str,
    ) -> Result<bool, StoreError> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let found: Option<(u32, bool)> = tx
            .query_row(
                "SELECT kept.turn, kept.provider = runs.provider AND kept.exec_dir IS runs.last_exec_dir
                 FROM taken_back AS kept JOIN runs ON runs.id = kept.run_id
                 WHERE kept.run_id=?1 AND kept.seq=?2
                 AND (SELECT COALESCE(MAX(seq),-1) FROM events WHERE run_id=?1)=?3",
                params![run_id, marker, last_seq],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((turn, same_session)) = found else {
            return Ok(false);
        };
        tx.execute(
            "UPDATE runs SET (session_id, context_used, compacted_context, summary, error) =
                (SELECT iif(?3, session_id, NULL), iif(?3, context_used, NULL),
                    iif(?3, compacted_context, NULLIF(?4, '')), summary, error
                 FROM taken_back WHERE run_id=?1),
                updated_at_ms=?2
             WHERE id=?1",
            params![run_id, now_ms(), same_session, digest],
        )?;
        tx.execute("DELETE FROM run_conversations WHERE run_id=?1", [run_id])?;
        tx.execute(
            "INSERT INTO run_conversations (run_id, role, messages_json, updated_at_ms)
             SELECT ?1, kept.key, kept.value, ?2
             FROM taken_back, json_each(taken_back.conversations) AS kept
             WHERE taken_back.run_id=?1 AND ?3",
            params![run_id, now_ms(), same_session],
        )?;
        tx.execute("DELETE FROM taken_back WHERE run_id=?1", [run_id])?;
        let mark = format!("{}{marker}]", crate::engine::BROUGHT_BACK);
        end_transcript(tx, run_id, last_seq + 1, &mark, turn)?;
        Ok(true)
    }

    /// Persists the result of a deterministic verification command.
    pub fn record_verification(
        &self,
        run_id: &str,
        result: &VerificationResult,
    ) -> Result<(), StoreError> {
        let conn = self.lock_conn()?;
        let created_at_ms = now_ms();
        conn.execute(
            r#"
            INSERT INTO verifications (run_id, command, exit_code, stdout, stderr, created_at_ms)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            "#,
            params![
                run_id,
                result.command,
                result.exit_code,
                result.stdout,
                result.stderr,
                created_at_ms
            ],
        )?;
        Ok(())
    }

    /// Fetches a single run by exact ID.
    pub fn get_run(&self, run_id: &str) -> Result<Option<RunRecord>, StoreError> {
        let conn = self.lock_conn()?;
        get_run_conn(&conn, run_id)
    }

    /// Generates the next unused callsign for a newly created run.
    pub fn next_callsign(&self, seed: &str) -> Result<String, StoreError> {
        let conn = self.lock_conn()?;
        next_callsign_conn(&conn, seed)
    }

    /// Renames a run (found by ID, prefix, or existing callsign) to a unique display name.
    pub fn rename_run(&self, id_or_name: &str, new_name: &str) -> Result<RunRecord, StoreError> {
        let accepted = self.accept_for(id_or_name, new_name)?;
        let trimmed = accepted.trim();
        if trimmed.is_empty()
            || trimmed.chars().count() > 32
            || trimmed.chars().any(char::is_control)
        {
            return Err(StoreError::InvalidData(
                "callsign must be 1-32 non-control characters".to_owned(),
            ));
        }

        let conn = self.lock_conn()?;
        let target = find_run_by_prefix_conn(&conn, id_or_name)?
            .ok_or_else(|| StoreError::RunNotFound(id_or_name.to_owned()))?;

        let mut conflict_stmt = conn.prepare(
            "SELECT COUNT(*) FROM runs WHERE LOWER(COALESCE(name, '')) = LOWER(?1) AND id != ?2",
        )?;
        let conflicts: i64 = conflict_stmt.query_row(params![trimmed, target.id], |r| r.get(0))?;
        if conflicts > 0 {
            return Err(StoreError::InvalidData(format!(
                "callsign '{trimmed}' is already in use"
            )));
        }

        let updated_at_ms = now_ms();
        conn.execute(
            "UPDATE runs SET name = ?2, updated_at_ms = ?3 WHERE id = ?1",
            params![target.id, trimmed, updated_at_ms],
        )?;
        refresh_run_fts_by_id(&conn, &target.id);
        get_run_conn(&conn, &target.id)?.ok_or(StoreError::RunNotFound(target.id))
    }

    /// Fetches a run by exact ID, callsign (case-insensitive), or unique ID/callsign prefix.
    pub fn find_run_by_prefix(&self, id_or_prefix: &str) -> Result<Option<RunRecord>, StoreError> {
        let conn = self.lock_conn()?;
        find_run_by_prefix_conn(&conn, id_or_prefix)
    }

    /// Lists the most recent runs ordered by `created_at_ms` descending.
    pub fn list_runs(&self, limit: usize) -> Result<Vec<RunRecord>, StoreError> {
        let conn = self.lock_conn()?;
        let sql = format!(
            "SELECT {RUN_SELECT_COLS} FROM runs ORDER BY created_at_ms DESC, rowid DESC LIMIT ?1"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![limit as i64], map_run_row)?;
        let mut runs = Vec::new();
        for row in rows {
            runs.push(row?);
        }
        Ok(runs)
    }

    /// Every distinct project root with a run on record, the most recently used first.
    pub fn project_roots(&self) -> Result<Vec<PathBuf>, StoreError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(
            "SELECT project_root FROM runs GROUP BY project_root ORDER BY MAX(created_at_ms) DESC",
        )?;
        let roots = stmt.query_map([], |row| row.get::<_, String>(0).map(PathBuf::from))?;
        Ok(roots.collect::<Result<_, _>>()?)
    }

    pub fn workspace_runs(&self, limit: usize) -> Result<Vec<RunRecord>, StoreError> {
        let conn = self.lock_conn()?;
        let sql = format!(
            "SELECT {RUN_SELECT_COLS} FROM runs WHERE COALESCE(trigger,'') NOT IN ('room','room_chat') ORDER BY created_at_ms DESC, rowid DESC LIMIT ?1"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![limit as i64], map_run_row)?;
        let mut runs = Vec::new();
        for row in rows {
            runs.push(row?);
        }
        Ok(runs)
    }

    /// Lists all runs for a project, newest `updated_at_ms` first.
    /// Every run whose work waits to be merged.
    pub fn runs_ready_to_merge(&self) -> Result<Vec<RunRecord>, StoreError> {
        let conn = self.lock_conn()?;
        let sql = format!("SELECT {RUN_SELECT_COLS} FROM runs WHERE status = ?1");
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([RunStatus::ReadyForMerge.as_str()], map_run_row)?;
        rows.map(|row| row.map_err(StoreError::from)).collect()
    }

    pub fn list_runs_for_project(&self, project_root: &Path) -> Result<Vec<RunRecord>, StoreError> {
        let target = canonical_project_key(project_root);
        let conn = self.lock_conn()?;
        let sql =
            format!("SELECT {RUN_SELECT_COLS} FROM runs ORDER BY updated_at_ms DESC, rowid DESC");
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], map_run_row)?;
        let mut runs = Vec::new();
        for row in rows {
            let run = row?;
            if canonical_project_key(&run.project_root) == target {
                runs.push(run);
            }
        }
        Ok(runs)
    }

    /// Lists direct child subagent runs belonging to `parent_run_id`.
    pub fn list_children(&self, parent_run_id: &str) -> Result<Vec<RunRecord>, StoreError> {
        let conn = self.lock_conn()?;
        let sql = format!(
            "SELECT {RUN_SELECT_COLS} FROM runs WHERE parent_run_id = ?1 ORDER BY created_at_ms ASC, rowid ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![parent_run_id], map_run_row)?;
        let mut runs = Vec::new();
        for row in rows {
            runs.push(row?);
        }
        Ok(runs)
    }

    /// Lists all events for a run in sequence order.
    pub(crate) fn count_sessions_since(
        &self,
        since_ms: i64,
        project: Option<&str>,
    ) -> Result<u64, StoreError> {
        let count = self.lock_conn()?.query_row(
            "SELECT COUNT(*) FROM runs WHERE updated_at_ms>=?1 AND (?2 IS NULL OR project_root=?2)",
            params![since_ms, project],
            |r| r.get(0),
        )?;
        Ok(count)
    }

    /// Hands `each` the recorded tool calls that can have loaded a skill or asked an MCP
    /// server. SQLite picks them, since most calls are neither.
    pub(crate) fn each_skill_or_server_call(
        &self,
        since_ms: i64,
        project: Option<&str>,
        mut each: impl FnMut(&str, i64, &serde_json::Value),
    ) -> Result<(), StoreError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(
            r#"SELECT e.run_id, e.created_at_ms, e.payload_json FROM events e
               WHERE e.run_id IN (SELECT id FROM runs
                     WHERE updated_at_ms>=?1 AND (?2 IS NULL OR project_root=?2))
                 AND e.event_type='tool_call' AND e.created_at_ms>=?1
                 AND (e.payload_json LIKE '%/SKILL.md%' OR e.payload_json LIKE '%"name":"%skill"%'
                      OR e.payload_json LIKE '%"name":"mcp\_%' ESCAPE '\'
                      OR e.payload_json LIKE '%"name":"call\_mcp\_tool"%' ESCAPE '\')"#,
        )?;
        let mut rows = stmt.query(params![since_ms, project])?;
        while let Some(row) = rows.next()? {
            let payload: String = row.get(2)?;
            if let Ok(call) = serde_json::from_str(&payload) {
                each(&row.get::<_, String>(0)?, row.get(1)?, &call);
            }
        }
        Ok(())
    }

    pub fn list_events(&self, run_id: &str) -> Result<Vec<StoredEvent>, StoreError> {
        let conn = self.lock_conn()?;
        list_events_conn(&conn, run_id)
    }

    /// Lists events for `run_id` strictly after `after_seq`, ordered by `seq ASC, id ASC`.
    pub fn list_events_after(
        &self,
        run_id: &str,
        after_seq: i64,
    ) -> Result<Vec<StoredEvent>, StoreError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(
            r#"
            SELECT seq, role, payload_json, created_at_ms
            FROM events
            WHERE run_id = ?1 AND seq > ?2
            ORDER BY seq ASC, id ASC
            "#,
        )?;

        let rows = stmt.query_map(params![run_id, after_seq], |row| {
            let seq: i64 = row.get(0)?;
            let role: String = row.get(1)?;
            let payload_json: String = row.get(2)?;
            let created_at_ms: i64 = row.get(3)?;
            Ok((seq, role, payload_json, created_at_ms))
        })?;

        let mut events = Vec::new();
        for row in rows {
            let (seq, role, payload_json, created_at_ms) = row?;
            let event: AgentEvent = serde_json::from_str(&payload_json)?;
            events.push(StoredEvent {
                seq,
                role,
                event,
                created_at_ms,
            });
        }
        Ok(events)
    }

    /// Lists up to `limit` events older than `before_seq`, ordered by `seq ASC, id ASC`.
    ///
    /// The `limit` window is taken from the newest side of the range so a "load older"
    /// page always ends right below the caller's cursor.
    pub fn list_events_before(
        &self,
        run_id: &str,
        before_seq: i64,
        limit: usize,
    ) -> Result<Vec<StoredEvent>, StoreError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(
            r#"
            SELECT seq, role, payload_json, created_at_ms
            FROM events
            WHERE run_id = ?1 AND seq < ?2
            ORDER BY seq DESC, id DESC
            LIMIT ?3
            "#,
        )?;

        let rows = stmt.query_map(params![run_id, before_seq, limit as i64], |row| {
            let seq: i64 = row.get(0)?;
            let role: String = row.get(1)?;
            let payload_json: String = row.get(2)?;
            let created_at_ms: i64 = row.get(3)?;
            Ok((seq, role, payload_json, created_at_ms))
        })?;

        let mut events = Vec::new();
        for row in rows {
            let (seq, role, payload_json, created_at_ms) = row?;
            let event: AgentEvent = serde_json::from_str(&payload_json)?;
            events.push(StoredEvent {
                seq,
                role,
                event,
                created_at_ms,
            });
        }
        events.reverse();
        Ok(events)
    }

    /// Inserts or refreshes a persisted runtime request.
    ///
    /// A repeated id keeps the original status when it is already terminal, so a late
    /// replay of the same approval prompt cannot resurrect a resolved request.
    pub fn insert_runtime_request(&self, req: &RuntimeRequestRecord) -> Result<(), StoreError> {
        let conn = self.lock_conn()?;
        conn.execute(
            r#"
            INSERT INTO runtime_requests (
                id, run_id, kind, tool_name, summary, response_capability, status,
                created_at_ms, resolved_at_ms
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
            ON CONFLICT(id) DO UPDATE SET
                response_capability = excluded.response_capability,
                summary = excluded.summary,
                tool_name = excluded.tool_name
            WHERE runtime_requests.status = 'pending'
            "#,
            params![
                req.id,
                req.run_id,
                req.kind,
                req.tool_name,
                req.summary,
                req.response_capability.as_str(),
                req.status.as_str(),
                req.created_at_ms,
                req.resolved_at_ms,
            ],
        )?;
        Ok(())
    }

    /// Sets the terminal status of a persisted runtime request.
    pub fn resolve_runtime_request(
        &self,
        id: &str,
        status: RuntimeRequestStatus,
        resolved_at_ms: i64,
    ) -> Result<(), StoreError> {
        if !status.is_terminal() {
            return Err(StoreError::InvalidData(format!(
                "runtime request '{id}' cannot be resolved to '{}'",
                status.as_str()
            )));
        }
        let conn = self.lock_conn()?;
        let updated = conn.execute(
            r#"
            UPDATE runtime_requests
            SET status = ?2, resolved_at_ms = ?3
            WHERE id = ?1
            "#,
            params![id, status.as_str(), resolved_at_ms],
        )?;
        if updated == 0 {
            return Err(StoreError::InvalidData(format!(
                "runtime request '{id}' not found"
            )));
        }
        Ok(())
    }

    /// Lists persisted runtime requests, newest first.
    ///
    /// `run_id` scopes to one run when provided, and `include_resolved = false` keeps
    /// only still-pending requests.
    pub fn list_runtime_requests(
        &self,
        run_id: Option<&str>,
        include_resolved: bool,
    ) -> Result<Vec<RuntimeRequestRecord>, StoreError> {
        let conn = self.lock_conn()?;
        let mut sql = String::from(
            r#"
            SELECT id, run_id, kind, tool_name, summary, response_capability, status,
                   created_at_ms, resolved_at_ms
            FROM runtime_requests
            WHERE 1 = 1
            "#,
        );
        if run_id.is_some() {
            sql.push_str(" AND run_id = ?1");
        }
        if !include_resolved {
            sql.push_str(" AND status = 'pending'");
        }
        sql.push_str(" ORDER BY created_at_ms DESC, id DESC");

        let mut stmt = conn.prepare(&sql)?;
        let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<RuntimeRequestRecord> {
            let capability_raw: String = row.get(5)?;
            let status_raw: String = row.get(6)?;
            let capability = ResponseCapability::from_str(&capability_raw).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    5,
                    rusqlite::types::Type::Text,
                    Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
                )
            })?;
            let status = RuntimeRequestStatus::from_str(&status_raw).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    6,
                    rusqlite::types::Type::Text,
                    Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
                )
            })?;
            Ok(RuntimeRequestRecord {
                id: row.get(0)?,
                run_id: row.get(1)?,
                kind: row.get(2)?,
                tool_name: row.get(3)?,
                summary: row.get(4)?,
                response_capability: capability,
                status,
                created_at_ms: row.get(7)?,
                resolved_at_ms: row.get(8)?,
            })
        };

        let rows = match run_id {
            Some(id) => stmt.query_map(params![id], map_row)?,
            None => stmt.query_map([], map_row)?,
        };
        let mut requests = Vec::new();
        for row in rows {
            requests.push(row?);
        }
        Ok(requests)
    }

    /// Expires every still-pending `live` request orphaned by a daemon restart.
    ///
    /// The blocked callback behind a `live` request died with the old process, so the
    /// prompt can never be answered again. Expired records flip to `not_resumable` and
    /// are returned so the daemon can surface them in the run history.
    pub fn expire_orphaned_runtime_requests(
        &self,
        now_ms: i64,
    ) -> Result<Vec<RuntimeRequestRecord>, StoreError> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let orphans = {
            let mut stmt = tx.prepare(
                r#"
                SELECT id, run_id, kind, tool_name, summary, created_at_ms
                FROM runtime_requests
                WHERE status = 'pending' AND response_capability = 'live'
                ORDER BY created_at_ms ASC, id ASC
                "#,
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            })?;
            let mut items = Vec::new();
            for row in rows {
                items.push(row?);
            }
            items
        };

        let mut expired = Vec::with_capacity(orphans.len());
        for (id, run_id, kind, tool_name, summary, created_at_ms) in orphans {
            tx.execute(
                r#"
                UPDATE runtime_requests
                SET status = 'expired',
                    response_capability = 'not_resumable',
                    resolved_at_ms = ?2
                WHERE id = ?1
                "#,
                params![id, now_ms],
            )?;
            expired.push(RuntimeRequestRecord {
                id,
                run_id,
                kind,
                tool_name,
                summary,
                response_capability: ResponseCapability::NotResumable,
                status: RuntimeRequestStatus::Expired,
                created_at_ms,
                resolved_at_ms: Some(now_ms),
            });
        }
        tx.commit()?;
        Ok(expired)
    }

    /// Lists all verification results recorded for a run.
    pub fn list_verifications(&self, run_id: &str) -> Result<Vec<VerificationResult>, StoreError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(
            r#"
            SELECT command, exit_code, stdout, stderr
            FROM verifications
            WHERE run_id = ?1
            ORDER BY id ASC
            "#,
        )?;

        let rows = stmt.query_map(params![run_id], |row| {
            let command: String = row.get(0)?;
            let exit_code: i32 = row.get(1)?;
            let stdout: String = row.get(2)?;
            let stderr: String = row.get(3)?;
            Ok(VerificationResult {
                command,
                exit_code,
                stdout,
                stderr,
                passed: exit_code == 0,
                not_run: exit_code == VerificationResult::NOT_RUN_EXIT_CODE,
            })
        })?;

        let mut results = Vec::new();
        for row in rows {
            results.push(row?);
        }
        Ok(results)
    }

    /// Persists the checkpoint of a turn. `start_sha` is the snapshot of the files before it,
    /// if there is one.
    pub fn record_checkpoint(
        &self,
        run_id: &str,
        turn_seq: u32,
        ref_name: &str,
        start_sha: Option<&str>,
        label: &str,
        exec_dir: &Path,
    ) -> Result<CheckpointRecord, StoreError> {
        let conn = self.lock_conn()?;
        let created_at_ms = now_ms();
        conn.execute(
            r#"
            INSERT INTO checkpoints (run_id, turn_seq, ref_name, commit_sha, label, created_at_ms, exec_dir, start_sha)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
            "#,
            params![
                run_id,
                i64::from(turn_seq),
                ref_name,
                NO_COMMIT_FOR_OLD_VERSIONS,
                label,
                created_at_ms,
                exec_dir.to_string_lossy(),
                start_sha
            ],
        )?;
        let id = conn.last_insert_rowid();
        Ok(CheckpointRecord {
            id,
            run_id: run_id.to_owned(),
            turn_seq,
            ref_name: ref_name.to_owned(),
            commit_sha: start_sha.unwrap_or_default().to_owned(),
            label: label.to_owned(),
            created_at_ms,
            exec_dir: Some(exec_dir.to_path_buf()),
            end_sha: None,
            problem: None,
        })
    }

    /// Records the commit that lists what the turn of checkpoint `id` changed, or that the
    /// turn is under way again.
    pub fn set_checkpoint_end(&self, id: i64, end_sha: Option<&str>) -> Result<(), StoreError> {
        self.lock_conn()?.execute(
            "UPDATE checkpoints SET end_sha = ?2 WHERE id = ?1",
            params![id, end_sha],
        )?;
        Ok(())
    }

    /// Records why the turn of checkpoint `id` has no end.
    pub fn set_checkpoint_problem(&self, id: i64, problem: &str) -> Result<(), StoreError> {
        self.lock_conn()?.execute(
            "UPDATE checkpoints SET end_sha = NULL, problem = ?2 WHERE id = ?1",
            params![id, problem],
        )?;
        Ok(())
    }

    /// Every work tree that turns were recorded in.
    pub fn checkpoint_dirs(&self) -> Result<Vec<PathBuf>, StoreError> {
        let conn = self.lock_conn()?;
        let mut stmt =
            conn.prepare("SELECT DISTINCT exec_dir FROM checkpoints WHERE exec_dir IS NOT NULL")?;
        let dirs = stmt.query_map([], |row| Ok(PathBuf::from(row.get::<_, String>(0)?)))?;
        dirs.collect::<Result<_, _>>().map_err(Into::into)
    }

    /// Lists recorded git checkpoints for `run_id`, newest first (`id DESC`).
    pub fn list_checkpoints(&self, run_id: &str) -> Result<Vec<CheckpointRecord>, StoreError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(
            r#"
            SELECT id, run_id, turn_seq, ref_name, COALESCE(start_sha, ''), label, created_at_ms,
                   exec_dir, end_sha, problem
            FROM checkpoints
            WHERE run_id = ?1
            ORDER BY id DESC
            "#,
        )?;
        let rows = stmt.query_map(params![run_id], |row| {
            let turn_seq_raw: i64 = row.get(2)?;
            Ok(CheckpointRecord {
                id: row.get(0)?,
                run_id: row.get(1)?,
                turn_seq: u32::try_from(turn_seq_raw).unwrap_or(0),
                ref_name: row.get(3)?,
                commit_sha: row.get(4)?,
                label: row.get(5)?,
                created_at_ms: row.get(6)?,
                exec_dir: row.get::<_, Option<String>>(7)?.map(PathBuf::from),
                end_sha: row.get(8)?,
                problem: row.get(9)?,
            })
        })?;

        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Deletes checkpoints from `min_id_inclusive` upward after rewinding past them.
    pub fn delete_checkpoints_since(
        &self,
        run_id: &str,
        min_id_inclusive: i64,
    ) -> Result<(), StoreError> {
        let conn = self.lock_conn()?;
        let deleted = delete_checkpoints_where(
            &conn,
            "run_id = ?1 AND id >= ?2",
            params![run_id, min_id_inclusive],
        )?;
        drop(conn);
        delete_checkpoint_refs(&deleted);
        Ok(())
    }

    /// Deletes every run's checkpoints of a worktree that was removed.
    pub fn delete_checkpoints_in_dir(&self, dir: &Path) -> Result<(), StoreError> {
        let conn = self.lock_conn()?;
        let deleted = delete_checkpoints_in(&conn, dir)?;
        drop(conn);
        delete_checkpoint_refs(&deleted);
        Ok(())
    }

    /// Searches runs by id, prompt, role, summary, or serialized event payloads (newest first).
    /// Queries FTS5 (`runs_fts` and `events_fts`) first and falls back cleanly to `LIKE`.
    pub fn search_runs(&self, query: &str, limit: usize) -> Result<Vec<RunRecord>, StoreError> {
        let conn = self.lock_conn()?;
        let cap = i64::try_from(limit.max(1)).unwrap_or(50);
        let trimmed = query.trim();
        let mut out = Vec::new();
        if trimmed.is_empty() {
            let sql =
                format!("SELECT {RUN_SELECT_COLS} FROM runs ORDER BY updated_at_ms DESC LIMIT ?1");
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(params![cap], map_run_row)?;
            for row in rows {
                out.push(row?);
            }
            return Ok(out);
        }

        if let Some(fts_query) = build_fts_match_query(trimmed) {
            let fts_sql = format!(
                "SELECT {RUN_SELECT_COLS} FROM runs
                 WHERE id IN (
                     SELECT run_id FROM runs_fts WHERE runs_fts MATCH ?1
                     UNION
                     SELECT run_id FROM events_fts WHERE events_fts MATCH ?1
                 )
                 ORDER BY updated_at_ms DESC
                 LIMIT ?2"
            );
            let fts_res = conn.prepare(&fts_sql).and_then(|mut stmt| {
                let rows = stmt.query_map(params![fts_query, cap], map_run_row)?;
                rows.collect::<Result<Vec<_>, _>>()
            });
            if let Ok(hits) = fts_res {
                if !hits.is_empty() {
                    return Ok(hits);
                }
            }
        }

        let escaped = trimmed
            .to_ascii_lowercase()
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let pattern = format!("%{escaped}%");
        let sql = format!(
            "SELECT {RUN_SELECT_COLS} FROM runs
             WHERE LOWER(id) LIKE ?1 ESCAPE '\\'
                OR LOWER(COALESCE(name, '')) LIKE ?1 ESCAPE '\\'
                OR LOWER(prompt) LIKE ?1 ESCAPE '\\'
                OR LOWER(role_name) LIKE ?1 ESCAPE '\\'
                OR LOWER(COALESCE(summary, '')) LIKE ?1 ESCAPE '\\'
                OR EXISTS (
                    SELECT 1 FROM events e
                    WHERE e.run_id = runs.id AND e.event_type != 'thinking'
                      AND LOWER(e.payload_json) LIKE ?1 ESCAPE '\\'
                )
             ORDER BY updated_at_ms DESC
             LIMIT ?2"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![pattern, cap], map_run_row)?;
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Forks a run record and copies its persisted event history into a new independent run
    /// inside an explicit SQLite transaction.
    pub fn fork_run(
        &self,
        source_run_id_or_prefix: &str,
        new_prompt: Option<&str>,
    ) -> Result<RunRecord, StoreError> {
        let new_prompt = new_prompt
            .map(|prompt| self.accept_for(source_run_id_or_prefix, prompt))
            .transpose()?;
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let source = find_run_by_prefix_conn(&tx, source_run_id_or_prefix)?
            .ok_or_else(|| StoreError::RunNotFound(source_run_id_or_prefix.to_owned()))?;
        let events = list_events_conn(&tx, &source.id)?;
        let now = now_ms();
        let new_id = uuid::Uuid::new_v4().to_string();
        let forked_name = next_callsign_conn(&tx, &new_id)?;

        let short_src = &source.id[..source.id.len().min(8)];
        let compacted_context = if let Some(existing) = source.compacted_context.as_ref() {
            Some(existing.clone())
        } else {
            Some(summarize_events_for_fork(&source, &events))
        };

        let forked = RunRecord {
            routing: source.routing.clone(),
            bot_id: source.bot_id.clone(),
            bot_revision_id: source.bot_revision_id,
            project_id: source.project_id,
            trigger: source.trigger.clone(),
            id: new_id,
            parent_run_id: None,
            role_name: source.role_name.clone(),
            project_root: source.project_root.clone(),
            prompt: new_prompt
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&source.prompt)
                .to_owned(),
            provider: source.provider,
            watchdog: source.watchdog,
            status: RunStatus::Completed,
            merge_policy: source.merge_policy,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            session_id: None,
            compacted_context,
            context_used: None,
            end: None,
            waits_until_ms: None,
            created_at_ms: now,
            updated_at_ms: now,
            summary: Some(format!("Forked from {short_src}")),
            error: None,
            worktree_path: None,
            branch_name: None,
            base_branch: None,
            name: Some(forked_name),
        };

        insert_run_conn(&tx, &forked)?;
        for ev in &events {
            append_event_conn(&tx, &forked.id, ev.seq, &ev.role, &ev.event)?;
        }
        tx.commit()?;
        Ok(forked)
    }

    /// Deletes a run (by exact id or unique prefix) and all associated rows (events, FTS entries,
    /// verifications, checkpoints, todos, conversation history) and cleans orphaned child links
    /// inside an explicit SQLite transaction.
    pub fn delete_run(&self, run_id: &str) -> Result<(), StoreError> {
        let left = self.delete_run_rows(run_id)?;
        self.clean_up_deleted_runs(&left);
        Ok(())
    }

    /// The quick part of [`Self::delete_run`]: afterwards the run is gone for every reader. What
    /// it returns is for [`Self::clean_up_deleted_runs`], which can take seconds.
    pub fn delete_run_rows(&self, run_id: &str) -> Result<Vec<DeletedCheckpoint>, StoreError> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let target = find_run_by_prefix_conn(&tx, run_id)?
            .ok_or_else(|| StoreError::RunNotFound(run_id.to_owned()))?;

        // Not covered by FK cascades.
        let _ = tx.execute("DELETE FROM runs_fts WHERE run_id = ?1", params![target.id]);

        // Delete associated auxiliary rows explicitly.
        tx.execute("DELETE FROM events WHERE run_id = ?1", params![target.id])?;
        tx.execute(
            "DELETE FROM verifications WHERE run_id = ?1",
            params![target.id],
        )?;
        let deleted = delete_checkpoints_where(&tx, "run_id = ?1", params![target.id])?;
        tx.execute("DELETE FROM todos WHERE run_id = ?1", params![target.id])?;
        tx.execute(
            "DELETE FROM run_conversations WHERE run_id = ?1",
            params![target.id],
        )?;

        // Clean orphaned child links and memory references so no dangling run_id remains.
        tx.execute(
            "UPDATE runs SET parent_run_id = NULL WHERE parent_run_id = ?1",
            params![target.id],
        )?;
        tx.execute(
            "UPDATE memories SET run_id = NULL WHERE run_id = ?1",
            params![target.id],
        )?;

        tx.execute("DELETE FROM runs WHERE id = ?1", params![target.id])?;
        tx.commit()?;
        Ok(deleted)
    }

    /// Removes the Git refs of deleted checkpoints, and the text of deleted runs from the search
    /// index. Finding that text means reading the whole index, so do it once for many runs. It
    /// also finds what an earlier process left behind when it ended too soon.
    pub fn clean_up_deleted_runs(&self, checkpoints: &[DeletedCheckpoint]) {
        delete_checkpoint_refs(checkpoints);
        // Without FTS5 there is no index.
        let _ = self.remove_deleted_runs_from_search();
    }

    fn remove_deleted_runs_from_search(&self) -> Result<(), StoreError> {
        let mut conn = self.lock_conn()?;
        // Read first, so that other processes can write meanwhile.
        let gone: Vec<(i64, String)> = conn
            .prepare(
                "SELECT rowid, run_id FROM events_fts WHERE run_id NOT IN (SELECT id FROM runs)",
            )?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?;
        if gone.is_empty() {
            return Ok(());
        }
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            // The number of a row that another process deleted can belong to a new row by now.
            let mut delete =
                tx.prepare("DELETE FROM events_fts WHERE rowid = ?1 AND run_id = ?2")?;
            for (row, run_id) in &gone {
                delete.execute(params![row, run_id])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Walks `parent_run_id` links up to the root session ID (with cycle guard).
    pub fn resolve_root_run_id(
        &self,
        run_id_or_prefix: &str,
    ) -> Result<Option<String>, StoreError> {
        let conn = self.lock_conn()?;
        let mut visited = HashSet::new();
        let mut current = match find_run_by_prefix_conn(&conn, run_id_or_prefix)? {
            Some(r) => r,
            None => return Ok(None),
        };
        while visited.insert(current.id.clone()) {
            match current.parent_run_id {
                Some(ref pid) if !pid.trim().is_empty() && pid != &current.id => {
                    if let Some(parent) = get_run_conn(&conn, pid)? {
                        current = parent;
                    } else {
                        break;
                    }
                }
                _ => break,
            }
        }
        Ok(Some(current.id))
    }

    /// Upserts the persistent checklist for `run_id`.
    pub fn set_todos(&self, run_id: &str, items: &[TodoItem]) -> Result<(), StoreError> {
        let conn = self.lock_conn()?;
        let items_json = serde_json::to_string(items)?;
        let updated_at_ms = now_ms();
        conn.execute(
            r#"
            INSERT INTO todos (run_id, items_json, updated_at_ms)
            VALUES (?1, ?2, ?3)
            ON CONFLICT(run_id) DO UPDATE SET
                items_json = excluded.items_json,
                updated_at_ms = excluded.updated_at_ms
            "#,
            params![run_id, items_json, updated_at_ms],
        )?;
        Ok(())
    }

    /// Returns the persistent checklist for `run_id` (empty if none stored yet).
    pub fn get_todos(&self, run_id: &str) -> Result<Vec<TodoItem>, StoreError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare("SELECT items_json FROM todos WHERE run_id = ?1")?;
        let raw: Option<String> = stmt
            .query_row(params![run_id], |row| row.get(0))
            .optional()?;
        match raw {
            Some(json) => Ok(serde_json::from_str(&json)?),
            None => Ok(Vec::new()),
        }
    }

    /// Whether a subagent of `run_id` still works.
    pub fn has_active_children(&self, run_id: &str) -> Result<bool, StoreError> {
        let conn = self.lock_conn()?;
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM runs WHERE parent_run_id = ?1
                 AND status IN ('queued', 'running', 'verifying', 'reviewing', 'waiting'))",
            [run_id],
            |row| row.get(0),
        )?)
    }

    /// Whether any run in any project is queued, running, verifying, or reviewing.
    pub fn has_active_runs(&self) -> Result<bool, StoreError> {
        let conn = self.lock_conn()?;
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM runs WHERE status IN ('queued', 'running', 'verifying', 'reviewing'))",
            [],
            |row| row.get(0),
        )?)
    }

    /// Marks any non-terminal active runs left over from an unclean daemon shutdown as failed,
    /// and clears unconfirmed (`accepted = 0`) follow receipts so a crash mid-dispatch never
    /// permanently locks out retries. A run that another living process works on, such as
    /// `dingo run` in a terminal, is not left over.
    /// `last_daemon` is the process of the daemon before this one, which may still be ending.
    pub fn recover_stale_runs(&self, last_daemon: Option<u32>) -> Result<usize, StoreError> {
        let conn = self.lock_conn()?;
        let updated_at_ms = now_ms();
        let active: Vec<(String, Option<u32>, Option<i64>)> = conn
            .prepare(
                "SELECT id, pid, heartbeat_at_ms FROM runs
                 WHERE status IN ('queued', 'running', 'verifying', 'reviewing')",
            )?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<Result<_, _>>()?;
        let mut count = 0;
        for (id, pid, heartbeat) in active {
            let works_elsewhere = pid.is_some_and(|pid| {
                pid != std::process::id()
                    && Some(pid) != last_daemon
                    && crate::process::is_process_working(pid)
            }) && heartbeat.is_some_and(|beat| {
                updated_at_ms.saturating_sub(beat) < crate::engine::DEFAULT_STALE_HEARTBEAT_MS
            });
            if works_elsewhere {
                continue;
            }
            count += conn.execute(
                r#"
                UPDATE runs
                SET status = 'failed',
                    error = COALESCE(error, 'interrupted by daemon restart'),
                    updated_at_ms = ?1
                WHERE id = ?2
                "#,
                params![updated_at_ms, id],
            )?;
            let by = if pid.is_some() && pid == last_daemon {
                ends::StoppedBy::DaemonShutdown
            } else {
                ends::StoppedBy::Unknown
            };
            ends::lost(&conn, &id, by)?;
        }
        let _ = conn.execute("DELETE FROM follow_receipts WHERE accepted = 0", []);
        Ok(count)
    }

    /// `typed` as the database may have it for a run.
    fn accept_for(&self, id_or_name: &str, typed: &str) -> Result<String, StoreError> {
        let run = self.find_run_by_prefix(id_or_name)?;
        let (Some(data_dir), Some(run)) = (self.data_dir(), run) else {
            return Ok(typed.to_owned());
        };
        let accepted = UserText::from(typed).accept(data_dir, &run.project_root)?;
        Ok(accepted.into_text())
    }

    /// Refuses what other sessions would read, when `folder` belongs to a private session.
    fn refuse_to_keep(&self, folder: &Path, what: &str) -> Result<(), StoreError> {
        let data_dir = self.data_dir();
        let refused = data_dir.map(|data_dir| refuse_to_keep(data_dir, folder, what));
        refused.unwrap_or(Ok(())).map_err(StoreError::InvalidData)
    }

    /// Inserts a persistent project memory entry and updates the FTS index.
    #[allow(clippy::too_many_arguments)]
    pub fn add_memory(
        &self,
        project_root: &Path,
        run_id: Option<&str>,
        kind: MemoryKind,
        title: &str,
        body: &str,
        tags: &[String],
        files: &[String],
        pinned: bool,
    ) -> Result<MemoryEntry, StoreError> {
        self.refuse_to_keep(project_root, "A note")?;
        let conn = self.lock_conn()?;
        add_memory_conn(
            &conn,
            project_root,
            run_id,
            "human",
            kind,
            title,
            body,
            tags,
            files,
            pinned,
        )
    }

    pub(crate) fn add_captured_memory(
        &self,
        run: &RunRecord,
        kind: MemoryKind,
        title: &str,
        body: &str,
        tags: &[String],
    ) -> Result<MemoryEntry, StoreError> {
        let conn = self.lock_conn()?;
        let source = if kind == MemoryKind::Handoff {
            "handoff"
        } else {
            "auto_lesson"
        };
        add_memory_conn(
            &conn,
            &run.project_root,
            Some(&run.id),
            source,
            kind,
            title,
            body,
            tags,
            &[],
            false,
        )
    }

    /// Inserts or updates the latest `handoff` memory for `(project_root, run_id)`.
    pub fn upsert_run_handoff(
        &self,
        project_root: &Path,
        run_id: &str,
        title: &str,
        body: &str,
        tags: &[String],
        files: &[String],
    ) -> Result<MemoryEntry, StoreError> {
        let (title, body) = (&without_secrets(title), &without_secrets(body));
        let conn = self.lock_conn()?;
        let project_key = canonical_project_key(project_root);
        let existing_id: Option<i64> = conn
            .query_row(
                "SELECT id FROM memories WHERE project_root = ?1 AND run_id = ?2 AND kind = 'handoff' ORDER BY id DESC LIMIT 1",
                params![project_key, run_id],
                |row| row.get(0),
            )
            .optional()?;

        if let Some(id) = existing_id {
            let tags_json = serde_json::to_string(tags)?;
            let files_json = serde_json::to_string(files)?;
            let ts = now_ms();
            conn.execute(
                r#"
                UPDATE memories
                SET title = ?2, body = ?3, tags_json = ?4, files_json = ?5, updated_at_ms = ?6,
                    source = 'handoff', bot_id = COALESCE((SELECT bot_id FROM runs WHERE id = memories.run_id), bot_id)
                WHERE id = ?1
                "#,
                params![id, title.trim(), body.trim(), tags_json, files_json, ts],
            )?;
            sync_memory_fts(&conn, id, title.trim(), body.trim(), tags, files);
            return get_memory_conn(&conn, id)?
                .ok_or_else(|| StoreError::InvalidData(format!("updated memory #{id} missing")));
        }

        add_memory_conn(
            &conn,
            project_root,
            Some(run_id),
            "handoff",
            MemoryKind::Handoff,
            title,
            body,
            tags,
            files,
            false,
        )
    }

    /// Fetches a single memory entry by integer ID.
    pub fn get_memory(&self, id: i64) -> Result<Option<MemoryEntry>, StoreError> {
        let conn = self.lock_conn()?;
        get_memory_conn(&conn, id)
    }

    /// Lists project memories ordered by `pinned DESC, updated_at_ms DESC, id DESC`.
    pub fn list_memories(
        &self,
        project_root: &Path,
        kind: Option<MemoryKind>,
        limit: usize,
    ) -> Result<Vec<MemoryEntry>, StoreError> {
        let conn = self.lock_conn()?;
        list_memories_conn(&conn, project_root, kind, limit)
    }

    /// Notes agents carry for a project: everything written on purpose by a person or an
    /// agent, for any bot, including global notes. Run summaries are not notes.
    pub fn list_notes(
        &self,
        project_root: &Path,
        limit: usize,
    ) -> Result<Vec<MemoryEntry>, StoreError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {MEMORY_SELECT_COLS} FROM memories m
             WHERE m.project_root IN ('', ?1) AND {CURATED_MEMORY}
             ORDER BY m.pinned DESC, (m.project_root != '') DESC, m.updated_at_ms DESC, m.id DESC LIMIT ?2"
        ))?;
        let rows = stmt.query_map(
            params![canonical_project_key(project_root), limit],
            map_memory_row,
        )?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub(crate) fn curated_memory_chars(
        &self,
        project_root: &Path,
        replacing_id: Option<i64>,
    ) -> Result<usize, StoreError> {
        let conn = self.lock_conn()?;
        Ok(conn.query_row(
            &format!(
                "SELECT COALESCE(SUM({MEMORY_CHARS}), 0) FROM memories m
                      WHERE m.project_root = ?1 AND m.bot_id IS NULL AND {CURATED_MEMORY} AND m.id IS NOT ?2"
            ),
            params![canonical_project_key(project_root), replacing_id],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn largest_curated_memories(
        &self,
        project_root: &Path,
        replacing_id: Option<i64>,
    ) -> Result<Vec<MemoryEntry>, StoreError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {MEMORY_SELECT_COLS} FROM memories m
             WHERE m.project_root = ?1 AND m.bot_id IS NULL AND {CURATED_MEMORY} AND m.id IS NOT ?2
             ORDER BY {MEMORY_CHARS} DESC, m.updated_at_ms ASC LIMIT 5"
        ))?;
        let rows = stmt.query_map(
            params![canonical_project_key(project_root), replacing_id],
            map_memory_row,
        )?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Searches project memories using FTS5 with sanitized `LIKE` fallback.
    pub fn search_memories(
        &self,
        project_root: &Path,
        query: &str,
        kind: Option<MemoryKind>,
        limit: usize,
    ) -> Result<Vec<MemoryEntry>, StoreError> {
        let conn = self.lock_conn()?;
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return list_memories_conn(&conn, project_root, kind, limit);
        }

        let project_key = canonical_project_key(project_root);
        let limit_i64 = i64::try_from(limit.max(1)).unwrap_or(i64::MAX);

        let kind = kind.map(MemoryKind::as_str);
        if let Some(fts_query) = build_fts_match_query(trimmed) {
            let fts_res = conn
                .prepare(&format!(
                    "SELECT {MEMORY_SELECT_COLS} FROM memories m
                 JOIN memories_fts f ON m.id = f.rowid
                 WHERE m.project_root = ?1 AND (?2 IS NULL OR m.kind = ?2) AND m.source != 'archived' AND memories_fts MATCH ?3
                 ORDER BY m.pinned DESC, bm25(memories_fts), m.updated_at_ms DESC LIMIT ?4"
                ))
                .and_then(|mut stmt| {
                    let rows = stmt.query_map(
                        params![project_key, kind, fts_query, limit_i64],
                        map_memory_row,
                    )?;
                    rows.collect::<Result<Vec<_>, _>>()
                });
            if let Ok(entries) = fts_res {
                if !entries.is_empty() {
                    return Ok(entries);
                }
            }
        }

        let like_pattern = format!("%{}%", trimmed.to_ascii_lowercase());
        let mut stmt = conn.prepare(&format!(
            "SELECT {MEMORY_SELECT_COLS} FROM memories m
             WHERE m.project_root = ?1 AND m.source != 'archived' AND (?2 IS NULL OR m.kind = ?2)
               AND (LOWER(m.title) LIKE ?3 OR LOWER(m.body) LIKE ?3
                    OR LOWER(m.tags_json) LIKE ?3 OR LOWER(m.files_json) LIKE ?3)
             ORDER BY m.pinned DESC, m.updated_at_ms DESC, m.id DESC LIMIT ?4"
        ))?;
        let rows = stmt.query_map(
            params![project_key, kind, like_pattern, limit_i64],
            map_memory_row,
        )?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Updates an existing memory entry in-place (for consolidation/merging) and refreshes FTS.
    #[allow(clippy::too_many_arguments)]
    pub fn update_memory(
        &self,
        id: i64,
        kind: MemoryKind,
        title: &str,
        body: &str,
        tags: &[String],
        files: &[String],
        pinned: bool,
    ) -> Result<Option<MemoryEntry>, StoreError> {
        let (title, body) = (&without_secrets(title), &without_secrets(body));
        let conn = self.lock_conn()?;
        let tags_json = serde_json::to_string(tags)?;
        let files_json = serde_json::to_string(files)?;
        let ts = now_ms();
        let updated = conn.execute(
            r#"
            UPDATE memories
            SET kind = ?2, title = ?3, body = ?4, tags_json = ?5, files_json = ?6, pinned = ?7, updated_at_ms = ?8,
                source = 'human'
            WHERE id = ?1
            "#,
            params![
                id,
                kind.as_str(),
                title.trim(),
                body.trim(),
                tags_json,
                files_json,
                if pinned { 1 } else { 0 },
                ts
            ],
        )?;
        if updated == 0 {
            return Ok(None);
        }
        sync_memory_fts(&conn, id, title.trim(), body.trim(), tags, files);
        get_memory_conn(&conn, id)
    }

    /// Deletes a memory entry by ID and returns `true` if a row was removed.
    pub fn delete_memory(&self, id: i64) -> Result<bool, StoreError> {
        let conn = self.lock_conn()?;
        let deleted = conn.execute("DELETE FROM memories WHERE id = ?1", params![id])?;
        let _ = conn.execute("DELETE FROM memories_fts WHERE rowid = ?1", params![id]);
        Ok(deleted > 0)
    }

    /// Include runs from older versions until their first timestamped sample.
    pub fn local_usage(
        &self,
        since_ms: i64,
    ) -> Result<Vec<(String, crate::quota::LocalWindowStats)>, StoreError> {
        let conn = self.lock_conn()?;
        let mut stmt=conn.prepare("WITH samples AS (
            SELECT run_id,backend,input_tokens,output_tokens,cache_read_tokens FROM usage_samples WHERE observed_ms>=?1
            UNION ALL
            SELECT id,provider,input_tokens,output_tokens,cache_read_tokens FROM runs
            WHERE created_at_ms>=?1 AND NOT EXISTS(SELECT 1 FROM usage_samples WHERE run_id=runs.id))
            SELECT backend,count(DISTINCT run_id),sum(input_tokens),sum(output_tokens),sum(cache_read_tokens)
            FROM samples GROUP BY backend ORDER BY backend")?;
        let rows = stmt.query_map([since_ms], |r| {
            Ok((
                r.get(0)?,
                crate::quota::LocalWindowStats {
                    runs: r.get(1)?,
                    input_tokens: r.get(2)?,
                    output_tokens: r.get(3)?,
                    cache_read_tokens: r.get(4)?,
                },
            ))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Aggregates local run counts and token totals grouped by backend CLI since `since_ms`.
    pub fn usage_by_provider_since(
        &self,
        since_ms: i64,
    ) -> Result<Vec<ProviderUsageRollup>, StoreError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(
            r#"
            SELECT provider, COUNT(*), COALESCE(SUM(input_tokens), 0), COALESCE(SUM(output_tokens), 0), COALESCE(SUM(cache_read_tokens), 0)
            FROM runs
            WHERE created_at_ms >= ?1
            GROUP BY provider
            ORDER BY provider ASC
            "#,
        )?;
        let rows = stmt.query_map(params![since_ms], |row| {
            let provider_str: String = row.get(0)?;
            let runs_i64: i64 = row.get(1)?;
            let input_i64: i64 = row.get(2)?;
            let output_i64: i64 = row.get(3)?;
            let cache_i64: i64 = row.get(4)?;
            Ok((provider_str, runs_i64, input_i64, output_i64, cache_i64))
        })?;

        let mut out = Vec::new();
        for row in rows {
            let (provider_str, runs_i64, input_i64, output_i64, cache_i64) = row?;
            let provider = ProviderId::stored(&provider_str);
            out.push(ProviderUsageRollup {
                provider,
                runs: usize::try_from(runs_i64).unwrap_or(0),
                input_tokens: u64::try_from(input_i64).unwrap_or(0),
                output_tokens: u64::try_from(output_i64).unwrap_or(0),
                cache_read_tokens: u64::try_from(cache_i64).unwrap_or(0),
            });
        }
        Ok(out)
    }
}

impl SqliteStore {
    /// Aggregates local token totals and `tool_call` event counts per backend for `scope`.
    ///
    /// `session_root_id` is required for [`UsageScope::Session`], `project_root` for
    /// [`UsageScope::Project`] and `since_ms` for [`UsageScope::Today`].
    pub fn usage_rollup(
        &self,
        scope: UsageScope,
        session_root_id: Option<&str>,
        project_root: Option<&Path>,
        since_ms: i64,
    ) -> Result<Vec<UsageRow>, StoreError> {
        let conn = self.lock_conn()?;
        let (cte, filter, arg): (&str, &str, String) = match scope {
            UsageScope::Session => (
                "WITH RECURSIVE tree(id) AS (SELECT ?1 UNION SELECT r.id FROM runs r JOIN tree t ON r.parent_run_id = t.id) ",
                "id IN (SELECT id FROM tree)",
                session_root_id.unwrap_or_default().to_owned(),
            ),
            UsageScope::Project => (
                "",
                "project_root = ?1",
                project_root
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            ),
            UsageScope::Today => ("", "created_at_ms >= CAST(?1 AS INTEGER)", since_ms.to_string()),
        };
        let sql = format!(
            "{cte}SELECT provider, COUNT(*), COALESCE(SUM(input_tokens), 0), COALESCE(SUM(output_tokens), 0), \
             COALESCE(SUM(cache_read_tokens), 0), COALESCE(SUM(cache_write_tokens), 0), COALESCE(SUM(tool_calls), 0) \
             FROM (SELECT r.provider, r.input_tokens, r.output_tokens, r.cache_read_tokens, r.cache_write_tokens, \
                   (SELECT COUNT(*) FROM events e WHERE e.run_id = r.id AND e.event_type = 'tool_call') AS tool_calls \
                   FROM runs r WHERE r.{filter}) \
             GROUP BY provider ORDER BY provider ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![arg], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (provider_str, runs, input, output, cache_r, cache_w, tools) = row?;
            let provider = ProviderId::stored(&provider_str);
            out.push(UsageRow {
                provider,
                runs: usize::try_from(runs).unwrap_or(0),
                input_tokens: u64::try_from(input).unwrap_or(0),
                output_tokens: u64::try_from(output).unwrap_or(0),
                cache_read_tokens: u64::try_from(cache_r).unwrap_or(0),
                cache_write_tokens: u64::try_from(cache_w).unwrap_or(0),
                tool_calls: u64::try_from(tools).unwrap_or(0),
            });
        }
        Ok(out)
    }
}

fn insert_run_conn(conn: &Connection, record: &RunRecord) -> Result<(), StoreError> {
    conn.execute(
        r#"
        INSERT INTO runs (
            id, parent_run_id, role_name, project_root, prompt, provider, watchdog, status, merge_policy,
            input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, session_id, compacted_context,
            created_at_ms, updated_at_ms, summary, error,
            worktree_path, branch_name, base_branch, name, routing_json, bot_id, bot_revision_id, project_id, trigger, context_used,
            ended_at_ms, exit_code, signal, last_error, stopped_by, waits_until_ms
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30, ?31, ?32, ?33, ?34, ?35)
        "#,
        params![
            record.id,
            record.parent_run_id.as_deref(),
            record.role_name,
            record.project_root.to_string_lossy().as_ref(),
            record.prompt,
            record.provider.name(),
            record.watchdog.map(|r| r.name()),
            record.status.as_str(),
            record.merge_policy.as_str(),
            record.input_tokens as i64,
            record.output_tokens as i64,
            record.cache_read_tokens as i64,
            record.cache_write_tokens as i64,
            record.session_id.as_deref(),
            record.compacted_context.as_deref(),
            record.created_at_ms,
            record.updated_at_ms,
            record.summary.as_deref(),
            record.error.as_deref(),
            record
                .worktree_path
                .as_deref()
                .map(|p| p.to_string_lossy().into_owned()),
            record.branch_name.as_deref(),
            record.base_branch.as_deref(),
            record.name.as_deref(),
            record.routing.as_ref().map(serde_json::to_string).transpose()?,
            record.bot_id,
            record.bot_revision_id,
            record.project_id,
            record.trigger,
            record.context_used,
            record.end.as_ref().map(|end| end.at_ms),
            record.end.as_ref().and_then(|end| end.exit_code),
            record.end.as_ref().and_then(|end| end.signal),
            record.end.as_ref().and_then(|end| end.last_error.as_deref()),
            record.end.as_ref().map(|end| end.stopped_by.as_str()),
            record.waits_until_ms,
        ],
    )?;
    sync_run_fts(
        conn,
        &record.id,
        record.name.as_deref(),
        &record.prompt,
        &record.role_name,
        record.summary.as_deref(),
    );
    Ok(())
}

fn append_event_conn(
    conn: &Connection,
    run_id: &str,
    _seq: i64,
    role: &str,
    event: &AgentEvent,
) -> Result<(), StoreError> {
    insert_event_conn(conn, run_id, role, event, None)
}

/// `written_ms` goes into the payload beside the event, which is read without it.
fn insert_event_conn(
    conn: &Connection,
    run_id: &str,
    role: &str,
    event: &AgentEvent,
    written_ms: Option<i64>,
) -> Result<(), StoreError> {
    let payload_json = match written_ms {
        None => serde_json::to_string(event)?,
        Some(ms) => {
            let mut payload = serde_json::to_value(event)?;
            payload["written_ms"] = ms.into();
            payload.to_string()
        }
    };
    let created_at_ms = now_ms();
    conn.execute(
        r#"
        INSERT INTO events (run_id, seq, role, event_type, payload_json, created_at_ms)
        VALUES (
            ?1,
            (SELECT COALESCE(MAX(seq), -1) + 1 FROM events WHERE run_id = ?1),
            ?2,
            ?3,
            ?4,
            ?5
        )
        "#,
        params![
            run_id,
            role,
            event.event_type(),
            payload_json,
            created_at_ms
        ],
    )?;
    let event_id = conn.last_insert_rowid();
    let content = extract_event_search_content(event);
    sync_event_fts(conn, run_id, event_id, role, &content);
    Ok(())
}

fn get_run_conn(conn: &Connection, run_id: &str) -> Result<Option<RunRecord>, StoreError> {
    let sql = format!("SELECT {RUN_SELECT_COLS} FROM runs WHERE id = ?1");
    let mut stmt = conn.prepare(&sql)?;
    let row = stmt.query_row(params![run_id], map_run_row).optional()?;
    Ok(row)
}

fn next_callsign_conn(conn: &Connection, seed: &str) -> Result<String, StoreError> {
    let mut stmt =
        conn.prepare("SELECT name FROM runs WHERE name IS NOT NULL AND TRIM(name) != ''")?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut existing_lower = HashSet::new();
    for row in rows {
        existing_lower.insert(row?.trim().to_ascii_lowercase());
    }
    Ok(generate_callsign(seed, &existing_lower))
}

fn find_run_by_prefix_conn(
    conn: &Connection,
    id_or_prefix: &str,
) -> Result<Option<RunRecord>, StoreError> {
    let needle = id_or_prefix.trim();
    if needle.is_empty() {
        return Ok(None);
    }
    if let Some(exact) = get_run_conn(conn, needle)? {
        return Ok(Some(exact));
    }

    let exact_name_sql = format!(
        "SELECT {RUN_SELECT_COLS} FROM runs WHERE LOWER(COALESCE(name, '')) = LOWER(?1) ORDER BY created_at_ms DESC LIMIT 2"
    );
    let mut name_stmt = conn.prepare(&exact_name_sql)?;
    let name_rows = name_stmt.query_map(params![needle], map_run_row)?;
    let mut exact_names = Vec::new();
    for row in name_rows {
        exact_names.push(row?);
    }
    match exact_names.len() {
        0 => {}
        1 => return Ok(exact_names.into_iter().next()),
        _ => return Err(StoreError::AmbiguousRunId(needle.to_owned())),
    }

    let escaped = needle
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    let escaped_lower = escaped.to_ascii_lowercase();
    let sql = format!(
        "SELECT {RUN_SELECT_COLS} FROM runs
         WHERE id LIKE ?1 || '%' ESCAPE '\\'
            OR LOWER(COALESCE(name, '')) LIKE ?2 || '%' ESCAPE '\\'
         ORDER BY created_at_ms DESC LIMIT 2"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params![escaped, escaped_lower], map_run_row)?;
    let mut matches = Vec::new();
    for row in rows {
        matches.push(row?);
    }

    match matches.len() {
        0 => Ok(None),
        1 => Ok(matches.into_iter().next()),
        _ => Err(StoreError::AmbiguousRunId(needle.to_owned())),
    }
}

fn list_events_conn(conn: &Connection, run_id: &str) -> Result<Vec<StoredEvent>, StoreError> {
    let mut stmt = conn.prepare(
        r#"
        SELECT seq, role, payload_json, created_at_ms
        FROM events
        WHERE run_id = ?1
        ORDER BY seq ASC, id ASC
        "#,
    )?;

    let rows = stmt.query_map(params![run_id], |row| {
        let seq: i64 = row.get(0)?;
        let role: String = row.get(1)?;
        let payload_json: String = row.get(2)?;
        let created_at_ms: i64 = row.get(3)?;
        Ok((seq, role, payload_json, created_at_ms))
    })?;

    let mut events = Vec::new();
    for row in rows {
        let (seq, role, payload_json, created_at_ms) = row?;
        let event: AgentEvent = serde_json::from_str(&payload_json)?;
        events.push(StoredEvent {
            seq,
            role,
            event,
            created_at_ms,
        });
    }
    Ok(events)
}

/// A note as it is kept. Every later session reads it, so a key must not get into it.
fn without_secrets(text: &str) -> String {
    crate::security::redact_secrets(text.trim())
}

#[allow(clippy::too_many_arguments)]
fn add_memory_conn(
    conn: &Connection,
    project_root: &Path,
    run_id: Option<&str>,
    source: &str,
    kind: MemoryKind,
    title: &str,
    body: &str,
    tags: &[String],
    files: &[String],
    pinned: bool,
) -> Result<MemoryEntry, StoreError> {
    let (title, body) = (&without_secrets(title), &without_secrets(body));
    let project_key = canonical_project_key(project_root);
    let tags_json = serde_json::to_string(tags)?;
    let files_json = serde_json::to_string(files)?;
    let ts = now_ms();
    let pinned_i64 = i64::from(pinned);

    conn.execute(
        r#"
        INSERT INTO memories (
            project_root, run_id, kind, title, body, tags_json, files_json, pinned, created_at_ms, updated_at_ms, bot_id, source
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9, (SELECT bot_id FROM runs WHERE id = ?2), ?10)
        "#,
        params![
            project_key,
            run_id,
            kind.as_str(),
            title.trim(),
            body.trim(),
            tags_json,
            files_json,
            pinned_i64,
            ts,
            source
        ],
    )?;
    let id = conn.last_insert_rowid();
    sync_memory_fts(conn, id, title.trim(), body.trim(), tags, files);

    get_memory_conn(conn, id)?
        .ok_or_else(|| StoreError::InvalidData(format!("inserted memory #{id} missing")))
}

fn get_memory_conn(conn: &Connection, id: i64) -> Result<Option<MemoryEntry>, StoreError> {
    let sql = format!("SELECT {MEMORY_SELECT_COLS} FROM memories m WHERE m.id = ?1");
    Ok(conn
        .query_row(&sql, params![id], map_memory_row)
        .optional()?)
}

fn list_memories_conn(
    conn: &Connection,
    project_root: &Path,
    kind: Option<MemoryKind>,
    limit: usize,
) -> Result<Vec<MemoryEntry>, StoreError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {MEMORY_SELECT_COLS} FROM memories m
         WHERE m.project_root = ?1 AND (?2 IS NULL OR m.kind = ?2) AND m.source != 'archived'
         ORDER BY m.pinned DESC, m.updated_at_ms DESC, m.id DESC LIMIT ?3"
    ))?;
    let limit = i64::try_from(limit.max(1)).unwrap_or(i64::MAX);
    let rows = stmt.query_map(
        params![
            canonical_project_key(project_root),
            kind.map(MemoryKind::as_str),
            limit
        ],
        map_memory_row,
    )?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The one spelling of a project folder that the store and per-project settings use.
pub fn canonical_project_key(project_root: &Path) -> String {
    fs::canonicalize(project_root)
        .unwrap_or_else(|_| project_root.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn build_fts_match_query(query: &str) -> Option<String> {
    let tokens: Vec<String> = query
        .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!("\"{}\"*", s.replace('"', "")))
        .collect();
    if tokens.is_empty() {
        None
    } else {
        Some(tokens.join(" AND "))
    }
}

fn sync_memory_fts(
    conn: &Connection,
    id: i64,
    title: &str,
    body: &str,
    tags: &[String],
    files: &[String],
) {
    let _ = conn.execute("DELETE FROM memories_fts WHERE rowid = ?1", params![id]);
    let tags_str = tags.join(" ");
    let files_str = files.join(" ");
    let _ = conn.execute(
        "INSERT INTO memories_fts(rowid, title, body, tags, files) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![id, title, body, tags_str, files_str],
    );
}

fn sync_run_fts(
    conn: &Connection,
    run_id: &str,
    name: Option<&str>,
    prompt: &str,
    role_name: &str,
    summary: Option<&str>,
) {
    let _ = conn.execute("DELETE FROM runs_fts WHERE run_id = ?1", params![run_id]);
    let _ = conn.execute(
        "INSERT INTO runs_fts(run_id, id_text, name, prompt, role_name, summary) VALUES (?1, ?1, ?2, ?3, ?4, ?5)",
        params![
            run_id,
            name.unwrap_or(""),
            prompt,
            role_name,
            summary.unwrap_or("")
        ],
    );
}

fn refresh_run_fts_by_id(conn: &Connection, run_id: &str) {
    let row = conn
        .query_row(
            "SELECT name, prompt, role_name, summary FROM runs WHERE id = ?1",
            params![run_id],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .optional();
    if let Ok(Some((name, prompt, role_name, summary))) = row {
        sync_run_fts(
            conn,
            run_id,
            name.as_deref(),
            &prompt,
            &role_name,
            summary.as_deref(),
        );
    }
}

fn sync_event_fts(conn: &Connection, run_id: &str, event_id: i64, role: &str, content: &str) {
    if content.trim().is_empty() {
        return;
    }
    let _ = conn.execute(
        "INSERT INTO events_fts(run_id, event_id, role, content) VALUES (?1, ?2, ?3, ?4)",
        params![run_id, event_id, role, content],
    );
}

fn extract_event_search_content(event: &AgentEvent) -> String {
    match event {
        AgentEvent::Started {
            cli,
            model,
            session_id,
        } => {
            let mut parts = vec![cli.name().to_owned()];
            if let Some(m) = model.as_deref().filter(|s| !s.trim().is_empty()) {
                parts.push(m.to_owned());
            }
            if let Some(sid) = session_id.as_deref().filter(|s| !s.trim().is_empty()) {
                parts.push(sid.to_owned());
            }
            parts.join(" ")
        }
        AgentEvent::TextDelta { text } => text.clone(),
        AgentEvent::ToolCall { name, input } => format!("{name} {input}"),
        AgentEvent::ToolResult { name, output, .. } => format!("{name} {output}"),
        AgentEvent::Thinking { .. } | AgentEvent::Usage { .. } => String::new(),
        AgentEvent::Completed { summary } => summary.clone().unwrap_or_default(),
        AgentEvent::Failed { message } => message.clone(),
        AgentEvent::Notice { text, .. } => text.clone(),
        AgentEvent::Unknown => String::new(),
    }
}

fn map_memory_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<MemoryEntry> {
    let id: i64 = row.get(0)?;
    let project_root_str: String = row.get(1)?;
    let run_id: Option<String> = row.get(2)?;
    let kind_str: String = row.get(3)?;
    let title: String = row.get(4)?;
    let body: String = row.get(5)?;
    let tags_json: String = row.get(6)?;
    let files_json: String = row.get(7)?;
    let pinned_i64: i64 = row.get(8)?;
    let created_at_ms: i64 = row.get(9)?;
    let updated_at_ms: i64 = row.get(10)?;

    let kind = MemoryKind::from_str(&kind_str).unwrap_or(MemoryKind::Observation);
    let tags: Vec<String> = serde_json::from_str(&tags_json).unwrap_or_default();
    let files: Vec<String> = serde_json::from_str(&files_json).unwrap_or_default();

    Ok(MemoryEntry {
        bot_id: row.get(11)?,
        source: row.get(12)?,
        id,
        project_root: PathBuf::from(project_root_str),
        run_id,
        kind,
        title,
        body,
        tags,
        files,
        pinned: pinned_i64 != 0,
        created_at_ms,
        updated_at_ms,
    })
}

fn summarize_events_for_fork(source: &RunRecord, events: &[StoredEvent]) -> String {
    let short_src = &source.id[..source.id.len().min(8)];
    let mut lines = vec![
        format!("[Forked from session {short_src}]"),
        format!("Original task: {}", source.prompt),
    ];
    if let Some(summary) = source.summary.as_deref().filter(|s| !s.trim().is_empty()) {
        lines.push(format!("Summary: {summary}"));
    }
    let recent: Vec<&StoredEvent> = events
        .iter()
        .rev()
        .filter(|e| !matches!(e.event, AgentEvent::Thinking { .. }) && !e.is_warning())
        .take(12)
        .collect();
    for ev in recent.into_iter().rev() {
        let role = crate::role_display_name(&ev.role);
        let desc = match &ev.event {
            AgentEvent::TextDelta { text } => {
                let snippet: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
                if snippet.is_empty() {
                    continue;
                }
                format!("[{role}] {snippet}")
            }
            AgentEvent::ToolCall { name, .. } => format!("[{role}] tool_call: {name}"),
            AgentEvent::ToolResult { name, is_error, .. } => {
                format!("[{role}] tool_result: {name} (error={is_error})")
            }
            AgentEvent::Completed {
                summary: Some(text),
            } if !text.trim().is_empty() => {
                format!("[{role}] completed: {}", text.trim())
            }
            _ => continue,
        };
        lines.push(desc);
    }
    lines.join("\n")
}

/// Input descriptor for creating a tracked workflow step row.
#[derive(Debug, Clone)]
pub struct NewWorkflowStep {
    pub step_id: String,
    pub role: String,
    pub depends_on: Vec<String>,
    pub wave: usize,
    pub ord: usize,
}

/// Live or completed timing and dependency state for a single workflow step.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkflowStepSnapshot {
    pub step_id: String,
    pub role: String,
    pub depends_on: Vec<String>,
    pub wave: usize,
    pub ord: usize,
    pub status: String,
    pub run_id: Option<String>,
    pub queued_at_ms: i64,
    pub started_at_ms: Option<i64>,
    pub finished_at_ms: Option<i64>,
    pub error: Option<String>,
}

/// Live or completed workflow execution snapshot with all steps and dependencies.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkflowRunSnapshot {
    pub id: String,
    pub workflow_name: String,
    pub task: String,
    pub project_root: PathBuf,
    pub parent_run_id: Option<String>,
    pub status: String,
    pub created_at_ms: i64,
    pub finished_at_ms: Option<i64>,
    pub steps: Vec<WorkflowStepSnapshot>,
}

/// The place of a run in a workflow.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WorkflowSeat {
    pub id: String,
    pub name: String,
    pub status: String,
    pub step: String,
    /// How many steps the workflow has.
    pub steps: i64,
    /// How many of them were done, not skipped or failed.
    pub done: i64,
}

impl SqliteStore {
    /// Persists a newly started workflow execution and all of its steps as `pending`.
    #[allow(clippy::too_many_arguments)]
    pub fn create_workflow_run(
        &self,
        id: &str,
        workflow_name: &str,
        task: &str,
        project_root: &Path,
        parent_run_id: Option<&str>,
        steps: &[NewWorkflowStep],
        queued_at_ms: i64,
    ) -> Result<(), StoreError> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            r#"
            INSERT INTO workflow_runs (
                id, workflow_name, task, project_root, parent_run_id, status, created_at_ms, finished_at_ms,bot_id,project_id
            ) VALUES (?1, ?2, ?3, ?4, ?5, 'running', ?6, NULL,(SELECT bot_id FROM runs WHERE id=?5),(SELECT project_id FROM runs WHERE id=?5))
            "#,
            params![
                id,
                workflow_name,
                task,
                project_root.to_string_lossy().as_ref(),
                parent_run_id,
                queued_at_ms,
            ],
        )?;
        for step in steps {
            let deps_json = serde_json::to_string(&step.depends_on)?;
            tx.execute(
                r#"
                INSERT INTO workflow_step_runs (
                    workflow_run_id, step_id, role, depends_on_json, wave, ord, status,
                    run_id, queued_at_ms, started_at_ms, finished_at_ms, error
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', NULL, ?7, NULL, NULL, NULL)
                "#,
                params![
                    id,
                    step.step_id,
                    step.role,
                    deps_json,
                    i64::try_from(step.wave).unwrap_or(0),
                    i64::try_from(step.ord).unwrap_or(0),
                    queued_at_ms,
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Marks a workflow step as `running` and records its actual start timestamp.
    pub fn mark_workflow_step_started(
        &self,
        workflow_run_id: &str,
        step_id: &str,
        run_id: Option<&str>,
        started_at_ms: i64,
    ) -> Result<(), StoreError> {
        let conn = self.lock_conn()?;
        conn.execute(
            r#"
            UPDATE workflow_step_runs
            SET status = 'running',
                run_id = COALESCE(?3, run_id),
                started_at_ms = COALESCE(started_at_ms, ?4)
            WHERE workflow_run_id = ?1 AND step_id = ?2
            "#,
            params![workflow_run_id, step_id, run_id, started_at_ms],
        )?;
        Ok(())
    }

    /// Notes which run does a step, as soon as it has one.
    pub fn note_workflow_step_run(
        &self,
        workflow_run_id: &str,
        step_id: &str,
        run_id: &str,
    ) -> Result<(), StoreError> {
        self.lock_conn()?.execute(
            "UPDATE workflow_step_runs SET run_id = ?3 WHERE workflow_run_id = ?1 AND step_id = ?2",
            params![workflow_run_id, step_id, run_id],
        )?;
        Ok(())
    }

    /// Keeps the models that somebody named for one start of a workflow, for a later retry.
    pub(crate) fn note_workflow_models(
        &self,
        workflow_run_id: &str,
        models: &[String],
    ) -> Result<(), StoreError> {
        self.lock_conn()?.execute(
            "UPDATE workflow_runs SET models_json = ?2 WHERE id = ?1",
            params![workflow_run_id, serde_json::to_string(models)?],
        )?;
        Ok(())
    }

    pub(crate) fn workflow_models(&self, workflow_run_id: &str) -> Result<Vec<String>, StoreError> {
        let raw: Option<String> = self
            .lock_conn()?
            .query_row(
                "SELECT models_json FROM workflow_runs WHERE id = ?1",
                [workflow_run_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        Ok(raw.map_or(Ok(Vec::new()), |raw| serde_json::from_str(&raw))?)
    }

    /// The step of a workflow that each of the newest runs does, by the ID of the run.
    pub fn workflow_seats(&self) -> Result<HashMap<String, WorkflowSeat>, StoreError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(
            "SELECT s.run_id, w.id, w.workflow_name, w.status, s.step_id,
                    (SELECT COUNT(*) FROM workflow_step_runs all_s WHERE all_s.workflow_run_id = w.id),
                    (SELECT COUNT(*) FROM workflow_step_runs all_s WHERE all_s.workflow_run_id = w.id
                     AND all_s.status IN ('completed', 'ready_for_merge'))
             FROM (SELECT * FROM workflow_runs ORDER BY created_at_ms DESC LIMIT 200) w
             JOIN workflow_step_runs s ON s.workflow_run_id = w.id WHERE s.run_id IS NOT NULL",
        )?;
        let seats = stmt.query_map([], |row| {
            let seat = WorkflowSeat {
                id: row.get(1)?,
                name: row.get(2)?,
                status: row.get(3)?,
                step: row.get(4)?,
                steps: row.get(5)?,
                done: row.get(6)?,
            };
            Ok((row.get(0)?, seat))
        })?;
        Ok(seats.collect::<Result<_, _>>()?)
    }

    /// Marks a workflow step as terminal (`completed`, `failed`, `cancelled`, or `ready_for_merge`)
    /// and records its finish timestamp and optional child run ID.
    pub fn mark_workflow_step_finished(
        &self,
        workflow_run_id: &str,
        step_id: &str,
        run_id: Option<&str>,
        status: &str,
        finished_at_ms: i64,
        error: Option<&str>,
    ) -> Result<(), StoreError> {
        let conn = self.lock_conn()?;
        conn.execute(
            r#"
            UPDATE workflow_step_runs
            SET status = ?4,
                run_id = COALESCE(?3, run_id),
                started_at_ms = COALESCE(started_at_ms, ?5),
                finished_at_ms = ?5,
                error = ?6
            WHERE workflow_run_id = ?1 AND step_id = ?2
            "#,
            params![
                workflow_run_id,
                step_id,
                run_id,
                status,
                finished_at_ms,
                error,
            ],
        )?;
        Ok(())
    }

    /// Finalizes a workflow execution and marks any unstarted `pending` steps as `skipped` or `cancelled`.
    pub fn finish_workflow_run(
        &self,
        workflow_run_id: &str,
        status: &str,
        finished_at_ms: i64,
    ) -> Result<(), StoreError> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE workflow_runs SET status = ?2, finished_at_ms = ?3 WHERE id = ?1",
            params![workflow_run_id, status, finished_at_ms],
        )?;
        let unstarted_status = if status == "cancelled" {
            "cancelled"
        } else {
            "skipped"
        };
        tx.execute(
            r#"
            UPDATE workflow_step_runs
            SET status = ?2,
                finished_at_ms = COALESCE(finished_at_ms, ?3)
            WHERE workflow_run_id = ?1 AND status = 'pending'
            "#,
            params![workflow_run_id, unstarted_status, finished_at_ms],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Returns the most recent workflow execution associated with `run_id`, either because
    /// `run_id` is its `parent_run_id` or because `run_id` is one of its step runs.
    pub fn find_workflow_run_for_session(
        &self,
        run_id: &str,
    ) -> Result<Option<WorkflowRunSnapshot>, StoreError> {
        Ok(self.workflow_runs_for_session(run_id, 1)?.pop())
    }

    /// The workflow executions of a session, newest first and at most `limit`.
    pub fn workflow_runs_for_session(
        &self,
        run_id: &str,
        limit: u32,
    ) -> Result<Vec<WorkflowRunSnapshot>, StoreError> {
        let conn = self.lock_conn()?;
        let ids = conn
            .prepare(
                r#"
                SELECT w.id
                FROM workflow_runs w
                WHERE w.parent_run_id = ?1
                   OR EXISTS (
                       SELECT 1 FROM workflow_step_runs s
                       WHERE s.workflow_run_id = w.id AND s.run_id = ?1
                   )
                ORDER BY w.created_at_ms DESC
                LIMIT ?2
                "#,
            )?
            .query_map(params![run_id, limit], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        ids.into_iter()
            .map(|id| workflow_run_snapshot(&conn, id))
            .collect()
    }
}

fn workflow_run_snapshot(
    conn: &Connection,
    wf_id: String,
) -> Result<WorkflowRunSnapshot, StoreError> {
    let (workflow_name, task, project_root_str, parent_run_id, status, created_at_ms, finished_at_ms): (
            String,
            String,
            String,
            Option<String>,
            String,
            i64,
            Option<i64>,
        ) = conn.query_row(
            r#"
            SELECT workflow_name, task, project_root, parent_run_id, status, created_at_ms, finished_at_ms
            FROM workflow_runs
            WHERE id = ?1
            "#,
            params![wf_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )?;
    let mut stmt = conn.prepare(
        r#"
            SELECT step_id, role, depends_on_json, wave, ord, status, run_id,
                   queued_at_ms, started_at_ms, finished_at_ms, error
            FROM workflow_step_runs
            WHERE workflow_run_id = ?1
            ORDER BY wave ASC, ord ASC, step_id ASC
            "#,
    )?;
    let rows = stmt.query_map(params![wf_id], |row| {
        let deps_json: String = row.get(2)?;
        let depends_on: Vec<String> = serde_json::from_str(&deps_json).unwrap_or_default();
        let wave_i64: i64 = row.get(3)?;
        let ord_i64: i64 = row.get(4)?;
        Ok(WorkflowStepSnapshot {
            step_id: row.get(0)?,
            role: row.get(1)?,
            depends_on,
            wave: usize::try_from(wave_i64.max(0)).unwrap_or(0),
            ord: usize::try_from(ord_i64.max(0)).unwrap_or(0),
            status: row.get(5)?,
            run_id: row.get(6)?,
            queued_at_ms: row.get(7)?,
            started_at_ms: row.get(8)?,
            finished_at_ms: row.get(9)?,
            error: row.get(10)?,
        })
    })?;
    let mut steps = Vec::new();
    for row in rows {
        steps.push(row?);
    }
    Ok(WorkflowRunSnapshot {
        id: wf_id,
        workflow_name,
        task,
        project_root: PathBuf::from(project_root_str),
        parent_run_id,
        status,
        created_at_ms,
        finished_at_ms,
        steps,
    })
}

fn table_columns(conn: &Connection, table: &str) -> Result<HashSet<String>, StoreError> {
    let pragma = format!("PRAGMA table_info({table})");
    let mut stmt = conn.prepare(&pragma)?;
    let cols = stmt.query_map([], |row| row.get::<_, String>(1))?;
    let mut existing = HashSet::new();
    for col in cols {
        existing.insert(col?);
    }
    Ok(existing)
}

/// Switches a new database to WAL. SQLite does not wait for another connection here, whatever
/// the busy timeout is, so two that open the database for the first time would collide.
fn use_wal(conn: &Connection) -> Result<(), StoreError> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let switched = conn
            .query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))
            .and_then(|mode| {
                if mode.eq_ignore_ascii_case("wal") {
                    return Ok(());
                }
                conn.execute_batch("PRAGMA journal_mode = WAL;")
            });
        match switched {
            Err(e)
                if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            other => return Ok(other?),
        }
    }
}

fn read_user_version(conn: &Connection) -> Result<i32, StoreError> {
    let version: i32 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    Ok(version)
}

fn set_user_version(conn: &Connection, version: i32) -> Result<(), StoreError> {
    conn.execute_batch(&format!("PRAGMA user_version = {version};"))?;
    Ok(())
}

fn backfill_event_sequences(conn: &Connection, force_all_runs: bool) -> Result<(), StoreError> {
    let run_ids: Vec<String> = if force_all_runs {
        let mut stmt = conn.prepare("SELECT DISTINCT run_id FROM events ORDER BY run_id ASC")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut ids = Vec::new();
        for row in rows {
            ids.push(row?);
        }
        ids
    } else {
        let mut stmt = conn.prepare(
            r#"
            SELECT run_id
            FROM events
            GROUP BY run_id
            HAVING COUNT(*) > 1 AND COUNT(DISTINCT seq) < COUNT(*)
            ORDER BY run_id ASC
            "#,
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut ids = Vec::new();
        for row in rows {
            ids.push(row?);
        }
        ids
    };

    for run_id in run_ids {
        let event_ids: Vec<i64> = {
            let mut stmt =
                conn.prepare("SELECT id FROM events WHERE run_id = ?1 ORDER BY id ASC")?;
            let rows = stmt.query_map(params![run_id], |row| row.get::<_, i64>(0))?;
            let mut ids = Vec::new();
            for row in rows {
                ids.push(row?);
            }
            ids
        };
        for (idx, event_id) in event_ids.into_iter().enumerate() {
            let new_seq = i64::try_from(idx + 1).unwrap_or(i64::MAX);
            conn.execute(
                "UPDATE events SET seq = ?2 WHERE id = ?1",
                params![event_id, new_seq],
            )?;
        }
    }

    Ok(())
}

fn backfill_projects(conn: &Connection) -> Result<(), StoreError> {
    let mut roots =
        conn.prepare("SELECT DISTINCT project_root FROM runs WHERE project_id IS NULL")?;
    let roots = roots
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut insert = conn.prepare(
        "INSERT INTO projects(root, name, created_at_ms) VALUES (?1, ?2, ?3)
         ON CONFLICT(root) DO NOTHING",
    )?;
    let mut link = conn.prepare(
        "UPDATE runs SET project_id = (SELECT id FROM projects WHERE root = ?1)
         WHERE project_root = ?2 AND project_id IS NULL",
    )?;
    let created_at = now_ms();
    for raw in roots {
        let root = canonical_project_key(Path::new(&raw));
        let name = Path::new(&root)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&root);
        insert.execute(params![root, name, created_at])?;
        link.execute(params![root, raw])?;
    }
    Ok(())
}

/// Fills `context_used` from each run's last usage event. A run without a live provider
/// session starts its next turn fresh. Codex is skipped because its older events do not say
/// whether they sum a whole turn.
const BACKFILL_CONTEXT_USED: &str = "
    UPDATE runs SET context_used = (
        SELECT json_extract(e.payload_json, '$.input_tokens')
             + json_extract(e.payload_json, '$.output_tokens')
             + json_extract(e.payload_json, '$.cache_read_tokens')
             + json_extract(e.payload_json, '$.cache_write_tokens')
        FROM events e
        WHERE e.run_id = runs.id AND e.event_type = 'usage' AND e.role = runs.role_name
          AND json_valid(e.payload_json)
        ORDER BY e.seq DESC LIMIT 1)
    WHERE provider != 'codex' AND session_id IS NOT NULL;";

fn migrate_schema(conn: &mut Connection) -> Result<(), StoreError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut version = read_user_version(&tx)?;

    if version < 25 {
        old_names::convert_database(&tx)?;
    }
    // Create missing tables for new stores and upgrades before adding missing columns.
    if version < 9 {
        tx.execute_batch(SCHEMA_SQL)?;
    }
    if version < 1 {
        let run_cols = table_columns(&tx, "runs")?;
        for (col_name, col_type) in [
            ("parent_run_id", "TEXT"),
            ("role_name", "TEXT NOT NULL DEFAULT 'hunter'"),
            ("worktree_path", "TEXT"),
            ("branch_name", "TEXT"),
            ("base_branch", "TEXT"),
            ("cache_read_tokens", "INTEGER NOT NULL DEFAULT 0"),
            ("cache_write_tokens", "INTEGER NOT NULL DEFAULT 0"),
            ("session_id", "TEXT"),
            ("compacted_context", "TEXT"),
            ("name", "TEXT"),
            ("pid", "INTEGER"),
            ("heartbeat_at_ms", "INTEGER"),
        ] {
            if !run_cols.contains(col_name) {
                let sql = format!("ALTER TABLE runs ADD COLUMN {col_name} {col_type}");
                tx.execute(&sql, [])?;
            }
        }

        let mut existing_lower = HashSet::new();
        let mut missing_ids = Vec::new();
        {
            let mut name_stmt =
                tx.prepare("SELECT id, name FROM runs ORDER BY created_at_ms ASC, rowid ASC")?;
            let name_rows = name_stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })?;
            for row in name_rows {
                let (id, name_opt) = row?;
                match name_opt
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                {
                    Some(existing) => {
                        existing_lower.insert(existing.to_ascii_lowercase());
                    }
                    None => missing_ids.push(id),
                }
            }
        }

        for id in missing_ids {
            let callsign = generate_callsign(&id, &existing_lower);
            existing_lower.insert(callsign.to_ascii_lowercase());
            tx.execute(
                "UPDATE runs SET name = ?2 WHERE id = ?1",
                params![id, callsign],
            )?;
        }

        let event_cols = table_columns(&tx, "events")?;
        if !event_cols.contains("role") {
            tx.execute(
                "ALTER TABLE events ADD COLUMN role TEXT NOT NULL DEFAULT 'hunter'",
                [],
            )?;
        }
        let seq_added_v1 = if !event_cols.contains("seq") {
            tx.execute(
                "ALTER TABLE events ADD COLUMN seq INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
            true
        } else {
            false
        };
        if seq_added_v1 {
            backfill_event_sequences(&tx, true)?;
        }
        tx.execute_batch("CREATE INDEX IF NOT EXISTS idx_events_run_seq ON events(run_id, seq);")?;

        // Best-effort FTS5 virtual table for memory keyword search.
        let _ = tx.execute_batch(
            "CREATE VIRTUAL TABLE IF NOT EXISTS memories_fts USING fts5(title, body, tags, files);",
        );

        set_user_version(&tx, 1)?;
        version = 1;
    }

    if version < 2 {
        // Best-effort FTS5 virtual tables for runs and events search, backfilled once.
        let runs_fts_ok = tx
            .execute_batch(
                "CREATE VIRTUAL TABLE IF NOT EXISTS runs_fts USING fts5(run_id UNINDEXED, id_text, name, prompt, role_name, summary);",
            )
            .is_ok();
        if runs_fts_ok {
            let _ = tx.execute("DELETE FROM runs_fts", []);
            struct RunFtsRow {
                run_id: String,
                name: Option<String>,
                prompt: String,
                role_name: String,
                summary: Option<String>,
            }
            let run_rows: Vec<RunFtsRow> = {
                let mut stmt =
                    tx.prepare("SELECT id, name, prompt, role_name, summary FROM runs")?;
                let rows = stmt.query_map([], |row| {
                    Ok(RunFtsRow {
                        run_id: row.get(0)?,
                        name: row.get(1)?,
                        prompt: row.get(2)?,
                        role_name: row.get(3)?,
                        summary: row.get(4)?,
                    })
                })?;
                let mut items = Vec::new();
                for row in rows {
                    items.push(row?);
                }
                items
            };
            for row in run_rows {
                sync_run_fts(
                    &tx,
                    &row.run_id,
                    row.name.as_deref(),
                    &row.prompt,
                    &row.role_name,
                    row.summary.as_deref(),
                );
            }
        }

        let events_fts_ok = tx
            .execute_batch(
                "CREATE VIRTUAL TABLE IF NOT EXISTS events_fts USING fts5(run_id UNINDEXED, event_id UNINDEXED, role, content);",
            )
            .is_ok();
        if events_fts_ok {
            let _ = tx.execute("DELETE FROM events_fts", []);
            let event_rows: Vec<(i64, String, String, String)> = {
                let mut stmt = tx
                    .prepare("SELECT id, run_id, role, payload_json FROM events ORDER BY id ASC")?;
                let rows = stmt.query_map([], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                })?;
                let mut items = Vec::new();
                for row in rows {
                    items.push(row?);
                }
                items
            };
            for (event_id, run_id, role, payload_json) in event_rows {
                let content = serde_json::from_str::<AgentEvent>(&payload_json)
                    .map(|ev| extract_event_search_content(&ev))
                    .unwrap_or(payload_json);
                sync_event_fts(&tx, &run_id, event_id, &role, &content);
            }
        }

        set_user_version(&tx, 2)?;
        version = 2;
    }

    if version < 3 {
        let run_cols = table_columns(&tx, "runs")?;
        for (col_name, col_type) in [("pid", "INTEGER"), ("heartbeat_at_ms", "INTEGER")] {
            if !run_cols.contains(col_name) {
                let sql = format!("ALTER TABLE runs ADD COLUMN {col_name} {col_type}");
                tx.execute(&sql, [])?;
            }
        }

        let event_cols = table_columns(&tx, "events")?;
        let seq_added_v3 = if !event_cols.contains("seq") {
            tx.execute(
                "ALTER TABLE events ADD COLUMN seq INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
            true
        } else {
            false
        };
        backfill_event_sequences(&tx, seq_added_v3)?;
        tx.execute_batch("CREATE INDEX IF NOT EXISTS idx_events_run_seq ON events(run_id, seq);")?;

        tx.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS run_conversations (
                run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
                role TEXT NOT NULL,
                messages_json TEXT NOT NULL,
                updated_at_ms INTEGER NOT NULL,
                PRIMARY KEY (run_id, role)
            );
            "#,
        )?;

        set_user_version(&tx, 3)?;
    }
    // Two v4 builds shipped different subsets. Repair either layout in place.
    if version < 5 {
        if !table_columns(&tx, "runs")?.contains("routing_json") {
            tx.execute("ALTER TABLE runs ADD COLUMN routing_json TEXT", [])?;
        }
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS follow_receipts (
            run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
            message_id TEXT NOT NULL,
            accepted INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY(run_id, message_id)
        );",
        )?;
        set_user_version(&tx, 5)?;
    }
    // Tracks the directory that issued the current provider session id so a merged or
    // cleaned-up worktree can never be resumed from the main checkout.
    if version < 6 {
        if !table_columns(&tx, "runs")?.contains("last_exec_dir") {
            tx.execute("ALTER TABLE runs ADD COLUMN last_exec_dir TEXT", [])?;
        }
        set_user_version(&tx, 6)?;
    }
    if version < 7 {
        tx.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS workflow_runs (
                id TEXT PRIMARY KEY,
                workflow_name TEXT NOT NULL,
                task TEXT NOT NULL,
                project_root TEXT NOT NULL,
                parent_run_id TEXT,
                status TEXT NOT NULL,
                created_at_ms INTEGER NOT NULL,
                finished_at_ms INTEGER
            );
            CREATE INDEX IF NOT EXISTS idx_workflow_runs_parent
                ON workflow_runs(parent_run_id, created_at_ms DESC);
            CREATE TABLE IF NOT EXISTS workflow_step_runs (
                workflow_run_id TEXT NOT NULL REFERENCES workflow_runs(id) ON DELETE CASCADE,
                step_id TEXT NOT NULL,
                role TEXT NOT NULL,
                depends_on_json TEXT NOT NULL DEFAULT '[]',
                wave INTEGER NOT NULL DEFAULT 0,
                ord INTEGER NOT NULL DEFAULT 0,
                status TEXT NOT NULL,
                run_id TEXT,
                queued_at_ms INTEGER NOT NULL,
                started_at_ms INTEGER,
                finished_at_ms INTEGER,
                error TEXT,
                PRIMARY KEY (workflow_run_id, step_id)
            );
            CREATE INDEX IF NOT EXISTS idx_workflow_step_runs_run
                ON workflow_step_runs(run_id);
            "#,
        )?;
        set_user_version(&tx, 7)?;
    }
    // Persists runtime requests (approval prompts) so the Web UI can still show them
    // after a daemon restart instead of an approval silently hanging.
    if version < 8 {
        tx.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS runtime_requests (
                id TEXT PRIMARY KEY,
                run_id TEXT NOT NULL,
                kind TEXT NOT NULL,
                tool_name TEXT,
                summary TEXT NOT NULL,
                response_capability TEXT NOT NULL,
                status TEXT NOT NULL,
                created_at_ms INTEGER NOT NULL,
                resolved_at_ms INTEGER
            );
            CREATE INDEX IF NOT EXISTS idx_runtime_requests_run
                ON runtime_requests(run_id, created_at_ms DESC);
            "#,
        )?;
        set_user_version(&tx, 8)?;
    }
    if version < 9 {
        for (table, columns) in [
            (
                "runs",
                &[
                    ("bot_id", "TEXT"),
                    ("bot_revision_id", "INTEGER"),
                    ("project_id", "INTEGER"),
                    ("trigger", "TEXT"),
                ][..],
            ),
            (
                "workflow_runs",
                &[("bot_id", "TEXT"), ("project_id", "INTEGER")],
            ),
            (
                "memories",
                &[
                    ("bot_id", "TEXT"),
                    ("source", "TEXT NOT NULL DEFAULT 'human'"),
                ],
            ),
        ] {
            let existing = table_columns(&tx, table)?;
            for &(column, definition) in columns {
                if !existing.contains(column) {
                    tx.execute(
                        &format!("ALTER TABLE {table} ADD COLUMN {column} {definition}"),
                        [],
                    )?;
                }
            }
        }
        backfill_projects(&tx)?;
        tx.execute(
            "UPDATE memories SET source = 'handoff' WHERE kind = 'handoff'",
            [],
        )?;
        set_user_version(&tx, 9)?;
    }
    if version < 10 {
        profiles::bootstrap(&tx)?;
        set_user_version(&tx, 10)?;
    }
    if version < 11 {
        // Kept empty: older Dingo builds sharing this database query it on open.
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS lesson_outbox(
             id INTEGER PRIMARY KEY, run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
             lo INTEGER NOT NULL, hi INTEGER NOT NULL, status TEXT NOT NULL, error TEXT,
             done INTEGER NOT NULL DEFAULT 0, UNIQUE(run_id,hi));",
        )?;
        set_user_version(&tx, 11)?;
    }
    if version < 12 {
        tx.execute_batch("CREATE TABLE IF NOT EXISTS bot_turns(id INTEGER PRIMARY KEY,run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,revision_id INTEGER NOT NULL,started_at_ms INTEGER NOT NULL);")?;
        tx.execute_batch("CREATE TABLE IF NOT EXISTS endpoints(id TEXT PRIMARY KEY,base_url TEXT NOT NULL,model TEXT NOT NULL);")?;
        tx.execute_batch("CREATE TABLE IF NOT EXISTS usage_samples(
            run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
            backend TEXT NOT NULL, observed_ms INTEGER NOT NULL,
            input_tokens INTEGER NOT NULL, output_tokens INTEGER NOT NULL, cache_read_tokens INTEGER NOT NULL, cache_write_tokens INTEGER NOT NULL);
            CREATE INDEX IF NOT EXISTS usage_window ON usage_samples(observed_ms);
            CREATE INDEX IF NOT EXISTS usage_run ON usage_samples(run_id);")?;
        set_user_version(&tx, 12)?;
    }
    if version < 13 {
        profiles::bootstrap(&tx)?;
        set_user_version(&tx, 13)?;
    }
    if version < 14 {
        migrate_legacy_roles_v14(&tx)?;
        set_user_version(&tx, 14)?;
    }
    if version < 15 {
        tx.execute_batch(board::SCHEMA)?;
        set_user_version(&tx, 15)?;
    }
    if version < 16 {
        tx.execute_batch(rooms::SCHEMA)?;
        set_user_version(&tx, 16)?;
    }
    if version < 17 {
        tx.execute_batch(routines::SCHEMA)?;
        set_user_version(&tx, 17)?;
    }
    if version < 18 {
        if !table_columns(&tx, "runs")?.contains("context_used") {
            tx.execute("ALTER TABLE runs ADD COLUMN context_used INTEGER", [])?;
        }
        tx.execute_batch(BACKFILL_CONTEXT_USED)?;
        set_user_version(&tx, 18)?;
    }
    // No release had version 19. Development builds made it with or without `exec_dir`.
    if version < 20 {
        let columns = table_columns(&tx, "checkpoints")?;
        for column in ["exec_dir", "end_sha"] {
            if !columns.contains(column) {
                tx.execute(
                    &format!("ALTER TABLE checkpoints ADD COLUMN {column} TEXT"),
                    [],
                )?;
            }
        }
        set_user_version(&tx, 20)?;
    }
    if version < 21 {
        // Failed runs used to leave their raw error text behind as "lessons". Memory now
        // holds only notes someone wrote on purpose; pinning one counts as writing it.
        tx.execute_batch(
            r#"DROP TRIGGER IF EXISTS enqueue_lessons;
            DELETE FROM lesson_outbox;
            UPDATE memories SET source = CASE WHEN pinned THEN 'human' ELSE 'archived' END
             WHERE source = 'auto_lesson' AND tags_json = '["learned"]';
            UPDATE memories SET source = 'archived'
             WHERE source = 'human' AND pinned = 0 AND tags_json = '["merge"]'
               AND title LIKE 'Merged % (% -> %)';"#,
        )?;
        set_user_version(&tx, 21)?;
    }
    if version < 22 {
        let columns = table_columns(&tx, "checkpoints")?;
        for column in ["start_sha", "problem"] {
            if !columns.contains(column) {
                tx.execute(
                    &format!("ALTER TABLE checkpoints ADD COLUMN {column} TEXT"),
                    [],
                )?;
            }
        }
        // Development builds recorded turns in another form, so those have no end any more.
        tx.execute(
            "UPDATE checkpoints SET start_sha = commit_sha, end_sha = NULL, commit_sha = ?1
             WHERE start_sha IS NULL AND commit_sha <> ?1",
            [NO_COMMIT_FOR_OLD_VERSIONS],
        )?;
        tx.execute_batch("CREATE TABLE IF NOT EXISTS schema_writer (dingo_version TEXT NOT NULL)")?;
        set_user_version(&tx, 22)?;
    }
    // Two unreleased builds called themselves 23, each with one of these.
    if version < 24 {
        if !table_columns(&tx, "routines")?.contains("at") {
            tx.execute("ALTER TABLE routines ADD COLUMN at INTEGER", [])?;
        }
        tx.execute_batch(decisions::SCHEMA)?;
        set_user_version(&tx, 24)?;
    }
    if version < 25 {
        set_user_version(&tx, 25)?;
    }
    if version < 26 {
        let columns = table_columns(&tx, "runs")?;
        for column in ends::COLUMNS {
            let name = column.split(' ').next().unwrap_or(column);
            if !columns.contains(name) {
                tx.execute(&format!("ALTER TABLE runs ADD COLUMN {column}"), [])?;
            }
        }
        set_user_version(&tx, 26)?;
    }
    if version < 27 {
        if !table_columns(&tx, "workflow_runs")?.contains("models_json") {
            tx.execute("ALTER TABLE workflow_runs ADD COLUMN models_json TEXT", [])?;
        }
        set_user_version(&tx, 27)?;
    }
    if version < 28 {
        tx.execute_batch(TAKEN_BACK_SCHEMA)?;
        set_user_version(&tx, 28)?;
    }
    // Tells an older version which one can read this database.
    tx.execute("DELETE FROM schema_writer", [])?;
    tx.execute(
        "INSERT INTO schema_writer VALUES (?1)",
        [env!("CARGO_PKG_VERSION")],
    )?;

    tx.commit()?;
    Ok(())
}

fn migrate_legacy_roles_v14(tx: &Connection) -> Result<(), StoreError> {
    let normalize = |table: &str, column: &str| {
        let (new, old) = old_names::role_sql(column);
        format!("UPDATE {table} SET {column} = {new} WHERE {old}")
    };
    let runs_updated = tx.execute(&normalize("runs", "role_name"), [])?;
    let events_updated = tx.execute(&normalize("events", "role"), [])?;
    tx.execute(&normalize("workflow_step_runs", "role"), [])?;
    tx.execute(&normalize("bots", "role_id"), [])?;

    // Safely migrate run_conversations respecting PRIMARY KEY(run_id, role).
    let conv_rows: Vec<(String, String)> = {
        let mut stmt = tx.prepare(&format!(
            "SELECT run_id, role FROM run_conversations WHERE {}",
            old_names::role_sql("role").1
        ))?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    for (run_id, legacy_role) in conv_rows {
        let canonical = old_names::role(&legacy_role);
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM run_conversations WHERE run_id = ?1 AND role = ?2)",
            params![run_id, canonical],
            |r| r.get(0),
        )?;
        if exists {
            tx.execute(
                "DELETE FROM run_conversations WHERE run_id = ?1 AND role = ?2",
                params![run_id, legacy_role],
            )?;
        } else {
            tx.execute(
                "UPDATE run_conversations SET role = ?3 WHERE run_id = ?1 AND role = ?2",
                params![run_id, legacy_role, canonical],
            )?;
        }
    }

    // Normalize bot_revisions.config_json role field.
    let rev_rows: Vec<(i64, String)> = {
        let mut stmt = tx.prepare("SELECT id, config_json FROM bot_revisions")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    for (rev_id, raw_json) in rev_rows {
        if let Ok(mut profile) = serde_json::from_str::<profiles::Profile>(&raw_json) {
            let normalized = old_names::role(&profile.role);
            if normalized != profile.role {
                profile.role = normalized;
                let updated = serde_json::to_string(&profile)?;
                tx.execute(
                    "UPDATE bot_revisions SET config_json = ?2 WHERE id = ?1",
                    params![rev_id, updated],
                )?;
            }
        }
    }

    // Normalize role:<x> tags in memories.tags_json and re-sync memories_fts.
    let mem_rows: Vec<(i64, String, String, String, String)> = {
        let mut stmt = tx.prepare(
            "SELECT id, title, body, tags_json, files_json FROM memories WHERE tags_json LIKE '%role:%'",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    for (mem_id, title, body, tags_json, files_json) in mem_rows {
        let Ok(tags) = serde_json::from_str::<Vec<String>>(&tags_json) else {
            continue;
        };
        let mut changed = false;
        let mut seen = HashSet::new();
        let mut new_tags = Vec::with_capacity(tags.len());
        for tag in tags {
            let mapped = match tag.strip_prefix("role:") {
                Some(r) => {
                    let norm = format!("role:{}", old_names::role(r));
                    if norm != tag {
                        changed = true;
                    }
                    norm
                }
                None => tag,
            };
            if seen.insert(mapped.clone()) {
                new_tags.push(mapped);
            } else {
                changed = true;
            }
        }
        if changed {
            let updated_json = serde_json::to_string(&new_tags)?;
            tx.execute(
                "UPDATE memories SET tags_json = ?2 WHERE id = ?1",
                params![mem_id, updated_json],
            )?;
            let files: Vec<String> = serde_json::from_str(&files_json).unwrap_or_default();
            sync_memory_fts(tx, mem_id, &title, &body, &new_tags, &files);
        }
    }

    if runs_updated > 0 {
        let fts_exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='runs_fts')",
            [],
            |r| r.get(0),
        )?;
        if fts_exists {
            struct RunFtsRow {
                run_id: String,
                name: Option<String>,
                prompt: String,
                role_name: String,
                summary: Option<String>,
            }
            let _ = tx.execute("DELETE FROM runs_fts", []);
            let run_rows: Vec<RunFtsRow> = {
                let mut stmt =
                    tx.prepare("SELECT id, name, prompt, role_name, summary FROM runs")?;
                let rows = stmt.query_map([], |r| {
                    Ok(RunFtsRow {
                        run_id: r.get(0)?,
                        name: r.get(1)?,
                        prompt: r.get(2)?,
                        role_name: r.get(3)?,
                        summary: r.get(4)?,
                    })
                })?;
                rows.collect::<Result<Vec<_>, _>>()?
            };
            for row in run_rows {
                sync_run_fts(
                    tx,
                    &row.run_id,
                    row.name.as_deref(),
                    &row.prompt,
                    &row.role_name,
                    row.summary.as_deref(),
                );
            }
        }
    }
    if events_updated > 0 {
        let fts_exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='events_fts')",
            [],
            |r| r.get(0),
        )?;
        if fts_exists {
            let _ = tx.execute(&normalize("events_fts", "role"), []);
        }
    }
    Ok(())
}

fn map_run_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RunRecord> {
    let id: String = row.get(0)?;
    let parent_run_id: Option<String> = row.get(1)?;
    let role_name: String = row.get(2)?;
    let project_root_str: String = row.get(3)?;
    let prompt: String = row.get(4)?;
    let provider_str: String = row.get(5)?;
    let watchdog_str: Option<String> = row.get(6)?;
    let status_str: String = row.get(7)?;
    let merge_policy_str: String = row.get(8)?;
    let input_tokens: i64 = row.get(9)?;
    let output_tokens: i64 = row.get(10)?;
    let cache_read_tokens: i64 = row.get(11)?;
    let cache_write_tokens: i64 = row.get(12)?;
    let session_id: Option<String> = row.get(13)?;
    let compacted_context: Option<String> = row.get(14)?;
    let created_at_ms: i64 = row.get(15)?;
    let updated_at_ms: i64 = row.get(16)?;
    let summary: Option<String> = row.get(17)?;
    let error: Option<String> = row.get(18)?;
    let worktree_path_str: Option<String> = row.get(19)?;
    let branch_name: Option<String> = row.get(20)?;
    let base_branch: Option<String> = row.get(21)?;
    let name: Option<String> = row.get(22)?;

    let provider = ProviderId::stored(&provider_str);
    let watchdog = watchdog_str.map(|name| ProviderId::stored(&name));
    let status = RunStatus::from_str(&status_str).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(7, rusqlite::types::Type::Text, Box::new(e))
    })?;
    let merge_policy = MergePolicy::from_str(&merge_policy_str).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(8, rusqlite::types::Type::Text, Box::new(e))
    })?;

    Ok(RunRecord {
        bot_id: row.get(24)?,
        bot_revision_id: row.get(25)?,
        project_id: row.get(26)?,
        trigger: row.get(27)?,
        context_used: row.get(28)?,
        end: ends::from_row(row, 29)?,
        waits_until_ms: row.get(34)?,
        routing: row
            .get::<_, Option<String>>(23)?
            .map(|json| serde_json::from_str(&json))
            .transpose()
            .map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    23,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            })?,
        id,
        parent_run_id,
        role_name,
        project_root: PathBuf::from(project_root_str),
        prompt,
        provider,
        watchdog,
        status,
        merge_policy,
        input_tokens: u64::try_from(input_tokens).unwrap_or(0),
        output_tokens: u64::try_from(output_tokens).unwrap_or(0),
        cache_read_tokens: u64::try_from(cache_read_tokens).unwrap_or(0),
        cache_write_tokens: u64::try_from(cache_write_tokens).unwrap_or(0),
        session_id,
        compacted_context,
        created_at_ms,
        updated_at_ms,
        summary,
        error,
        worktree_path: worktree_path_str.map(PathBuf::from),
        branch_name,
        base_branch,
        name,
    })
}

/// The databases this process opened, at a version it knows.
fn opened_databases() -> MutexGuard<'static, HashSet<PathBuf>> {
    static OPENED: std::sync::LazyLock<Mutex<HashSet<PathBuf>>> =
        std::sync::LazyLock::new(Mutex::default);
    OPENED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn opened_before(path: &Path) -> bool {
    opened_databases().contains(path)
}

/// Writes the marker that changes what is in the conversation. A later edit must never restore
/// a checkpoint on the abandoned branch, which begins with `turn`.
fn end_transcript(
    tx: rusqlite::Transaction<'_>,
    run_id: &str,
    seq: i64,
    marker: &str,
    turn: u32,
) -> Result<(), StoreError> {
    let abandoned = "run_id = ?1 AND turn_seq >= ?2";
    let deleted = delete_checkpoints_where(&tx, abandoned, params![run_id, turn])?;
    let summary = Some(marker.to_owned());
    append_event_conn(
        &tx,
        run_id,
        seq,
        "system",
        &AgentEvent::Completed { summary },
    )?;
    tx.commit()?;
    delete_checkpoint_refs(&deleted);
    Ok(())
}

/// A deleted checkpoint row's git ref and the project whose repository holds it.
pub struct DeletedCheckpoint {
    project_root: PathBuf,
    ref_name: String,
}

/// Deletes the matching checkpoint rows. Every deletion goes through here so that the caller
/// can hand the result to [`delete_checkpoint_refs`] once the transaction is committed.
fn delete_checkpoints_where(
    conn: &Connection,
    condition: &str,
    params: impl rusqlite::Params,
) -> Result<Vec<DeletedCheckpoint>, StoreError> {
    let mut stmt = conn.prepare(&format!(
        "DELETE FROM checkpoints WHERE {condition}
         RETURNING (SELECT project_root FROM runs WHERE id = run_id), ref_name"
    ))?;
    let rows = stmt.query_map(params, |row| {
        Ok(DeletedCheckpoint {
            // An orphaned row has no run to look the project up in.
            project_root: row
                .get::<_, Option<String>>(0)?
                .map(PathBuf::from)
                .unwrap_or_default(),
            ref_name: row.get(1)?,
        })
    })?;
    rows.collect::<Result<_, _>>().map_err(Into::into)
}

/// [`delete_checkpoints_where`] for every checkpoint taken in `dir`, which may be gone already.
fn delete_checkpoints_in(
    conn: &Connection,
    dir: &Path,
) -> Result<Vec<DeletedCheckpoint>, StoreError> {
    let resolve = |path: &Path| {
        fs::canonicalize(path)
            .or_else(|_| match (path.parent(), path.file_name()) {
                (Some(parent), Some(name)) => Ok(fs::canonicalize(parent)?.join(name)),
                _ => Err(std::io::Error::from(std::io::ErrorKind::NotFound)),
            })
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let recorded: Vec<String> = conn
        .prepare("SELECT DISTINCT exec_dir FROM checkpoints WHERE exec_dir IS NOT NULL")?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let dir = resolve(dir);
    let mut deleted = Vec::new();
    for exec_dir in recorded {
        if resolve(Path::new(&exec_dir)) == dir {
            deleted.extend(delete_checkpoints_where(
                conn,
                "exec_dir = ?1",
                params![exec_dir],
            )?);
        }
    }
    Ok(deleted)
}

/// Lets git reclaim the snapshots of deleted checkpoints. Best effort: the repository may be
/// gone, and a leftover ref only costs disk space.
fn delete_checkpoint_refs(deleted: &[DeletedCheckpoint]) {
    for cp in deleted {
        crate::rewind::delete_ref(&cp.project_root, &cp.ref_name);
    }
}

/// Returns the current Unix timestamp in milliseconds.
pub fn now_ms() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(i64::MAX)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::env;
    use uuid::Uuid;

    #[test]
    fn message_undo_keeps_prefix_and_rejects_stale_targets() {
        let store = SqliteStore::open_in_memory().unwrap();
        let run = sample_run("edit-test", 100);
        store.insert_run(&run).unwrap();
        for (i, (role, text)) in [
            ("hunter", "first reply"),
            ("user", "old request"),
            ("hunter", "old answer"),
        ]
        .iter()
        .enumerate()
        {
            store
                .append_event(
                    &run.id,
                    i as i64,
                    role,
                    &AgentEvent::TextDelta {
                        text: text.to_string(),
                    },
                )
                .unwrap();
        }
        let (elsewhere, own) = (Path::new("/"), UserText::from("replacement "));
        let own = [own.accept(elsewhere, elsewhere).unwrap()];
        let undo = |target, seen| {
            crate::rewind::Messages::find(&store, &run, target, seen, &own)?
                .take_back(&store, &run, false)
        };
        let now = || store.get_run(&run.id).unwrap().unwrap();
        let said = || -> Vec<i64> {
            let events = store.list_events(&run.id).unwrap();
            crate::engine::active_transcript(events)
                .1
                .iter()
                .map(|e| e.seq)
                .collect()
        };
        assert!(undo(0, 2).is_err(), "a message of the agent");
        assert!(
            undo(1, 0).is_err(),
            "words of the user that nobody has seen here"
        );
        // The agent went on since the user last looked: that goes with the message.
        store.set_session_id(&run.id, "thread-1").unwrap();
        store
            .save_conversation_history(&run.id, "hunter", "[1]")
            .unwrap();
        assert_eq!(undo(1, 1).unwrap(), 3);
        let ctx = now().compacted_context.unwrap();
        assert!(
            ctx.contains("first reply")
                && !ctx.contains("old request")
                && !ctx.contains("old answer")
        );
        assert_eq!((now().session_id, said()), (None, vec![0]));
        assert!(undo(1, 3).is_err());
        let replace = |seq| {
            let text = "replacement".into();
            store
                .append_event(&run.id, seq, "user", &AgentEvent::TextDelta { text })
                .unwrap();
        };
        replace(4);
        assert_eq!(said(), [0, 4]);

        // Taken back again, everything is as it was, also what the agent knew.
        let back = |marker| crate::rewind::bring_back(&store, &run, marker);
        assert!(back(2).is_err());
        back(3).unwrap();
        assert_eq!(said(), [0, 1, 2]);
        assert_eq!(now().session_id.as_deref(), Some("thread-1"));
        assert_eq!(now().compacted_context, None);
        assert_eq!(
            store
                .load_conversation_history(&run.id, "hunter")
                .unwrap()
                .as_deref(),
            Some("[1]")
        );
        assert!(back(3).is_err(), "once");

        // Another provider, or the same one in another directory, cannot go on in that session.
        // The agent is told what was said instead.
        let elsewhere = |change: &dyn Fn()| {
            let last = store.list_events(&run.id).unwrap().last().unwrap().seq;
            store.set_session_id(&run.id, "thread-1").unwrap();
            store
                .save_conversation_history(&run.id, "hunter", "[1]")
                .unwrap();
            let marker = undo(1, last).unwrap();
            change();
            store.set_session_id(&run.id, "thread-2").unwrap();
            back(marker).unwrap();
            assert_eq!(said(), [0, 1, 2]);
            assert_eq!(now().session_id, None);
            let history = store.load_conversation_history(&run.id, "hunter");
            assert_eq!(history.unwrap(), None);
            let told = now().compacted_context.unwrap();
            for text in ["first reply", "old request", "old answer"] {
                assert!(told.contains(text), "{told}");
            }
        };
        let provider = now().provider;
        elsewhere(&|| {
            let other = ProviderId::CODEX;
            assert_ne!(other, provider);
            assert!(crate::engine::switch_run_backend(&store, &run.id, other, None).unwrap());
        });
        assert_eq!(now().provider, ProviderId::CODEX);
        elsewhere(&|| {
            store
                .set_last_exec_dir(&run.id, Path::new("/elsewhere"))
                .unwrap()
        });
        let next = store.list_events(&run.id).unwrap().last().unwrap().seq + 1;

        // Only the newest undo comes back.
        assert_eq!(undo(1, next - 1).unwrap(), next);
        replace(next + 1);
        // The page has not heard yet that this one was recorded, but the user has sent it.
        assert_eq!(undo(-1, next).unwrap(), next + 2);
        assert!(now().compacted_context.is_none());
        assert!(undo(-1, next + 2).is_err());
        assert!(back(next).is_err());
        back(next + 2).unwrap();
        assert_eq!(said(), [0, next + 1]);
    }

    #[test]
    fn board_scopes_identity_visibility_and_decisions() {
        use serde_json::json;
        let db = SqliteStore::open_in_memory().unwrap();
        for (id, bot) in [
            ("a", "alpha"),
            ("h", "hunter"),
            ("h2", "hunter"),
            ("s", "scout"),
            ("other", "hunter"),
            ("dm", "hunter"),
            ("child", "alpha"),
        ] {
            let mut r = sample_run(id, 1);
            r.bot_id = Some(bot.into());
            if id == "other" {
                r.project_root = "/tmp/other".into();
            }
            if id == "dm" {
                r.trigger = Some("bot_chat".into());
            }
            if id == "child" {
                r.parent_run_id = Some("a".into());
            }
            db.insert_run(&r).unwrap();
        }
        let read = |r, b| db.board_tool(r, b, "read_board", json!({})).unwrap()["entries"].clone();
        let post = |r, b| db.board_tool(r, b, "post_board", json!({"body":"note"}));
        assert!(post("child", "alpha").is_err());
        assert!(post("a", "hunter").is_err());
        assert!(post("dm", "hunter").is_err());
        assert!(db
            .board_tool(
                "a",
                "alpha",
                "post_board",
                json!({"body":"fake","sender":"hunter"})
            )
            .is_err());
        post("a", "alpha").unwrap();
        db.editor_board("h", Some(json!({"body":"owner"})), None)
            .unwrap();
        let id = db
            .board_tool(
                "a",
                "alpha",
                "send_bot_message",
                json!({"recipient":"hunter","body":"review?","request":true}),
            )
            .unwrap()["id"]
            .clone();
        assert_eq!(read("h2", "hunter")[0]["status"], "pending");
        assert_eq!(read("s", "scout").as_array().unwrap().len(), 2);
        assert_eq!(read("other", "hunter"), json!([]));
        assert_eq!(read("dm", "hunter"), json!([]));
        let answer = |r, b| {
            db.board_tool(
                r,
                b,
                "respond_request",
                json!({"id":id,"accept":false,"body":"busy"}),
            )
        };
        assert!(answer("a", "alpha").is_err());
        assert!(answer("other", "hunter").is_err());
        answer("h", "hunter").unwrap();
        assert!(answer("h2", "hunter").is_err());
        assert_eq!(read("a", "alpha")[0]["status"], "declined");
        assert_eq!(read("a", "alpha")[0]["answer"], "busy");
    }

    #[test]
    fn routine_creation_only_from_top_level_alpha() {
        let db = SqliteStore::open_in_memory().unwrap();
        for (id, bot, trigger) in [
            ("a", "alpha", "bot_chat"),
            ("h", "hunter", "bot_chat"),
            ("s", "alpha", "routine"),
            ("c", "alpha", "subagent"),
            ("r", "alpha", "room"),
        ] {
            let mut run = sample_run(id, 1);
            run.bot_id = Some(bot.into());
            run.trigger = Some(trigger.into());
            if id == "c" {
                run.parent_run_id = Some("a".into());
            }
            db.insert_run(&run).unwrap();
            let result=db.alpha_routine(id,serde_json::json!({"name":"review","bot":"hunter","prompt":"look","cron":"0 9 * * *"}));
            assert_eq!(result.is_ok(), id == "a");
        }
        assert_eq!(db.routines(None).unwrap()["routines"][0]["author"], "alpha");
        db.alpha_routine("a", serde_json::json!({"name":"once","bot":"hunter","prompt":"look","at":"2999-01-31T09:00"}))
            .unwrap();
        assert!(db.routines(None).unwrap()["routines"][0]["at"].is_i64());
    }

    pub(crate) fn sample_run(id: &str, created_at_ms: i64) -> RunRecord {
        RunRecord {
            routing: None,
            bot_id: None,
            bot_revision_id: None,
            project_id: None,
            trigger: None,
            id: id.to_owned(),
            parent_run_id: None,
            role_name: "hunter".to_owned(),
            project_root: PathBuf::from("/tmp/repo"),
            prompt: format!("task {id}"),
            provider: ProviderId::OPENCODE,
            watchdog: Some(ProviderId::CLAUDE),
            status: RunStatus::Queued,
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
            created_at_ms,
            updated_at_ms: created_at_ms,
            summary: None,
            error: None,
            worktree_path: None,
            branch_name: None,
            base_branch: None,
            name: None,
        }
    }

    #[test]
    fn turn_identity_is_pinned_across_child_and_refreshed_on_continue() {
        let db = SqliteStore::open_in_memory().unwrap();
        let mut run = sample_run("root", 1);
        run.role_name = "alpha".into();
        db.pin_identity(&mut run).unwrap();
        db.insert_run(&run).unwrap();
        let old = db.begin_bot_turn(&mut run, true).unwrap().unwrap();
        assert_eq!(run.bot_id.as_deref(), Some("alpha"));
        let mut child = sample_run("child", 2);
        child.parent_run_id = Some(run.id.clone());
        db.pin_identity(&mut child).unwrap();
        assert_eq!(child.project_id, run.project_id);
        let mut next = old.profile;
        next.instructions = "next".into();
        db.change_bot(
            &crate::actor::ActorContext::user(),
            profiles::BotChange::Save {
                id: "alpha".into(),
                base: Some(old.id),
                profile: Box::new(next),
            },
        )
        .unwrap();
        db.begin_bot_turn(&mut run, false).unwrap();
        assert_ne!(run.bot_revision_id, child.bot_revision_id);
        child.project_root = "/unrelated".into();
        assert!(db.pin_identity(&mut child).is_err());
    }

    #[test]
    fn the_list_of_other_sessions_does_not_read_like_a_request() {
        let mut run = sample_run("0123456789", 1);
        run.summary = None;
        run.prompt = "[image: /data/attachments/draft/a.png]\n[image: /b.png] Copy the text".into();
        let list = super::identity::format_bot_runs_awareness(&[run]).unwrap();
        assert!(list.contains(") \"Copy the text\"\n"), "{list}");
        assert!(!list.contains(".png"), "{list}");
        // The message of the user comes right after it.
        assert!(
            list.ends_with("End of the list of other sessions.\n"),
            "{list}"
        );
    }

    #[test]
    fn bot_chat_skips_projects_and_recent_bot_runs_keeps_legacy_alpha_without_subagents() {
        let db = SqliteStore::open_in_memory().unwrap();
        let mut bot_chat = sample_run("bc1", 10);
        bot_chat.role_name = "alpha".into();
        bot_chat.bot_id = Some("alpha".into());
        bot_chat.trigger = Some("bot_chat".into());
        bot_chat.project_root = PathBuf::from("/tmp/bot-chat-ws");
        db.pin_identity(&mut bot_chat).unwrap();
        assert!(bot_chat.project_id.is_none());
        db.insert_run(&bot_chat).unwrap();

        let proj_count: i64 = db
            .lock_conn()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM projects", [], |r| r.get(0))
            .unwrap();
        assert_eq!(proj_count, 0);

        let mut legacy = sample_run("legacy-alpha", 20);
        legacy.role_name = "alpha".into();
        legacy.bot_id = None;
        db.insert_run(&legacy).unwrap();

        let mut sub = sample_run("child-sub", 30);
        sub.parent_run_id = Some("bc1".into());
        sub.bot_id = Some("alpha".into());
        sub.trigger = Some("subagent".into());
        db.insert_run(&sub).unwrap();

        let visible: Vec<String> = db
            .recent_bot_runs("alpha", Some("bc1"), 10)
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(visible, vec!["legacy-alpha"]);
    }
    #[test]
    fn failed_runs_leave_no_memory_behind() {
        let db = SqliteStore::open_in_memory().unwrap();
        let run = sample_run("learn", 1);
        db.insert_run(&run).unwrap();
        db.update_run_status("learn", RunStatus::Running, None, None)
            .unwrap();
        db.append_event(
            "learn",
            0,
            "hunter",
            &AgentEvent::ToolResult {
                name: "toolu_01Fsf4".into(),
                output: "missing fixture".into(),
                is_error: true,
            },
        )
        .unwrap();
        db.update_run_status("learn", RunStatus::Failed, None, Some("missing fixture"))
            .unwrap();
        assert!(db
            .list_memories(&run.project_root, None, 50)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn upgrade_archives_automatic_lessons_and_keeps_written_notes() {
        let db = SqliteStore::open_in_memory().unwrap();
        let run = sample_run("r", 1);
        db.insert_run(&run).unwrap();
        let root = run.project_root.clone();
        let written = db
            .add_memory(
                &root,
                None,
                MemoryKind::Gotcha,
                "Use the install script",
                "Why",
                &[],
                &[],
                false,
            )
            .unwrap();
        let learned = ["learned".to_owned()];
        let noise = db
            .add_captured_memory(
                &run,
                MemoryKind::Gotcha,
                "Handle 'toolu_1' failure early",
                "x",
                &learned,
            )
            .unwrap();
        let kept = db
            .add_captured_memory(
                &run,
                MemoryKind::Gotcha,
                "Pinned by a person",
                "y",
                &learned,
            )
            .unwrap();
        db.upsert_run_handoff(&root, "r", "Finished work", "Done", &[], &[])
            .unwrap();
        // Older builds stored their own merge log as if a person had written it.
        db.add_memory(
            &root,
            None,
            MemoryKind::Decision,
            "Merged Zephyr-3 (dingo/8f7b -> main)",
            "z",
            &["merge".to_owned()],
            &[],
            false,
        )
        .unwrap();
        {
            let mut conn = db.lock_conn().unwrap();
            conn.execute("UPDATE memories SET pinned=1 WHERE id=?", [kept.id])
                .unwrap();
            // Development builds left databases at 19 and 20 that had only one of the two
            // later changes. Running a change again must not lose a note.
            for version in [18, 19, 20] {
                if version < 20 {
                    conn.execute_batch("ALTER TABLE checkpoints DROP COLUMN end_sha")
                        .unwrap();
                }
                set_user_version(&conn, version).unwrap();
                migrate_schema(&mut conn).unwrap();
                assert_eq!(read_user_version(&conn).unwrap(), CURRENT_SCHEMA_VERSION);
                assert!(table_columns(&conn, "checkpoints")
                    .unwrap()
                    .contains("end_sha"));
            }
        }
        let ids = |entries: Vec<MemoryEntry>| entries.iter().map(|m| m.id).collect::<Vec<_>>();
        assert_eq!(
            ids(db.list_notes(&root, 50).unwrap()),
            vec![kept.id, written.id]
        );
        assert!(!ids(db.list_memories(&root, None, 50).unwrap()).contains(&noise.id));
        assert!(db
            .recall(&root, None, "toolu_1", None, 12, false)
            .unwrap()
            .is_empty());
        // Archived, not deleted.
        assert_eq!(db.get_memory(noise.id).unwrap().unwrap().source, "archived");
    }

    #[test]
    fn fresh_v9_store_supports_bots_revisions_and_project_links() {
        let db = SqliteStore::open_in_memory().unwrap();
        assert_eq!(db.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);
        let conn = db.lock_conn().unwrap();
        conn.execute_batch(
            "INSERT INTO projects(id, root, name, created_at_ms) VALUES (1, '/repo', 'repo', 1);
             INSERT INTO bots(id, name, role_id, created_at_ms, updated_at_ms) VALUES ('b', 'Atlas', 'provider', 1, 1);
             INSERT INTO bot_revisions(bot_id, version, config_json, author, created_at_ms) VALUES ('b', 1, '{}', 'user', 1);
             INSERT INTO bot_projects(bot_id, project_id, created_at_ms) VALUES ('b', 1, 1);",
        ).unwrap();
        let defaults: (String, String, String, i64) = conn
            .query_row(
                "SELECT b.approval_mode, b.status, r.status, p.enabled FROM bots b
             JOIN bot_revisions r ON r.bot_id = b.id JOIN bot_projects p ON p.bot_id = b.id",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            defaults,
            ("auto".into(), "active".into(), "pending".into(), 1)
        );
        assert!(conn
            .execute("UPDATE bots SET approval_mode = 'invalid'", [])
            .is_err());
        assert!(conn
            .execute("UPDATE bot_revisions SET author = 'bot'", [])
            .is_err());
        conn.execute("DELETE FROM bots WHERE id = 'b'", []).unwrap();
        let remaining: i64 = conn
            .query_row(
                "SELECT (SELECT COUNT(*) FROM bot_revisions WHERE bot_id='b') + (SELECT COUNT(*) FROM bot_projects WHERE bot_id='b')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0);
    }

    #[test]
    fn v8_migration_deduplicates_project_aliases_and_preserves_legacy_rows() {
        let db = SqliteStore::open_in_memory().unwrap();
        let root = fs::canonicalize(env::temp_dir()).unwrap();
        let missing = root.join(Uuid::new_v4().to_string());
        for (id, path) in [
            ("a", root.clone()),
            ("alias", root.join(".")),
            ("gone", missing.clone()),
        ] {
            let mut run = sample_run(id, 1);
            run.project_root = path;
            db.insert_run(&run).unwrap();
        }
        let note = db
            .add_memory(
                &root,
                None,
                MemoryKind::Decision,
                "Choice",
                "Details",
                &[],
                &[],
                false,
            )
            .unwrap();
        let handoff = db
            .add_memory(
                &root,
                Some("a"),
                MemoryKind::Handoff,
                "Report",
                "Finished",
                &[],
                &[],
                false,
            )
            .unwrap();
        {
            let mut conn = db.lock_conn().unwrap();
            conn.execute_batch(
                "DROP TABLE bot_projects;
                 DROP TABLE bot_revisions;
                 DROP TABLE bots;
                 DROP TABLE projects;
                 ALTER TABLE runs DROP COLUMN bot_id;
                 ALTER TABLE runs DROP COLUMN bot_revision_id;
                 ALTER TABLE runs DROP COLUMN project_id;
                 ALTER TABLE runs DROP COLUMN trigger;
                 ALTER TABLE memories DROP COLUMN bot_id;
                 ALTER TABLE memories DROP COLUMN source;
                 ALTER TABLE workflow_runs DROP COLUMN bot_id;
                 ALTER TABLE workflow_runs DROP COLUMN project_id;
                 INSERT INTO workflow_runs(id, workflow_name, task, project_root, status, created_at_ms)
                    VALUES ('wf', 'plan', 'task', '/repo', 'completed', 1);
                 PRAGMA user_version = 8;",
            ).unwrap();
            migrate_schema(&mut conn).unwrap();
            // A retry with the v9 columns already present must preserve the same links.
            conn.execute_batch("PRAGMA user_version = 8").unwrap();
            migrate_schema(&mut conn).unwrap();
            let count: i64 = conn
                .query_row("SELECT COUNT(*) FROM projects", [], |row| row.get(0))
                .unwrap();
            assert_eq!(count, 2);
            let unchanged: bool = conn.query_row(
                "SELECT bot_id IS NULL AND project_id IS NULL FROM workflow_runs WHERE id = 'wf'",
                [], |row| row.get(0),
            ).unwrap();
            assert!(unchanged);
        }
        assert_eq!(db.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);
        let run = db.get_run("a").unwrap().unwrap();
        assert!(run.bot_id.is_none() && run.bot_revision_id.is_none() && run.trigger.is_none());
        assert!(run.project_id.is_some());
        assert_eq!(
            db.get_run("alias").unwrap().unwrap().project_id,
            run.project_id
        );
        let gone = db.get_run("gone").unwrap().unwrap();
        assert_ne!(gone.project_id, run.project_id);
        assert_eq!(gone.project_root, missing);
        assert_eq!(db.get_memory(note.id).unwrap().unwrap(), note);
        let migrated = db.get_memory(handoff.id).unwrap().unwrap();
        assert_eq!(migrated.source, "handoff");
        assert_eq!(migrated.bot_id, None);
        assert_eq!(migrated.body, "Finished");
        let conn = db.lock_conn().unwrap();
        for record in [run, gone] {
            let stored: String = conn
                .query_row(
                    "SELECT root FROM projects WHERE id = ?1",
                    [record.project_id.unwrap()],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(stored, record.project_root.to_string_lossy());
        }
    }

    #[test]
    fn legacy_json_defaults_to_null_identities_and_human_memory() {
        let run = sample_run("old", 1);
        let mut old = serde_json::to_value(&run).unwrap();
        for key in ["bot_id", "bot_revision_id", "project_id", "trigger"] {
            old.as_object_mut().unwrap().remove(key);
        }
        assert_eq!(serde_json::from_value::<RunRecord>(old).unwrap(), run);
        let db = SqliteStore::open_in_memory().unwrap();
        let entry = db
            .add_memory(
                &run.project_root,
                None,
                MemoryKind::Gotcha,
                "Old",
                "Note",
                &[],
                &[],
                false,
            )
            .unwrap();
        let mut old = serde_json::to_value(&entry).unwrap();
        old.as_object_mut().unwrap().remove("bot_id");
        old.as_object_mut().unwrap().remove("source");
        assert_eq!(serde_json::from_value::<MemoryEntry>(old).unwrap(), entry);
    }

    #[test]
    fn upgrades_both_v4_layouts_without_losing_routing_or_receipts() {
        for with_routing in [true, false] {
            let db = SqliteStore::open_in_memory().unwrap();
            let mut run = sample_run("existing", 1);
            if with_routing {
                run.routing = Some(crate::config::RoleModelConfig::default());
            }
            db.insert_run(&run).unwrap();
            db.claim_follow("existing", "sent").unwrap();
            db.finish_follow("existing", "sent", true).unwrap();
            {
                let mut conn = db.lock_conn().unwrap();
                let sql = if with_routing {
                    "DROP TABLE follow_receipts"
                } else {
                    "ALTER TABLE runs DROP COLUMN routing_json"
                };
                conn.execute_batch(sql).unwrap();
                conn.execute_batch("PRAGMA user_version = 4").unwrap();
                migrate_schema(&mut conn).unwrap();
            }
            assert_eq!(db.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);
            assert_eq!(
                db.get_run("existing").unwrap().unwrap().routing.is_some(),
                with_routing
            );
            assert_eq!(
                db.claim_follow("existing", "sent").unwrap(),
                (!with_routing).then_some(true)
            );
        }
    }

    #[test]
    fn follow_receipts_block_replays_and_release_rejections() {
        let db = SqliteStore::open_in_memory().unwrap();
        db.insert_run(&sample_run("a", 1)).unwrap();
        assert_eq!(db.claim_follow("a", "one").unwrap(), None);
        assert_eq!(db.claim_follow("a", "one").unwrap(), Some(false));
        db.finish_follow("a", "one", false).unwrap();
        assert_eq!(db.claim_follow("a", "one").unwrap(), None);
        db.finish_follow("a", "one", true).unwrap();
        assert_eq!(db.claim_follow("a", "one").unwrap(), Some(true));
        assert_eq!(db.claim_follow("a", "two").unwrap(), None);

        // Simulate daemon crash leaving `two` at accepted=0: recover_stale_runs releases it
        // while preserving confirmed receipt `one`.
        db.recover_stale_runs(None).unwrap();
        assert_eq!(db.claim_follow("a", "two").unwrap(), None);
        assert_eq!(db.claim_follow("a", "one").unwrap(), Some(true));
    }

    #[test]
    fn transition_run_status_enforces_lifecycle_and_is_idempotent() {
        let store = SqliteStore::open_in_memory().expect("open store");
        store
            .insert_run(&sample_run("run-t", 100))
            .expect("insert run");
        store
            .update_run_status("run-t", RunStatus::ReadyForMerge, None, None)
            .expect("seed status");

        store
            .transition_run_status("run-t", RunStatus::Completed, Some("merged"), None)
            .expect("ready_for_merge -> completed");
        // Same-state re-apply is a no-op and keeps the summary.
        store
            .transition_run_status("run-t", RunStatus::Completed, Some("again"), None)
            .expect("idempotent");
        let run = store.get_run("run-t").expect("get").expect("exists");
        assert_eq!(run.status, RunStatus::Completed);
        assert_eq!(run.summary.as_deref(), Some("merged"));

        let err = store
            .transition_run_status("run-t", RunStatus::Verifying, None, None)
            .expect_err("completed -> verifying is invalid");
        assert!(matches!(err, StoreError::InvalidTransition { .. }));
        assert!(matches!(
            store.transition_run_status("nope", RunStatus::Running, None, None),
            Err(StoreError::RunNotFound(_))
        ));
    }

    #[test]
    fn cleanup_keeps_the_last_directory_for_sessions_created_before_v6() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.insert_run(&sample_run("old", 100)).unwrap();
        let worktree = Path::new("/tmp/wt/old");
        store
            .set_worktree("old", worktree, "dingo/old", "main")
            .unwrap();
        store.set_session_id("old", "thread").unwrap();
        assert_eq!(store.last_exec_dir("old").unwrap(), None);
        store.clear_worktree("old").unwrap();
        store.clear_worktree("old").unwrap();
        assert_eq!(
            store.last_exec_dir("old").unwrap().as_deref(),
            Some(worktree)
        );
        let run = store.get_run("old").unwrap().unwrap();
        assert!(run.worktree_path.is_none());
        assert_eq!(run.session_id.as_deref(), Some("thread"));
    }

    #[test]
    fn persists_runs_status_usage_events_and_verifications() {
        let store = SqliteStore::open_in_memory().expect("open in-memory store");

        let mut run1 = sample_run("run-1", 100);
        run1.role_name = "alpha".to_owned();
        let mut child = sample_run("run-2", 200);
        child.parent_run_id = Some("run-1".to_owned());

        store.insert_run(&run1).expect("insert run1");
        store.insert_run(&child).expect("insert child");

        store
            .set_worktree("run-1", Path::new("/tmp/wt/run-1"), "dingo/run-1", "main")
            .expect("set worktree");

        store
            .update_run_status("run-1", RunStatus::Running, None, None)
            .expect("update to running");
        store
            .add_usage("run-1", 100, 25, 60, 10)
            .expect("add usage 1");
        store
            .add_usage("run-1", 50, 15, 30, 0)
            .expect("add usage 2");
        store
            .set_session_id("run-1", "sess-123")
            .expect("set session id");
        store
            .update_run_status("run-1", RunStatus::ReadyForMerge, Some("All good"), None)
            .expect("update to ready_for_merge");

        store
            .append_event(
                "run-1",
                0,
                "alpha",
                &AgentEvent::Started {
                    cli: ProviderId::OPENCODE,
                    model: None,
                    session_id: None,
                },
            )
            .expect("append event 0");
        store
            .append_event(
                "run-1",
                1,
                "watchdog",
                &AgentEvent::TextDelta {
                    text: "OK".to_owned(),
                },
            )
            .expect("append event 1");

        store
            .record_verification(
                "run-1",
                &VerificationResult {
                    command: "cargo test".to_owned(),
                    exit_code: 0,
                    stdout: "ok".to_owned(),
                    stderr: String::new(),
                    passed: true,
                    not_run: false,
                },
            )
            .expect("record verification");

        let fetched = store
            .get_run("run-1")
            .expect("get run-1")
            .expect("run-1 exists");
        assert_eq!(fetched.role_name, "alpha");
        assert_eq!(fetched.status, RunStatus::ReadyForMerge);
        assert_eq!(fetched.input_tokens, 150);
        assert_eq!(fetched.output_tokens, 40);
        assert_eq!(fetched.cache_read_tokens, 90);
        assert_eq!(fetched.cache_write_tokens, 10);
        assert_eq!(fetched.session_id.as_deref(), Some("sess-123"));
        assert_eq!(fetched.summary.as_deref(), Some("All good"));

        store
            .set_compacted_context("run-1", "Compacted digest")
            .expect("compact context");
        let after_compact = store
            .get_run("run-1")
            .expect("get compacted")
            .expect("exists");
        assert_eq!(
            after_compact.compacted_context.as_deref(),
            Some("Compacted digest")
        );
        assert!(after_compact.session_id.is_none());

        let children = store.list_children("run-1").expect("list children");
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].id, "run-2");

        let events = store.list_events("run-1").expect("list events");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].role, "alpha");
        assert_eq!(events[1].role, "watchdog");

        let verifications = store
            .list_verifications("run-1")
            .expect("list verifications");
        assert_eq!(verifications.len(), 1);
        assert!(verifications[0].passed);
    }

    #[test]
    fn migrates_phase1_schema_and_supports_prefix_lookup() {
        let db_path = env::temp_dir().join(format!("dingo-migrate-{}.db", Uuid::new_v4()));
        {
            let conn = Connection::open(&db_path).expect("create legacy db");
            conn.execute_batch(&old_names::before(
                r#"
                CREATE TABLE runs (
                    id TEXT PRIMARY KEY,
                    project_root TEXT NOT NULL,
                    prompt TEXT NOT NULL,
                    provider TEXT NOT NULL,
                    watchdog TEXT,
                    status TEXT NOT NULL,
                    merge_policy TEXT NOT NULL,
                    input_tokens INTEGER NOT NULL DEFAULT 0,
                    output_tokens INTEGER NOT NULL DEFAULT 0,
                    created_at_ms INTEGER NOT NULL,
                    updated_at_ms INTEGER NOT NULL,
                    summary TEXT,
                    error TEXT
                );
                CREATE TABLE events (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
                    seq INTEGER NOT NULL,
                    event_type TEXT NOT NULL,
                    payload_json TEXT NOT NULL,
                    created_at_ms INTEGER NOT NULL
                );
                INSERT INTO runs (
                    id, project_root, prompt, provider, watchdog, status, merge_policy,
                    input_tokens, output_tokens, created_at_ms, updated_at_ms
                ) VALUES (
                    'abc12345-0000', '/tmp/p', 'legacy', 'opencode', 'claude', 'ready_for_merge',
                    'manual_approval', 10, 5, 100, 100
                );
                "#,
            ))
            .expect("seed phase 1 schema");
        }

        let store = SqliteStore::open(&db_path).expect("open and migrate");
        let legacy = store
            .find_run_by_prefix("abc12345")
            .expect("lookup by prefix")
            .expect("legacy run exists");
        assert_eq!(legacy.id, "abc12345-0000");
        assert_eq!(legacy.role_name, "hunter");
        assert!(legacy.parent_run_id.is_none());

        store
            .insert_run(&sample_run("abc12345-1111", 200))
            .expect("insert second matching prefix");
        let err = store
            .find_run_by_prefix("abc12345")
            .expect_err("ambiguous prefix");
        assert!(matches!(err, StoreError::AmbiguousRunId(_)));

        let exact = store
            .find_run_by_prefix("abc12345-1111")
            .expect("exact lookup")
            .expect("exact match");
        assert_eq!(exact.id, "abc12345-1111");

        let _ = fs::remove_file(&db_path);
    }

    #[test]
    fn records_lists_and_deletes_checkpoints() {
        let store = SqliteStore::open_in_memory().expect("open store");
        store
            .insert_run(&sample_run("run-cp", 100))
            .expect("insert run");

        let cp1 = store
            .record_checkpoint(
                "run-cp",
                1,
                "refs/dingo/checkpoints/run-cp/1",
                Some("sha1"),
                "turn 1",
                Path::new("/repo/wt"),
            )
            .expect("cp1");
        let cp2 = store
            .record_checkpoint(
                "run-cp",
                2,
                "refs/dingo/checkpoints/run-cp/2",
                Some("sha2"),
                "turn 2",
                Path::new("/repo/wt"),
            )
            .expect("cp2");

        let listed = store.list_checkpoints("run-cp").expect("list cps");
        assert_eq!(listed, vec![cp2.clone(), cp1.clone()]);

        store
            .delete_checkpoints_since("run-cp", cp2.id)
            .expect("delete since cp2");
        let remaining = store.list_checkpoints("run-cp").expect("list remaining");
        assert_eq!(remaining, vec![cp1]);

        store
            .set_worktree("run-cp", Path::new("/repo/wt"), "dingo/run-cp", "main")
            .expect("set worktree");
        store.clear_worktree("run-cp").expect("clear worktree");
        assert!(store.list_checkpoints("run-cp").unwrap().is_empty());
    }

    #[test]
    fn searches_forks_and_deletes_runs() {
        let store = SqliteStore::open_in_memory().expect("open store");
        let mut r1 = sample_run("11111111-aaaa", 100);
        r1.bot_id = Some("bot-1".to_owned());
        r1.bot_revision_id = Some(23);
        r1.project_id = Some(12);
        r1.trigger = Some("manual".to_owned());
        r1.prompt = "Design dark theme tokens".to_owned();
        r1.summary = Some("Added CSS variables".to_owned());
        r1.session_id = Some("upstream-sess".to_owned());
        store.insert_run(&r1).expect("insert r1");
        store
            .append_event(
                &r1.id,
                0,
                "hunter",
                &AgentEvent::TextDelta {
                    text: "Updated palette constants".to_owned(),
                },
            )
            .expect("append event");

        let mut r2 = sample_run("22222222-bbbb", 200);
        r2.prompt = "Refactor SQLite queries".to_owned();
        store.insert_run(&r2).expect("insert r2");

        let by_prompt = store.search_runs("palette", 10).expect("search event");
        assert_eq!(by_prompt.len(), 1);
        assert_eq!(by_prompt[0].id, r1.id);

        let all = store.search_runs("", 10).expect("empty search");
        assert_eq!(all.len(), 2);

        let forked = store
            .fork_run("11111111", Some("Branch dark mode"))
            .expect("fork r1");
        assert_ne!(forked.id, r1.id);
        assert_eq!(store.get_run(&r1.id).unwrap().unwrap(), r1);
        assert_eq!(store.get_run(&forked.id).unwrap().unwrap(), forked);
        assert_eq!(forked.bot_id, r1.bot_id);
        assert_eq!(forked.bot_revision_id, r1.bot_revision_id);
        assert_eq!(forked.project_id, r1.project_id);
        assert_eq!(forked.trigger, r1.trigger);
        assert_eq!(forked.prompt, "Branch dark mode");
        assert_eq!(forked.status, RunStatus::Completed);
        assert!(forked.session_id.is_none());
        assert!(forked
            .compacted_context
            .as_deref()
            .unwrap_or("")
            .contains("Updated palette constants"));
        let forked_events = store.list_events(&forked.id).expect("forked events");
        assert_eq!(forked_events.len(), 1);

        store.delete_run(&forked.id).expect("delete fork");
        assert!(store.get_run(&forked.id).expect("get deleted").is_none());
    }

    #[test]
    fn generated_names_are_told_apart_from_chosen_ones() {
        let mut run = sample_run("name-check", 0);
        for (name, generated) in [
            (None, true),
            (Some("  "), true),
            (Some("Zephyr"), true),
            (Some("Rift-3"), CALLSIGN_POOL.contains(&"Rift")),
            (Some("Zephyr-12"), true),
            (Some("Zephyr-x"), false),
            (Some("Review"), false),
            (Some("Session refresh"), false),
        ] {
            run.name = name.map(str::to_owned);
            assert_eq!(run.has_generated_name(), generated, "{name:?}");
        }
    }

    #[test]
    fn callsign_generation_migration_backfill_lookup_and_rename() {
        let db_path = env::temp_dir().join(format!("dingo-callsign-{}.db", Uuid::new_v4()));
        {
            let conn = Connection::open(&db_path).expect("create legacy db");
            conn.execute_batch(&old_names::before(
                r#"
                CREATE TABLE runs (
                    id TEXT PRIMARY KEY,
                    project_root TEXT NOT NULL,
                    prompt TEXT NOT NULL,
                    provider TEXT NOT NULL,
                    watchdog TEXT,
                    status TEXT NOT NULL,
                    merge_policy TEXT NOT NULL,
                    input_tokens INTEGER NOT NULL DEFAULT 0,
                    output_tokens INTEGER NOT NULL DEFAULT 0,
                    created_at_ms INTEGER NOT NULL,
                    updated_at_ms INTEGER NOT NULL,
                    summary TEXT,
                    error TEXT
                );
                INSERT INTO runs (
                    id, project_root, prompt, provider, watchdog, status, merge_policy,
                    input_tokens, output_tokens, created_at_ms, updated_at_ms
                ) VALUES (
                    '11111111-aaaa', '/tmp/p', 'task 1', 'opencode', NULL, 'completed',
                    'manual_approval', 0, 0, 100, 100
                ), (
                    '22222222-bbbb', '/tmp/p', 'task 2', 'claude', NULL, 'completed',
                    'manual_approval', 0, 0, 200, 200
                );
                "#,
            ))
            .expect("seed legacy rows");
        }

        let store = SqliteStore::open(&db_path).expect("open and migrate");
        let r1 = store.get_run("11111111-aaaa").unwrap().unwrap();
        let r2 = store.get_run("22222222-bbbb").unwrap().unwrap();
        let n1 = r1.name.clone().expect("r1 backfilled callsign");
        let n2 = r2.name.clone().expect("r2 backfilled callsign");
        assert_ne!(n1.to_ascii_lowercase(), n2.to_ascii_lowercase());

        let found = store
            .find_run_by_prefix(&n1.to_ascii_lowercase())
            .expect("lookup by callsign")
            .expect("found by callsign");
        assert_eq!(found.id, r1.id);

        let renamed = store
            .rename_run(&n1, "Kestrel-9")
            .expect("rename to Kestrel-9");
        assert_eq!(renamed.display_name(), "Kestrel-9");
        let found_prefix = store
            .find_run_by_prefix("kestrel-9")
            .unwrap()
            .expect("found after rename");
        assert_eq!(found_prefix.id, r1.id);

        let err = store
            .rename_run(&r2.id, "kestrel-9")
            .expect_err("duplicate");
        assert!(matches!(err, StoreError::InvalidData(_)));

        let searched = store.search_runs("kestrel", 10).expect("search by name");
        assert_eq!(searched.len(), 1);
        assert_eq!(searched[0].id, r1.id);

        let mut used = HashSet::new();
        for c in CALLSIGN_POOL {
            used.insert(c.to_ascii_lowercase());
        }
        let overflow = generate_callsign("seed", &used);
        assert!(overflow.ends_with("-2"));

        let _ = fs::remove_file(&db_path);
    }

    #[test]
    fn persists_and_updates_todos() {
        let store = SqliteStore::open_in_memory().expect("open store");
        let run = sample_run("todo-root", 100);
        store.insert_run(&run).expect("insert run");

        assert!(store.get_todos(&run.id).expect("empty todos").is_empty());

        let items = vec![
            TodoItem {
                id: "1".to_owned(),
                content: "Add schema".to_owned(),
                status: TodoStatus::Completed,
            },
            TodoItem {
                id: "2".to_owned(),
                content: "Write tests".to_owned(),
                status: TodoStatus::InProgress,
            },
        ];
        store.set_todos(&run.id, &items).expect("set todos");
        assert_eq!(store.get_todos(&run.id).expect("get todos"), items);

        let updated = vec![TodoItem {
            id: "1".to_owned(),
            content: "Add schema".to_owned(),
            status: TodoStatus::Completed,
        }];
        store.set_todos(&run.id, &updated).expect("update todos");
        assert_eq!(store.get_todos(&run.id).expect("get updated"), updated);
    }

    #[test]
    fn recovers_stale_active_runs_on_startup() {
        let store = SqliteStore::open_in_memory().expect("open store");
        let mut r_running = sample_run("stale-run", 100);
        r_running.status = RunStatus::Running;
        store.insert_run(&r_running).expect("insert running");

        let mut r_done = sample_run("done-run", 200);
        r_done.status = RunStatus::Completed;
        store.insert_run(&r_done).expect("insert done");

        let recovered = store.recover_stale_runs(None).expect("recover stale");
        assert_eq!(recovered, 1);

        let after_stale = store.get_run("stale-run").unwrap().unwrap();
        assert_eq!(after_stale.status, RunStatus::Failed);
        assert_eq!(
            after_stale.error.as_deref(),
            Some("interrupted by daemon restart")
        );

        let after_done = store.get_run("done-run").unwrap().unwrap();
        assert_eq!(after_done.status, RunStatus::Completed);
    }

    #[test]
    fn no_way_to_write_a_note_keeps_a_key() {
        let store = SqliteStore::open_in_memory().unwrap();
        let root = Path::new("/tmp/keys");
        let key = "ghp_abcdefghij0123456789";
        let (title, body) = (format!("Deploy {key}"), format!("Use {key} to push"));
        let kind = MemoryKind::Gotcha;
        let run = sample_run("run-keys", 1);
        store.insert_run(&run).unwrap();

        let added = store.add_memory(root, None, kind, &title, &body, &[], &[], false);
        let id = added.unwrap().id;
        store
            .update_memory(id, kind, &title, &body, &[], &[], false)
            .unwrap();
        store
            .add_captured_memory(&run, kind, &title, &body, &[])
            .unwrap();
        for _ in 0..2 {
            store
                .upsert_run_handoff(root, &run.id, &title, &body, &[], &[])
                .unwrap();
        }
        for by in [None, Some(run.id.as_str())] {
            let note = scoped::Note {
                kind,
                title: &title,
                body: &body,
                tags: &[],
                files: &[],
                pinned: by.is_some(),
            };
            let saved = store
                .write_note(root, None, by, scoped::Scope::Project, note, 0, None)
                .unwrap();
            assert!(!saved.body.contains(key));
        }
        let conn = store.lock_conn().unwrap();
        for table in ["memories", "memories_fts"] {
            let sql = format!("SELECT count(*), sum(instr(title || body, ?1)) FROM {table}");
            let (rows, kept): (i64, i64) = conn
                .query_row(&sql, [key], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap();
            assert!(rows >= 3, "{table}: {rows}");
            assert_eq!(kept, 0, "{table}");
        }
    }

    #[test]
    fn persists_searches_upserts_and_deletes_memories() {
        let store = SqliteStore::open_in_memory().expect("open store");
        let proj = PathBuf::from("/tmp/dingo-mem-proj");
        let mut run = sample_run("run-1", 1);
        run.project_root = proj.clone();
        run.bot_id = Some("bot-1".to_owned());
        store.insert_run(&run).unwrap();
        let other_proj = PathBuf::from("/tmp/dingo-other-proj");

        let obs = store
            .add_memory(
                &proj,
                Some("run-1"),
                MemoryKind::Decision,
                "Use PKCE for OAuth",
                "Chosen because desktop CLI cannot keep a client secret.",
                &["auth".to_owned(), "oauth".to_owned()],
                &["src/auth.rs".to_owned()],
                true,
            )
            .expect("add decision");
        assert!(obs.pinned);
        assert_eq!(obs.kind, MemoryKind::Decision);

        let _other = store
            .add_memory(
                &other_proj,
                None,
                MemoryKind::Observation,
                "Other project note",
                "Should stay isolated from /tmp/dingo-mem-proj",
                &[],
                &[],
                false,
            )
            .expect("add other");

        let listed = store.list_memories(&proj, None, 10).expect("list memories");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, obs.id);

        let h1 = store
            .upsert_run_handoff(
                &proj,
                "run-1",
                "Initial handoff",
                "Step 1 done",
                &["handoff".to_owned()],
                &["src/auth.rs".to_owned()],
            )
            .expect("insert handoff");
        let h2 = store
            .upsert_run_handoff(
                &proj,
                "run-1",
                "Updated handoff",
                "Step 2 finished cleanly",
                &["handoff".to_owned()],
                &["src/auth.rs".to_owned(), "tests/auth.rs".to_owned()],
            )
            .expect("update handoff");
        assert_eq!(h1.id, h2.id);
        assert_eq!(h2.title, "Updated handoff");
        assert_eq!(h1.source, "handoff");
        assert_eq!(h2.source, "handoff");
        assert_eq!(h2.bot_id, run.bot_id);
        // Only FTS matches these non-contiguous tokens. A substring requires LIKE.
        for kind in [None, Some(MemoryKind::Handoff)] {
            for query in ["Updated cleanly", "pdated hand"] {
                let hits = store.search_memories(&proj, query, kind, 5).unwrap();
                assert_eq!(hits, vec![h2.clone()]);
            }
        }
        let edited = store
            .update_memory(
                h2.id,
                MemoryKind::Gotcha,
                "Manual",
                "Details",
                &[],
                &[],
                false,
            )
            .unwrap()
            .unwrap();
        assert_eq!(edited.source, "human");
        assert_eq!(edited.bot_id, run.bot_id);

        let hits = store
            .search_memories(&proj, "PKCE desktop", None, 5)
            .expect("search fts");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, obs.id);

        let symbol_hits = store
            .search_memories(&proj, "step-missing-nope", None, 5)
            .expect("empty search safe");
        assert!(symbol_hits.is_empty());

        assert!(store.delete_memory(h2.id).expect("delete memory"));
        assert!(store.get_memory(h2.id).expect("get deleted").is_none());
    }

    #[test]
    fn usage_rollup_counts_tools_by_scope() {
        let store = SqliteStore::open_in_memory().expect("open store");
        let mut root = sample_run("root", 1_000);
        root.provider = ProviderId::CLAUDE;
        root.input_tokens = 100;
        root.output_tokens = 10;
        store.insert_run(&root).expect("insert root");
        let mut child = sample_run("child", 2_000);
        child.parent_run_id = Some("root".to_owned());
        child.provider = ProviderId::OPENCODE;
        child.input_tokens = 50;
        child.cache_read_tokens = 25;
        store.insert_run(&child).expect("insert child");
        let mut other = sample_run("other", 9_000);
        other.provider = ProviderId::CLAUDE;
        other.project_root = PathBuf::from("/tmp/elsewhere");
        other.input_tokens = 7;
        store.insert_run(&other).expect("insert other");
        let call = AgentEvent::ToolCall {
            name: "bash".to_owned(),
            input: serde_json::json!({}),
        };
        store.append_event("root", 0, "hunter", &call).unwrap();
        store.append_event("child", 0, "hunter", &call).unwrap();
        store.append_event("child", 1, "hunter", &call).unwrap();

        let session = store
            .usage_rollup(UsageScope::Session, Some("root"), None, 0)
            .expect("session");
        assert_eq!(session.len(), 2);
        let claude = session
            .iter()
            .find(|r| r.provider == ProviderId::CLAUDE)
            .unwrap();
        assert_eq!(
            (claude.runs, claude.input_tokens, claude.tool_calls),
            (1, 100, 1)
        );
        let oc = session
            .iter()
            .find(|r| r.provider == ProviderId::OPENCODE)
            .unwrap();
        assert_eq!((oc.cache_read_tokens, oc.tool_calls), (25, 2));

        let project = store
            .usage_rollup(UsageScope::Project, None, Some(Path::new("/tmp/repo")), 0)
            .expect("project");
        assert_eq!(project.iter().map(|r| r.runs).sum::<usize>(), 2);

        let today = store
            .usage_rollup(UsageScope::Today, None, None, 5_000)
            .expect("today");
        assert_eq!(today.len(), 1);
        assert_eq!(today[0].input_tokens, 7);
    }

    #[test]
    fn fallback_usage_is_attributed_once_to_actual_backend_and_time() {
        let db = SqliteStore::open_in_memory().unwrap();
        let mut run = sample_run("u", 1);
        run.input_tokens = 9;
        db.insert_run(&run).unwrap();
        db.record_usage("u", Some("studio"), [10, 2, 0, 0]).unwrap();
        db.record_usage("u", Some("studio"), [20, 1, 0, 0]).unwrap();
        let rows = db.local_usage(2).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, "studio");
        assert_eq!(rows[0].1.input_tokens, 30);
        assert_eq!(rows[0].1.runs, 1);
        assert_eq!(
            db.local_usage(0)
                .unwrap()
                .iter()
                .map(|r| r.1.input_tokens)
                .sum::<u64>(),
            39
        );
    }
    #[test]
    fn aggregates_provider_usage_since_timestamp() {
        let store = SqliteStore::open_in_memory().expect("open store");
        let mut r1 = sample_run("u1", 1_000);
        r1.provider = ProviderId::ANTIGRAVITY;
        r1.input_tokens = 200;
        r1.output_tokens = 50;
        r1.cache_read_tokens = 1_000;
        store.insert_run(&r1).expect("insert r1");

        let mut r2 = sample_run("u2", 5_000);
        r2.provider = ProviderId::ANTIGRAVITY;
        r2.input_tokens = 300;
        r2.output_tokens = 100;
        r2.cache_read_tokens = 2_000;
        store.insert_run(&r2).expect("insert r2");

        let mut r3 = sample_run("u3", 6_000);
        r3.provider = ProviderId::CLAUDE_OAUTH;
        r3.input_tokens = 400;
        r3.output_tokens = 80;
        store.insert_run(&r3).expect("insert r3");

        let rollups = store.usage_by_provider_since(2_000).expect("rollup");
        assert_eq!(rollups.len(), 2);
        let ag = rollups
            .iter()
            .find(|r| r.provider == ProviderId::ANTIGRAVITY)
            .expect("antigravity rollup");
        assert_eq!(ag.runs, 1);
        assert_eq!(ag.input_tokens, 300);
        assert_eq!(ag.cache_read_tokens, 2_000);
    }

    #[test]
    fn a_new_database_can_be_opened_by_many_at_once() {
        for _ in 0..40 {
            let dir = env::temp_dir().join(format!("dingo-first-open-{}", Uuid::new_v4()));
            let path = dir.join("state.db");
            let start = std::sync::Barrier::new(6);
            std::thread::scope(|scope| {
                for _ in 0..6 {
                    scope.spawn(|| {
                        start.wait();
                        SqliteStore::open(&path).expect("open a new database");
                    });
                }
            });
            fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn user_version_migrations_run_once_and_store_is_clone_debug() {
        let db_path = env::temp_dir().join(format!("dingo-uversion-{}.db", Uuid::new_v4()));
        {
            let store = SqliteStore::open(&db_path).expect("open db");
            assert_eq!(
                store.schema_version().expect("schema version"),
                CURRENT_SCHEMA_VERSION
            );
            let cloned = store.clone();
            assert!(format!("{cloned:?}").contains("SqliteStore"));

            let run = sample_run("uv-run-1", 100);
            store.insert_run(&run).expect("insert via original");
            let fetched = cloned.get_run("uv-run-1").expect("get via clone");
            assert!(fetched.is_some());

            // Verify WAL, busy_timeout, and foreign_keys pragmas were configured on open.
            let conn = store.lock_conn().expect("lock");
            let journal_mode: String = conn
                .query_row("PRAGMA journal_mode", [], |r| r.get(0))
                .expect("journal_mode");
            assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
            let fk: i64 = conn
                .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
                .expect("foreign_keys");
            assert_eq!(fk, 1);
            let busy: i64 = conn
                .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
                .expect("busy_timeout");
            assert!(busy >= 5000);
        }

        // Reopen: since user_version == CURRENT_SCHEMA_VERSION, callsign backfill must NOT re-run
        // on a row whose `name` is NULL.
        let reopened = SqliteStore::open(&db_path).expect("reopen db");
        assert_eq!(
            reopened.schema_version().expect("schema version"),
            CURRENT_SCHEMA_VERSION
        );
        let after = reopened.get_run("uv-run-1").expect("get").expect("exists");
        assert!(after.name.is_none());

        let _ = fs::remove_file(&db_path);
        let _ = fs::remove_file(db_path.with_extension("db-wal"));
        let _ = fs::remove_file(db_path.with_extension("db-shm"));
    }

    #[test]
    fn a_database_of_either_build_23_gets_what_the_other_had() {
        for missing in [
            "ALTER TABLE routines DROP COLUMN at",
            "DROP TABLE decisions",
        ] {
            let path = env::temp_dir().join(format!("dingo-schema-23-{}.db", Uuid::new_v4()));
            drop(SqliteStore::open(&path).unwrap());
            {
                let conn = Connection::open(&path).unwrap();
                conn.execute_batch(missing).unwrap();
                set_user_version(&conn, 23).unwrap();
            }
            let store = SqliteStore::open(&path).unwrap();
            let conn = store.lock_conn().unwrap();
            assert!(table_columns(&conn, "routines").unwrap().contains("at"));
            assert!(table_columns(&conn, "decisions")
                .unwrap()
                .contains("run_id"));
            drop(conn);
            drop(store);
            let _ = fs::remove_file(&path);
        }
    }

    #[test]
    fn a_lead_has_active_children_until_the_last_one_ends() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.insert_run(&sample_run("lead", 1)).unwrap();
        assert!(!store.has_active_children("lead").unwrap());
        for id in ["one", "two"] {
            let mut child = sample_run(id, 2);
            child.parent_run_id = Some("lead".to_owned());
            child.status = RunStatus::Running;
            store.insert_run(&child).unwrap();
        }
        for (id, left) in [("one", true), ("two", false)] {
            store
                .transition_run_status(id, RunStatus::Failed, None, None)
                .unwrap();
            assert_eq!(store.has_active_children("lead").unwrap(), left);
        }
    }

    #[test]
    fn a_deleted_run_leaves_search_and_the_others_stay_in_it() {
        let store = SqliteStore::open_in_memory().expect("open store");
        for id in ["first", "second", "kept"] {
            store.insert_run(&sample_run(id, 100)).expect("insert run");
            let text = format!("word_of_{id}");
            store
                .append_event(id, 0, "hunter", &AgentEvent::TextDelta { text })
                .expect("append event");
        }
        let indexed = |id: &str| -> i64 {
            let conn = store.lock_conn().expect("lock");
            let sql = "SELECT COUNT(*) FROM events_fts WHERE run_id = ?1";
            conn.query_row(sql, params![id], |r| r.get(0))
                .expect("count")
        };

        // As when the process ends before the clean-up of the first run.
        store.delete_run_rows("first").expect("delete first");
        assert!(store.get_run("first").expect("get").is_none());
        assert!(store.search_runs("word_of_first", 5).unwrap().is_empty());

        let left = store.delete_run_rows("second").expect("delete second");
        store.clean_up_deleted_runs(&left);
        assert_eq!(["first", "second", "kept"].map(indexed), [0, 0, 1]);
        assert_eq!(store.search_runs("word_of_kept", 5).unwrap().len(), 1);
    }

    #[test]
    fn delete_run_cleans_fts_auxiliary_tables_and_orphaned_links() {
        let store = SqliteStore::open_in_memory().expect("open store");
        let parent = sample_run("del-parent", 100);
        let mut child = sample_run("del-child", 200);
        child.parent_run_id = Some(parent.id.clone());
        store.insert_run(&parent).expect("insert parent");
        store.insert_run(&child).expect("insert child");

        store
            .append_event(
                &parent.id,
                0,
                "hunter",
                &AgentEvent::TextDelta {
                    text: "unique_orphan_token_xyz".to_owned(),
                },
            )
            .expect("append event");
        store
            .set_todos(
                &parent.id,
                &[TodoItem {
                    id: "t1".to_owned(),
                    content: "clean me".to_owned(),
                    status: TodoStatus::Pending,
                }],
            )
            .expect("set todos");
        store
            .save_conversation_history(&parent.id, "hunter", r#"[{"role":"user","content":"hi"}]"#)
            .expect("save conv");
        let mem = store
            .add_memory(
                Path::new("/tmp/repo"),
                Some(&parent.id),
                MemoryKind::Observation,
                "Keep memory",
                "Only detach run_id",
                &[],
                &[],
                false,
            )
            .expect("add memory");

        store.delete_run(&parent.id).expect("delete parent");

        assert!(store.get_run(&parent.id).expect("get parent").is_none());
        assert!(store
            .search_runs("unique_orphan_token_xyz", 10)
            .expect("search deleted token")
            .is_empty());
        assert!(store.get_todos(&parent.id).expect("todos").is_empty());
        assert!(store
            .load_conversation_history(&parent.id, "hunter")
            .expect("conv")
            .is_none());

        // Child run remains intact but has its dangling parent_run_id cleared.
        let reloaded_child = store
            .get_run(&child.id)
            .expect("get child")
            .expect("child exists");
        assert!(reloaded_child.parent_run_id.is_none());

        // Memory remains intact with detached run_id.
        let reloaded_mem = store.get_memory(mem.id).expect("get mem").expect("exists");
        assert!(reloaded_mem.run_id.is_none());

        // Verify zero rows left in FTS and auxiliary tables for the deleted run.
        let conn = store.lock_conn().expect("lock");
        for sql in [
            "SELECT COUNT(*) FROM events WHERE run_id = ?1",
            "SELECT COUNT(*) FROM events_fts WHERE run_id = ?1",
            "SELECT COUNT(*) FROM runs_fts WHERE run_id = ?1",
            "SELECT COUNT(*) FROM todos WHERE run_id = ?1",
            "SELECT COUNT(*) FROM run_conversations WHERE run_id = ?1",
        ] {
            let count: i64 = conn
                .query_row(sql, params![parent.id], |r| r.get(0))
                .expect("count query");
            assert_eq!(count, 0, "expected 0 rows for `{sql}`");
        }
    }

    #[test]
    fn fts5_search_backfills_on_migration_and_falls_back_cleanly() {
        let db_path = env::temp_dir().join(format!("dingo-fts-mig-{}.db", Uuid::new_v4()));
        {
            let conn = Connection::open(&db_path).expect("create legacy db");
            conn.execute_batch(&old_names::before(
r#"
                CREATE TABLE runs (
                    id TEXT PRIMARY KEY,
                    project_root TEXT NOT NULL,
                    prompt TEXT NOT NULL,
                    provider TEXT NOT NULL,
                    watchdog TEXT,
                    status TEXT NOT NULL,
                    merge_policy TEXT NOT NULL,
                    input_tokens INTEGER NOT NULL DEFAULT 0,
                    output_tokens INTEGER NOT NULL DEFAULT 0,
                    created_at_ms INTEGER NOT NULL,
                    updated_at_ms INTEGER NOT NULL,
                    summary TEXT,
                    error TEXT
                );
                CREATE TABLE events (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
                    event_type TEXT NOT NULL,
                    payload_json TEXT NOT NULL,
                    created_at_ms INTEGER NOT NULL
                );
                INSERT INTO runs (
                    id, project_root, prompt, provider, watchdog, status, merge_policy,
                    input_tokens, output_tokens, created_at_ms, updated_at_ms, summary
                ) VALUES (
                    'legacy-fts-1', '/tmp/p', 'Migrate quantum scheduler', 'opencode', NULL,
                    'completed', 'manual_approval', 0, 0, 100, 100, 'Finished quantum rollout'
                );
                INSERT INTO events (run_id, event_type, payload_json, created_at_ms) VALUES
                    ('legacy-fts-1', 'text_delta', '{"type":"text_delta","text":"Calibrated hyperdrive flux"}', 101),
                    ('legacy-fts-1', 'text_delta', '{"type":"text_delta","text":"Verified plasma coil"}', 102);
                "#
))
            .expect("seed legacy db without seq or fts");
        }

        let store = SqliteStore::open(&db_path).expect("open and migrate");

        // Legacy events without `seq` column should be backfilled 1, 2, ...
        let events = store.list_events("legacy-fts-1").expect("list events");
        let seqs: Vec<i64> = events.iter().map(|e| e.seq).collect();
        assert_eq!(seqs, vec![1, 2]);

        // Backfilled runs_fts and events_fts should match via FTS5.
        let by_prompt = store.search_runs("quantum", 10).expect("search prompt");
        assert_eq!(by_prompt.len(), 1);
        assert_eq!(by_prompt[0].id, "legacy-fts-1");

        let by_event = store.search_runs("hyperdrive", 10).expect("search event");
        assert_eq!(by_event.len(), 1);
        assert_eq!(by_event[0].id, "legacy-fts-1");

        // Special FTS5 syntax must be sanitized safely without error.
        let special_hit = store
            .search_runs("(\"hyperdrive\": * ^ -)", 10)
            .expect("sanitized fts query");
        assert_eq!(special_hit.len(), 1);
        assert_eq!(special_hit[0].id, "legacy-fts-1");

        let operator_word = store
            .search_runs("NOT (\"hyperdrive\": * ^ -)", 10)
            .expect("sanitized operator word query");
        assert!(operator_word.is_empty());

        // Mid-word substring misses FTS prefix search and falls back cleanly to LIKE.
        let like_fallback = store.search_runs("yperdriv", 10).expect("like fallback");
        assert_eq!(like_fallback.len(), 1);
        assert_eq!(like_fallback[0].id, "legacy-fts-1");

        // Punctuation-only query skips FTS5 and falls back cleanly to LIKE.
        let punct = store.search_runs("---", 10).expect("punctuation query");
        assert!(punct.is_empty());

        // Updating summary refreshes runs_fts.
        store
            .update_run_status(
                "legacy-fts-1",
                RunStatus::Completed,
                Some("Updated nebula telemetry"),
                None,
            )
            .expect("update summary");
        let by_new_summary = store.search_runs("nebula", 10).expect("search new summary");
        assert_eq!(by_new_summary.len(), 1);
        assert_eq!(by_new_summary[0].id, "legacy-fts-1");

        let _ = fs::remove_file(&db_path);
        let _ = fs::remove_file(db_path.with_extension("db-wal"));
        let _ = fs::remove_file(db_path.with_extension("db-shm"));
    }

    #[test]
    fn direct_cli_pid_heartbeat_and_crash_recovery() {
        let store = SqliteStore::open_in_memory().expect("open store");

        // 1. Active run with a dead PID -> should be recovered.
        let mut dead_run = sample_run("direct-dead", 100);
        dead_run.status = RunStatus::Running;
        store.insert_run(&dead_run).expect("insert dead_run");
        // Spawn and immediately wait for a child process so we get a guaranteed-dead PID.
        let dead_pid = {
            let cmd = crate::process::shell_command("exit 0");
            let mut child = crate::process::spawn_command(
                cmd,
                std::process::Stdio::null(),
                std::process::Stdio::null(),
                std::process::Stdio::null(),
            )
            .expect("spawn shell");
            let pid = child.id();
            let _ = child.wait();
            pid
        };
        store
            .set_run_pid(&dead_run.id, Some(dead_pid))
            .expect("set dead pid");
        assert_eq!(
            store.get_run_pid(&dead_run.id).expect("get pid"),
            Some(dead_pid)
        );

        // 2. Active run with current live PID and fresh heartbeat -> should NOT be recovered.
        let mut live_run = sample_run("direct-live", 200);
        live_run.status = RunStatus::Verifying;
        store.insert_run(&live_run).expect("insert live_run");
        store
            .set_run_pid(&live_run.id, Some(std::process::id()))
            .expect("set live pid");
        store
            .touch_run_heartbeat(&live_run.id)
            .expect("touch heartbeat");

        // 3. Active run with live PID but stale heartbeat -> should be recovered.
        let mut stale_hb_run = sample_run("direct-stale-hb", 300);
        stale_hb_run.status = RunStatus::Reviewing;
        store
            .insert_run(&stale_hb_run)
            .expect("insert stale_hb_run");
        store
            .set_run_pid(&stale_hb_run.id, Some(std::process::id()))
            .expect("set pid");
        {
            let conn = store.lock_conn().expect("lock");
            conn.execute(
                "UPDATE runs SET heartbeat_at_ms = ?2 WHERE id = ?1",
                params![stale_hb_run.id, now_ms() - 120_000],
            )
            .expect("backdate heartbeat");
        }

        // 4. Active run with NO pid and NO heartbeat (e.g., daemon-managed) -> untouched.
        let mut daemon_run = sample_run("daemon-running", 400);
        daemon_run.status = RunStatus::Running;
        store.insert_run(&daemon_run).expect("insert daemon_run");

        // 5. Completed run with dead PID -> untouched.
        let mut done_run = sample_run("direct-done", 500);
        done_run.status = RunStatus::Completed;
        store.insert_run(&done_run).expect("insert done_run");
        store
            .set_run_pid(&done_run.id, Some(dead_pid))
            .expect("set done pid");

        let recovered = store
            .recover_stale_direct_runs(30_000)
            .expect("recover stale direct runs");
        assert_eq!(
            recovered,
            vec!["direct-dead".to_owned(), "direct-stale-hb".to_owned()]
        );

        let dead_after = store.get_run(&dead_run.id).unwrap().unwrap();
        assert_eq!(dead_after.status, RunStatus::Failed);
        assert!(dead_after
            .error
            .as_deref()
            .unwrap_or("")
            .contains("crash recovery"));
        assert_eq!(store.get_run_pid(&dead_run.id).unwrap(), None);
        let dead_events = store.list_events(&dead_run.id).unwrap();
        assert_eq!(dead_events.len(), 1);
        assert!(matches!(dead_events[0].event, AgentEvent::Failed { .. }));

        let stale_after = store.get_run(&stale_hb_run.id).unwrap().unwrap();
        assert_eq!(stale_after.status, RunStatus::Failed);
        assert!(stale_after
            .error
            .as_deref()
            .unwrap_or("")
            .contains("heartbeat expired"));
        let stale_events = store.list_events(&stale_hb_run.id).unwrap();
        assert_eq!(stale_events.len(), 1);

        assert_eq!(
            store.get_run(&live_run.id).unwrap().unwrap().status,
            RunStatus::Verifying
        );
        assert_eq!(
            store.get_run(&daemon_run.id).unwrap().unwrap().status,
            RunStatus::Running
        );
        assert_eq!(
            store.get_run(&done_run.id).unwrap().unwrap().status,
            RunStatus::Completed
        );

        // Clearing PID explicitly works.
        store.set_run_pid(&live_run.id, None).expect("clear pid");
        assert_eq!(store.get_run_pid(&live_run.id).unwrap(), None);
    }

    #[test]
    fn monotonic_event_seq_and_list_events_after() {
        let store = SqliteStore::open_in_memory().expect("open store");
        let run = sample_run("seq-run", 100);
        store.insert_run(&run).expect("insert run");

        // Passing duplicate/stale seq values still yields strictly monotonic sequences.
        for text in ["first", "second", "third", "fourth"] {
            store
                .append_event(
                    &run.id,
                    0,
                    "hunter",
                    &AgentEvent::TextDelta {
                        text: text.to_owned(),
                    },
                )
                .expect("append event");
        }

        let all = store.list_events(&run.id).expect("list all");
        let all_seqs: Vec<i64> = all.iter().map(|e| e.seq).collect();
        assert_eq!(all_seqs, vec![0, 1, 2, 3]);

        let tail = store
            .list_events_after(&run.id, 1)
            .expect("list_events_after");
        let tail_seqs: Vec<i64> = tail.iter().map(|e| e.seq).collect();
        assert_eq!(tail_seqs, vec![2, 3]);

        let none = store
            .list_events_after(&run.id, 3)
            .expect("list_events_after end");
        assert!(none.is_empty());

        let from_start = store
            .list_events_after(&run.id, -1)
            .expect("list_events_after -1");
        assert_eq!(from_start.len(), 4);
    }

    #[test]
    fn clears_session_id_and_persists_conversation_history() {
        let store = SqliteStore::open_in_memory().expect("open store");
        let run = sample_run("conv-run", 100);
        store.insert_run(&run).expect("insert run");

        store
            .set_session_id(&run.id, "sess-abc")
            .expect("set session id");
        assert_eq!(
            store
                .get_run(&run.id)
                .unwrap()
                .unwrap()
                .session_id
                .as_deref(),
            Some("sess-abc")
        );

        store
            .clear_run_session_id(&run.id)
            .expect("clear session id");
        assert!(store
            .get_run(&run.id)
            .unwrap()
            .unwrap()
            .session_id
            .is_none());

        assert!(matches!(
            store.clear_run_session_id("nonexistent"),
            Err(StoreError::RunNotFound(_))
        ));

        assert!(store
            .load_conversation_history(&run.id, "hunter")
            .expect("load empty")
            .is_none());

        store
            .save_conversation_history(&run.id, "hunter", r#"[{"role":"user","content":"turn 1"}]"#)
            .expect("save provider v1");
        store
            .save_conversation_history(
                &run.id,
                "watchdog",
                r#"[{"role":"user","content":"review 1"}]"#,
            )
            .expect("save watchdog");
        store
            .save_conversation_history(
                &run.id,
                "hunter",
                r#"[{"role":"user","content":"turn 1"},{"role":"assistant","content":"ok"}]"#,
            )
            .expect("upsert provider v2");

        assert_eq!(
            store
                .load_conversation_history(&run.id, "hunter")
                .expect("load provider")
                .as_deref(),
            Some(r#"[{"role":"user","content":"turn 1"},{"role":"assistant","content":"ok"}]"#)
        );
        assert_eq!(
            store
                .load_conversation_history(&run.id, "watchdog")
                .expect("load watchdog")
                .as_deref(),
            Some(r#"[{"role":"user","content":"review 1"}]"#)
        );

        store
            .clear_conversation_history(&run.id)
            .expect("clear history");
        assert!(store
            .load_conversation_history(&run.id, "hunter")
            .expect("cleared provider")
            .is_none());
        assert!(store
            .load_conversation_history(&run.id, "watchdog")
            .expect("cleared watchdog")
            .is_none());
    }

    #[test]
    fn workflow_run_tracks_parallel_steps_and_wait_vs_run_timings() {
        let store = SqliteStore::open_in_memory().expect("open store");
        let steps = vec![
            NewWorkflowStep {
                step_id: "plan".into(),
                role: "scout".into(),
                depends_on: vec![],
                wave: 0,
                ord: 0,
            },
            NewWorkflowStep {
                step_id: "audit_a".into(),
                role: "watchdog".into(),
                depends_on: vec!["plan".into()],
                wave: 1,
                ord: 1,
            },
            NewWorkflowStep {
                step_id: "audit_b".into(),
                role: "watchdog".into(),
                depends_on: vec!["plan".into()],
                wave: 1,
                ord: 2,
            },
            NewWorkflowStep {
                step_id: "merge".into(),
                role: "hunter".into(),
                depends_on: vec!["audit_a".into(), "audit_b".into()],
                wave: 2,
                ord: 3,
            },
        ];
        store
            .create_workflow_run(
                "wf-1",
                "council",
                "Check auth",
                Path::new("/tmp/repo"),
                Some("root-run"),
                &steps,
                1_000,
            )
            .expect("create workflow run");
        store
            .mark_workflow_step_started("wf-1", "plan", Some("run-plan"), 1_050)
            .expect("start plan");
        store
            .mark_workflow_step_finished("wf-1", "plan", Some("run-plan"), "completed", 2_050, None)
            .expect("finish plan");
        store
            .mark_workflow_step_started("wf-1", "audit_a", Some("run-a"), 2_100)
            .expect("start audit_a");
        store
            .mark_workflow_step_started("wf-1", "audit_b", None, 2_150)
            .expect("start audit_b");

        let by_parent = store
            .find_workflow_run_for_session("root-run")
            .expect("lookup by parent")
            .expect("workflow found");
        let by_step = store
            .find_workflow_run_for_session("run-a")
            .expect("lookup by child")
            .expect("workflow found");
        assert_eq!(by_parent, by_step);
        assert_eq!(by_parent.steps.len(), 4);
        assert_eq!(by_parent.steps[0].started_at_ms, Some(1_050));
        assert_eq!(by_parent.steps[0].finished_at_ms, Some(2_050));
        assert_eq!(by_parent.steps[3].depends_on, vec!["audit_a", "audit_b"]);
        assert_eq!(by_parent.steps[3].status, "pending");

        store
            .finish_workflow_run("wf-1", "failed", 3_000)
            .expect("finish workflow");
        let done = store
            .find_workflow_run_for_session("root-run")
            .expect("lookup done")
            .expect("workflow");
        assert_eq!(done.status, "failed");
        assert_eq!(done.finished_at_ms, Some(3_000));
        assert_eq!(done.steps[3].status, "skipped");
    }

    fn sample_runtime_request(
        id: &str,
        run_id: &str,
        capability: ResponseCapability,
        status: RuntimeRequestStatus,
        created_at_ms: i64,
    ) -> RuntimeRequestRecord {
        RuntimeRequestRecord {
            id: id.to_owned(),
            run_id: run_id.to_owned(),
            kind: "approval".to_owned(),
            tool_name: Some("bash".to_owned()),
            summary: format!("approve {id}"),
            response_capability: capability,
            status,
            created_at_ms,
            resolved_at_ms: None,
        }
    }

    #[test]
    fn runtime_requests_migrate_and_roundtrip_insert_resolve_expire() {
        let db = SqliteStore::open_in_memory().unwrap();
        assert_eq!(db.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);
        db.insert_run(&sample_run("run-rt", 1)).unwrap();

        // A legacy v7 database gains the table without losing data.
        {
            let mut conn = db.lock_conn().unwrap();
            conn.execute_batch("DROP TABLE runtime_requests").unwrap();
            conn.execute_batch("PRAGMA user_version = 7").unwrap();
            migrate_schema(&mut conn).unwrap();
        }
        assert_eq!(db.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);

        db.insert_runtime_request(&sample_runtime_request(
            "live-1",
            "run-rt",
            ResponseCapability::Live,
            RuntimeRequestStatus::Pending,
            10,
        ))
        .unwrap();
        db.insert_runtime_request(&sample_runtime_request(
            "msg-1",
            "run-rt",
            ResponseCapability::Message,
            RuntimeRequestStatus::Pending,
            20,
        ))
        .unwrap();

        let pending = db.list_runtime_requests(Some("run-rt"), false).unwrap();
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].id, "msg-1", "newest request first");
        assert_eq!(pending[1].response_capability, ResponseCapability::Live);

        db.resolve_runtime_request("msg-1", RuntimeRequestStatus::Approved, 30)
            .unwrap();
        let approved = db.list_runtime_requests(Some("run-rt"), true).unwrap();
        let msg = approved.iter().find(|r| r.id == "msg-1").unwrap();
        assert_eq!(msg.status, RuntimeRequestStatus::Approved);
        assert_eq!(msg.resolved_at_ms, Some(30));
        assert_eq!(
            db.list_runtime_requests(Some("run-rt"), false)
                .unwrap()
                .len(),
            1
        );

        // Only live requests are orphaned by a restart; message requests survive.
        let expired = db.expire_orphaned_runtime_requests(99).unwrap();
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].id, "live-1");
        assert_eq!(expired[0].status, RuntimeRequestStatus::Expired);
        assert_eq!(
            expired[0].response_capability,
            ResponseCapability::NotResumable
        );
        assert_eq!(expired[0].created_at_ms, 10, "original timestamp preserved");
        assert_eq!(expired[0].resolved_at_ms, Some(99));

        let reloaded = db.list_runtime_requests(Some("run-rt"), true).unwrap();
        let live = reloaded.iter().find(|r| r.id == "live-1").unwrap();
        assert_eq!(live.status, RuntimeRequestStatus::Expired);
        assert_eq!(live.response_capability, ResponseCapability::NotResumable);
        assert_eq!(
            db.list_runtime_requests(Some("run-rt"), false)
                .unwrap()
                .len(),
            0
        );
        assert_eq!(db.expire_orphaned_runtime_requests(100).unwrap().len(), 0);
    }

    #[test]
    fn runtime_request_resolution_rejects_non_terminal_and_unknown_ids() {
        let db = SqliteStore::open_in_memory().unwrap();
        assert!(db
            .resolve_runtime_request("missing", RuntimeRequestStatus::Denied, 1)
            .is_err());
        db.insert_runtime_request(&sample_runtime_request(
            "r1",
            "run-x",
            ResponseCapability::Live,
            RuntimeRequestStatus::Pending,
            1,
        ))
        .unwrap();
        assert!(db
            .resolve_runtime_request("r1", RuntimeRequestStatus::Pending, 2)
            .is_err());
        // Repeated resolution of an existing request is idempotent.
        db.resolve_runtime_request("r1", RuntimeRequestStatus::Denied, 3)
            .unwrap();
        db.resolve_runtime_request("r1", RuntimeRequestStatus::Denied, 4)
            .unwrap();
    }

    #[test]
    fn a_workflow_knows_the_run_of_a_step_and_its_models_while_it_works() {
        let store = SqliteStore::open_in_memory().unwrap();
        let steps = ["a", "b"].map(|id| NewWorkflowStep {
            step_id: id.to_owned(),
            role: "scout".to_owned(),
            depends_on: Vec::new(),
            wave: 0,
            ord: 0,
        });
        let root = Path::new("/tmp/p");
        store
            .create_workflow_run("wf", "council", "t", root, Some("lead"), &steps, 1)
            .unwrap();
        assert!(store.workflow_seats().unwrap().is_empty());
        store
            .mark_workflow_step_started("wf", "a", None, 2)
            .unwrap();
        store.note_workflow_step_run("wf", "a", "run-a").unwrap();
        let seats = store.workflow_seats().unwrap();
        let seat = &seats["run-a"];
        assert_eq!(
            (seat.name.as_str(), seat.step.as_str(), seat.steps),
            ("council", "a", 2)
        );
        assert_eq!((seat.status.as_str(), seat.done), ("running", 0));
        store
            .mark_workflow_step_finished("wf", "a", Some("run-a"), "completed", 3, None)
            .unwrap();
        assert_eq!(store.workflow_seats().unwrap()["run-a"].done, 1);

        assert!(store.workflow_models("wf").unwrap().is_empty());
        let models = vec!["one".to_owned()];
        store.note_workflow_models("wf", &models).unwrap();
        assert_eq!(store.workflow_models("wf").unwrap(), models);
    }

    #[test]
    fn thinking_round_trips_but_stays_out_of_search() {
        let store = SqliteStore::open_in_memory().expect("open store");
        let run = sample_run("think-1", 100);
        store.insert_run(&run).unwrap();
        let thinking = AgentEvent::Thinking {
            text: "zanzibar_plan first".to_owned(),
        };
        store.append_event(&run.id, 0, "alpha", &thinking).unwrap();
        // A row written by another Dingo version, unknown fields included.
        store
            .lock_conn()
            .unwrap()
            .execute(
                r#"INSERT INTO events (run_id, seq, role, event_type, payload_json, created_at_ms) VALUES
                   ('think-1', 1, 'alpha', 'thinking', '{"type":"thinking","text":"","later":1}', 1),
                   ('think-1', 2, 'alpha', 'text_delta', '{"type":"text_delta","text":"visible_answer"}', 1)"#,
                [],
            )
            .unwrap();

        let events: Vec<AgentEvent> = store
            .list_events(&run.id)
            .unwrap()
            .into_iter()
            .map(|e| e.event)
            .collect();
        assert_eq!(events[0], thinking);
        assert_eq!(
            events[1],
            AgentEvent::Thinking {
                text: String::new()
            }
        );
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].event_type(), "thinking");

        let hits = |query: &str| store.search_runs(query, 10).unwrap().len();
        assert_eq!(hits("zanzibar_plan"), 0, "word search");
        assert_eq!(hits("nzibar_pl"), 0, "substring fallback");
        assert_eq!(
            hits("sible_ans"),
            1,
            "substring fallback still finds answers"
        );
    }

    #[test]
    fn v18_fills_context_from_the_last_request_of_live_sessions() {
        let path = env::temp_dir().join(format!("dingo-v18-{}.db", uuid::Uuid::new_v4()));
        let usage = |input_tokens: u64| AgentEvent::Usage {
            input_tokens,
            output_tokens: 1,
            cache_read_tokens: 100,
            cache_write_tokens: 10,
            cumulative: false,
        };
        {
            let store = SqliteStore::open(&path).unwrap();
            for (id, provider, session) in [
                ("live", ProviderId::OPENCODE, Some("s")),
                ("reset", ProviderId::OPENCODE, None),
                ("codex", ProviderId::CODEX, Some("s")),
            ] {
                let mut run = sample_run(id, 1);
                run.role_name = "hunter".to_owned();
                run.provider = provider;
                run.session_id = session.map(str::to_owned);
                store.insert_run(&run).unwrap();
                store.append_event(id, 0, "hunter", &usage(5)).unwrap();
                store.append_event(id, 1, "hunter", &usage(7)).unwrap();
                store
                    .append_event(id, 2, "watchdog", &usage(9_000))
                    .unwrap();
            }
            let conn = store.lock_conn().unwrap();
            conn.execute_batch("ALTER TABLE runs DROP COLUMN context_used;")
                .unwrap();
            set_user_version(&conn, 17).unwrap();
        }
        let store = SqliteStore::open(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);
        let used = |id: &str| store.get_run(id).unwrap().unwrap().context_used;
        assert_eq!(used("live"), Some(118));
        assert_eq!(used("reset"), None);
        assert_eq!(used("codex"), None);
        drop(store);
        for suffix in ["db", "db-wal", "db-shm"] {
            let _ = fs::remove_file(path.with_extension(suffix));
        }
    }
}
