//! Command-line entrypoint for Dingo.

mod attach;
mod eval_cmd;
#[cfg(test)]
#[path = "../../dingo-core/tests/common/isolated_home.rs"]
mod isolated_home;
mod load;
mod pr_cmd;
mod preview;
#[cfg(all(test, target_os = "macos"))]
mod private_tests;
mod schedule_cmd;
mod session_tools;
mod vscode_themes;
mod web;

use std::collections::HashSet;
use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clap::{Args, Parser, Subcommand};
use dingo_core::adapter::{
    adapter_for_with_model_effort, AgentEvent, ProviderId, EVENT_SCHEMA_VERSION,
};
use dingo_core::cli_settings;
use dingo_core::cli_shims::INSIDE_RUN_EXIT_CODE;
use dingo_core::config::EffortLevel;
use dingo_core::config::{
    delete_role, discover_roles, init_project, load_role_instructions, load_role_summary,
    load_run_role_instructions, resolve_data_dir, resolve_profile_data_dir, validate_known_role,
    validate_role_name, write_role_definition, ProjectConfig, RoleDefinition,
    RolePermissionProfile, BUILTIN_ROLE_NAMES,
};
use dingo_core::docs::{
    check_project_docs, evaluate_and_record_docs_gate, init_project_docs,
    init_project_docs_with_options, load_docs_gate, resolve_docs_gate,
};
use dingo_core::doctor::{format_doctor_report, run_doctor};
use dingo_core::engine::{
    compact_run, execute_run, recover_stale_direct_runs, RunOptions, RunProgress, RunStatus,
};
use dingo_core::goals::{
    execute_goal_direct, format_goal_iteration_summary, GoalIterationOutcome, GoalOptions,
};
use dingo_core::inbox::enqueue_from_user;
use dingo_core::mcp::{discover_mcp_servers, McpClient, McpConnectOptions};
use dingo_core::memory::capture_run_handoff;
use dingo_core::notify;
use dingo_core::perm_store::{self, RuleEffect};
use dingo_core::permissions::load_role_permission_policy;
use dingo_core::private_chat::{self, UserText};
use dingo_core::private_view::{self, View};
use dingo_core::private_workspace::{Brought, PrivateWorkspaces, Turn};
use dingo_core::quota::{collect_quota_snapshot, format_quota_lines};
use dingo_core::replay::{
    build_replay_timeline, build_sharegpt_trajectory, format_replay_markdown,
    format_replay_terminal, format_sharegpt_jsonl, replay_on_screen, replay_with_real_names,
    sharegpt_with_real_names,
};
use dingo_core::schedule::{RUN_FAILED_AT_START, START_UNCONFIRMED};
use dingo_core::selfdev;
use dingo_core::server::{
    compute_cache_hit_pct, current_build_id, eligible_merge_runs, is_daemon_running,
    merge_queued_runs, reconcile_stale_merge_runs, run_server, socket_path, ClientEnvelope,
    ClientRequest, ServerEnvelope, ServerMessage, PROTOCOL_VERSION,
};
use dingo_core::skill_learning::run_idle_explore_with_options;
use dingo_core::skills::discover_skills;
use dingo_core::souls::{
    apply_soul_to_instructions, create_soul, discover_souls, resolve_soul_selection, SoulDraft,
    SoulRisk,
};
use dingo_core::stacked::Stacked;
use dingo_core::store::{MemoryKind, RunRecord, SqliteStore, StoreError, StoredEvent};
use dingo_core::tool_catalog::{apply_skill_budget, SkillBudgetInput};
use dingo_core::transport::{endpoint_exists, LocalStream};
use dingo_core::trust::{self, TrustEntry, TrustKind};
use dingo_core::version;
use dingo_core::workflows::{
    discover_workflows, execute_retry_workflow_step_direct, execute_workflow_direct,
    preflight_workflow_live,
};
use dingo_core::workspace::{
    diff_worktree_branch, merge_worktree_branch_with_options, MergePolicy, MergeQueueOutcome,
    MergeQueueStatus, VerificationResult,
};

/// Successful command completion.
const EXIT_OK: u8 = 0;
/// General runtime / adapter / I/O error.
const EXIT_ERROR: u8 = 1;
/// Invalid arguments, configuration, or validation error.
const EXIT_USAGE: u8 = 2;
/// Verification or review gate failed, or a goal/workflow stopped unsuccessfully.
const EXIT_VERIFY_OR_REVIEW_FAILED: u8 = 3;
/// A run, goal, or workflow was cancelled.
const EXIT_CANCELLED: u8 = 4;
/// A timeout was exceeded.
const EXIT_TIMEOUT: u8 = 5;
/// A merge conflict, dirty worktree, or busy daemon/run blocked the operation.
const EXIT_CONFLICT_OR_BUSY: u8 = 6;
/// The work finished, but its verification did not run, so nothing checked it.
const EXIT_NOT_VERIFIED: u8 = 7;

fn exit_code(code: u8) -> ExitCode {
    ExitCode::from(code)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

#[cfg(windows)]
fn windows_random_bytes(bytes: &mut [u8]) -> io::Result<()> {
    use windows_sys::Win32::Security::Cryptography::{
        BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG,
    };
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            bytes.as_mut_ptr(),
            bytes.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status >= 0 {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "BCryptGenRandom failed: 0x{:08x}",
            status as u32
        )))
    }
}

/// Generates a random UUID v4 string, used as the inbox id for steer messages.
fn new_uuid_v4() -> String {
    let mut bytes = [0u8; 16];
    #[cfg(unix)]
    let from_urandom = fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .is_ok();
    #[cfg(windows)]
    let from_urandom = windows_random_bytes(&mut bytes).is_ok();
    if !from_urandom {
        use std::collections::hash_map::RandomState;
        use std::hash::{BuildHasher, Hasher};
        for chunk in bytes.chunks_mut(8) {
            let mut hasher = RandomState::new().build_hasher();
            hasher.write_i64(now_ms());
            hasher.write_u32(std::process::id());
            let hash = hasher.finish().to_le_bytes();
            chunk.copy_from_slice(&hash[..chunk.len()]);
        }
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut hex = String::with_capacity(32);
    use std::fmt::Write as _;
    for byte in bytes {
        let _ = write!(hex, "{byte:02x}");
    }
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

fn next_req_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("req-{}-{}-{}", std::process::id(), now_ms(), n)
}

/// Classifies a handler error string into a documented CLI exit code.
fn classify_error_message(message: &str) -> u8 {
    let lower = message.to_ascii_lowercase();
    if lower.contains("cancel") {
        return EXIT_CANCELLED;
    }
    if lower.contains("timed out") || lower.contains("timeout") {
        return EXIT_TIMEOUT;
    }
    if lower.contains("busy")
        || lower.contains(" is active")
        || lower.contains("active run")
        || lower.contains("conflict")
        || lower.contains("dirty")
        || lower.contains("uncommitted")
        || lower.contains("unmerged")
    {
        return EXIT_CONFLICT_OR_BUSY;
    }
    if lower.contains("invalid")
        || lower.contains("unknown variant")
        || lower.contains("expected")
        || lower.contains("required")
        || lower.contains("usage")
        || lower.contains("cannot parse")
        || lower.contains("config")
        || lower.contains("empty")
    {
        return EXIT_USAGE;
    }
    EXIT_ERROR
}

/// The run waits for a usage limit to reset, so its work is not done yet.
const EXIT_WAITING: u8 = 8;

/// Maps a terminal run status to its CLI exit code.
fn status_exit_code(status: RunStatus) -> u8 {
    match status {
        RunStatus::Cancelled => EXIT_CANCELLED,
        RunStatus::Failed => EXIT_ERROR,
        RunStatus::Waiting => EXIT_WAITING,
        _ => EXIT_OK,
    }
}

/// Maps a finished run plus its verifications to the documented exit code. A skipped check
/// is not a success: scripts chain `dingo run ... && dingo merge` on it.
fn run_exit_code(record: &RunRecord, verifications: &[VerificationResult]) -> u8 {
    if record.status == RunStatus::Failed {
        if verifications.iter().any(VerificationResult::failed) {
            EXIT_VERIFY_OR_REVIEW_FAILED
        } else {
            EXIT_ERROR
        }
    } else {
        match status_exit_code(record.status) {
            EXIT_OK if verifications.iter().any(|v| v.not_run) => EXIT_NOT_VERIFIED,
            code => code,
        }
    }
}

/// Opens `state.db` and best-effort recovers stale direct runs left by dead CLI processes.
pub(crate) fn open_store(data_dir: &Path) -> Result<SqliteStore, String> {
    let store = SqliteStore::open(&data_dir.join("state.db")).map_err(|e| e.to_string())?;
    let _ = recover_stale_direct_runs(&store);
    Ok(store)
}

#[derive(Debug, Parser)]
#[command(
    name = "dingo",
    version,
    about = "Dingo orchestrates multiple coding CLIs (Claude Code, OpenCode, and more)."
)]
struct Cli {
    /// Isolated Dingo profile name (stores state, DB, and daemon socket under `<data_dir>/profiles/<name>`; also reads `DINGO_PROFILE`).
    #[arg(short = 'p', long = "profile", global = true)]
    profile: Option<String>,
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    #[command(hide = true)]
    SessionTools {
        socket: PathBuf,
        turn: String,
        /// Also offer the browser tool.
        #[arg(long)]
        browser: bool,
    },
    /// Says by its exit code whether a run started it, for the stand-ins of the agent CLIs.
    #[command(hide = true)]
    InsideRun,
    /// Reads one document for the file preview and prints it as JSON.
    #[command(hide = true)]
    PreviewHelper {
        format: String,
        path: PathBuf,
        #[arg(long, default_value_t = 0)]
        part: usize,
        #[arg(long, default_value_t = 0)]
        from: usize,
        #[arg(long, default_value_t = preview::HELPER_MEMORY_MB)]
        memory_mb: u64,
    },
    /// Daemon-less delegation MCP endpoint for a delegate-only Alpha run.
    #[command(hide = true)]
    DelegateTools { parent: String },
    /// Start the background daemon on `<data_dir>/dingo.sock`.
    Serve,
    /// Connect to the running Dingo daemon and open the multi-subagent TUI.
    Attach {
        /// Skip auto-starting the daemon if it is not running yet.
        #[arg(long)]
        no_auto_start: bool,
    },
    /// Initialize `.dingo/config.toml` and default role templates in the current repository.
    Init {
        /// Overwrite existing `.dingo/` configuration files.
        #[arg(long)]
        force: bool,
        /// Also scaffold optional `docs/wiki/*` knowledge-base and `.remember/now.md`.
        #[arg(long)]
        with_docs: bool,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Run a task through a coding CLI in an isolated git worktree, verify, and review.
    Run {
        /// Task prompt to execute (reads from piped stdin when omitted).
        prompt: Option<String>,
        /// CLI backend (defaults to `.dingo/config.toml`, else the first of claude, codex, opencode and agy with a login).
        #[arg(long)]
        provider: Option<ProviderId>,
        /// Model name override for the backend.
        #[arg(long)]
        model: Option<String>,
        /// Watchdog CLI backend (defaults to `.dingo/config.toml` or claude).
        #[arg(long)]
        watchdog: Option<ProviderId>,
        /// Skip the Watchdog step after verification.
        #[arg(long)]
        no_review: bool,
        /// Has no effect any more: the output is always plain.
        #[arg(long)]
        no_tui: bool,
        /// Automatically merge into the target branch after verification and review pass.
        #[arg(long)]
        auto_merge: bool,
        /// Reasoning effort level (low, medium, high, xhigh).
        #[arg(long)]
        effort: Option<EffortLevel>,
        /// Explicit allowlist of enabled tools (comma-separated or repeated).
        #[arg(long, value_delimiter = ',')]
        tools: Vec<String>,
        /// Explicit denylist of disabled tools (comma-separated or repeated).
        #[arg(long, value_delimiter = ',')]
        disabled_tools: Vec<String>,
        /// Emit normalized events as NDJSON lines.
        #[arg(long)]
        json: bool,
    },
    /// Show recent and active orchestration runs.
    Status {
        /// Maximum number of runs to display.
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Review diff and merge a verified run into the target branch.
    Merge {
        /// Full ID or unique prefix of the run to merge.
        run_id: String,
        /// Skip confirmation prompt and merge immediately.
        #[arg(long)]
        yes: bool,
        /// Print the git diff without merging.
        #[arg(long)]
        diff_only: bool,
        /// Squash all worktree commits into a single commit on the base branch.
        #[arg(long)]
        squash: bool,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Rebase, verify, and merge all queued `ready_for_merge` worktree branches sequentially.
    MergeQueue {
        /// Squash commits while merging each queued branch.
        #[arg(long)]
        squash: bool,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Undo a run's last turns: the conversation and the files those turns changed.
    ///
    /// Only files that changed while the turns ran are put back. If one of them was changed
    /// since, the undo is refused, names it, and changes nothing. Ignored files, submodules,
    /// and your branch are left alone. The replaced files are kept in the newest 50 commits
    /// under `refs/dingo/trash/undo-*`.
    Rewind {
        /// Full ID or unique prefix of the run to rewind.
        run_id: String,
        /// Number of turns to undo.
        #[arg(long, default_value_t = 1)]
        steps: usize,
        /// Undo only the conversation and leave every file as it is.
        #[arg(long)]
        keep_files: bool,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Run the same prompt across multiple backends in parallel worktrees and compare outcomes.
    Compare {
        /// Task prompt to run across each backend.
        prompt: String,
        /// Comma-separated list of backends (e.g. `claude,opencode`).
        #[arg(long, value_delimiter = ',')]
        providers: Vec<ProviderId>,
        /// Skip the Watchdog step for comparison runs.
        #[arg(long)]
        no_review: bool,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Dispatch a subagent run (attached to a parent run when specified or via $DINGO_RUN_ID).
    Dispatch {
        /// Task prompt to execute.
        prompt: String,
        /// Parent run ID or unique prefix (defaults to $DINGO_RUN_ID).
        #[arg(long)]
        parent: Option<String>,
        /// CLI backend (defaults to `.dingo/config.toml`, else the first of claude, codex, opencode and agy with a login).
        #[arg(long)]
        provider: Option<ProviderId>,
        /// Model name override for the dispatched run.
        #[arg(long)]
        model: Option<String>,
        /// Role name for the dispatched run (Alpha, Hunter, Scout, Watchdog, or a custom role).
        #[arg(long)]
        role: Option<String>,
        /// Soul/persona name for the dispatched run (built-in or `.dingo/souls/<name>.md`).
        #[arg(long)]
        soul: Option<String>,
        /// Skip the Watchdog step after verification.
        #[arg(long)]
        no_review: bool,
        /// Wait for daemon-dispatched run completion instead of returning once started.
        #[arg(long)]
        wait: bool,
        /// Emit normalized events as NDJSON lines.
        #[arg(long)]
        json: bool,
    },
    /// List discovered SKILL.md entries visible to this workspace.
    Skills {
        /// Optional action; `cost` reports how the skills fit a prompt char budget.
        #[command(subcommand)]
        command: Option<SkillsCommand>,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Explore idle completed sessions for reusable skill candidates.
    Learn {
        #[command(subcommand)]
        action: LearnAction,
    },
    /// Steer a live run by enqueuing a message on the steer lane.
    Steer {
        /// Run identifier the inbox belongs to (`[A-Za-z0-9_-]`).
        run_id: String,
        /// Message text handed to the model.
        message: String,
        /// Resume an interrupted run so the message is delivered.
        #[arg(long)]
        wake_on_restart: bool,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// List configured MCP servers or inspect the tools exposed by one MCP server.
    Mcp {
        /// Optional MCP server name to connect to and list tools from.
        server: Option<String>,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Bring the results of a private session back to your folder, when they are missing.
    Results {
        /// Full ID or unique prefix of the run.
        run_id: String,
    },
    /// Compact a run's conversation history into a reusable summary and reset provider session.
    Compact {
        /// Full ID or unique prefix of the run to compact.
        run_id: String,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// List, create, edit, or delete agent roles (.dingo/roles/*.md and $HOME/.dingo/roles/*.md).
    Roles {
        #[command(subcommand)]
        command: Option<RolesCommand>,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// List or create souls/personas (.dingo/souls/*.md and $HOME/.dingo/souls/*.md).
    Souls {
        #[command(subcommand)]
        command: Option<SoulsCommand>,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Print event logs for a recorded orchestration run.
    Logs {
        /// Full ID or unique prefix of the run.
        run_id: String,
        /// Emit raw stored events as NDJSON lines.
        #[arg(long)]
        json: bool,
        /// Keep tailing newly appended events until the run finishes.
        #[arg(short = 'f', long)]
        follow: bool,
    },
    /// Search past runs by prompt, role, summary, or event text.
    Search {
        /// Case-insensitive search query.
        query: String,
        /// Maximum number of matching runs to display.
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Fork an existing run into a new session preserving its history/context.
    Fork {
        /// Full ID or unique prefix of the source run.
        run_id: String,
        /// Optional new task prompt for the forked run.
        #[arg(long)]
        prompt: Option<String>,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Prune old completed/failed runs from local state.db.
    Gc {
        /// Number of newest runs to preserve.
        #[arg(long, default_value_t = 30)]
        keep: usize,
        /// Skip confirmation prompt and delete immediately.
        #[arg(long)]
        yes: bool,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Permanently delete a single session and clean up its unshared worktree.
    Delete {
        /// Run ID, unique prefix, or callsign.
        run_id: String,
        /// Skip confirmation prompt.
        #[arg(long)]
        yes: bool,
        /// Force deletion even if the run's worktree has uncommitted or unmerged changes.
        #[arg(long)]
        force: bool,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// List available built-in, global, and project workflows.
    Workflows {
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Execute a named workflow DAG (or project default / built-in `egm`).
    Workflow {
        /// Task prompt passed as `{task}` into the workflow.
        task: String,
        /// Optional workflow name (defaults to `.dingo/config.toml` or `egm`).
        #[arg(long)]
        name: Option<String>,
        /// Optional parent session ID or callsign.
        #[arg(long)]
        parent: Option<String>,
        /// Run live auth preflight and print seat preview/warnings without starting the workflow.
        #[arg(long)]
        preflight: bool,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Retry one failed/skipped step of a workflow run without rerunning completed steps.
    WorkflowRetryStep {
        /// Session/run ID (or prefix/callsign) linked to the workflow run.
        #[arg(long)]
        run: String,
        /// Step ID to retry (for example `vote_b` or `build`).
        #[arg(long)]
        step: String,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Run an autonomous fresh-context goal loop until verification & checklist pass.
    Goal {
        /// High-level objective to complete autonomously.
        goal: String,
        /// Verification stop-hook command (overrides `.dingo/config.toml`).
        #[arg(long)]
        verify: Option<String>,
        /// Allow running a goal loop without a verification command (still requires concrete progress).
        #[arg(long)]
        allow_no_verify: bool,
        /// Maximum fresh-context iterations to attempt.
        #[arg(long, default_value_t = 8)]
        max_iter: u32,
        /// Optional parent session ID or callsign.
        #[arg(long)]
        parent: Option<String>,
        /// Optional backend override (defaults to active/parent session or role config).
        #[arg(long)]
        provider: Option<ProviderId>,
        /// Optional explicit model override.
        #[arg(long)]
        model: Option<String>,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Inspect, search, add, delete, or capture persistent project memories.
    Memory {
        #[command(subcommand)]
        action: MemoryAction,
    },
    /// Scaffold and health-check optional project wiki & handoff docs.
    Docs {
        #[command(subcommand)]
        action: DocsAction,
    },
    /// Show live 5h / 7d / per-model quotas and local token usage across providers.
    Quota {
        /// Emit raw JSON snapshot instead of formatted table lines.
        #[arg(long)]
        json: bool,
    },
    /// List live available models from provider endpoints / CLIs.
    Models {
        /// Filter to a single backend (`antigravity`/`gemini`, `claude-oauth`, `claude`, `opencode`, `agy`).
        #[arg(long)]
        backend: Option<ProviderId>,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Diagnose installed CLIs, OAuth tokens, daemon, SQLite store, and project/MCP setup.
    Doctor {
        /// Emit a machine-readable JSON report.
        #[arg(long)]
        json: bool,
    },
    /// Replay a recorded session timeline or export it to Markdown/JSON.
    Replay {
        /// Full ID, unique prefix, or callsign of the run to replay.
        run_id: String,
        /// Optional file path to export the timeline (`.jsonl` writes ShareGPT JSONL, `.json` writes JSON; otherwise Markdown).
        /// The file of a private session has codes in place of the names, unless you add `--real-names`.
        #[arg(long)]
        export: Option<std::path::PathBuf>,
        /// Export a private session with the real names. Whoever gets the file can read them.
        ///
        /// Without this option the file has codes such as `Kişi_014`, so that you can pass it on.
        /// With it the file names the real people and companies, and every program and agent that
        /// can open the file can read them. Dingo writes nothing when it cannot open the list of
        /// names, and it refuses this option to agents. Numbers that were changed for the session
        /// stay changed, and a code that is not in the list stays a code.
        #[arg(long)]
        real_names: bool,
        /// Output format: `terminal` (default), `markdown`, `json`, or `sharegpt` (JSONL trajectory).
        #[arg(long)]
        format: Option<String>,
        /// Emit the replay timeline as JSON on stdout.
        #[arg(long)]
        json: bool,
    },
    /// Show version, release channel, git commit, build ID, and protocol version.
    ///
    /// Prints a one-line notice when the cached update check has a newer release
    /// (populated by `dingo update` or daemon/web startup).
    Version {
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Check for a newer published Dingo release and report it (detection only).
    ///
    /// Released builds look at the releases of Dingo on GitHub. `DINGO_UPDATE_URL` or
    /// `DINGO_UPDATE_REPO=owner/name` name another source. Results cache in `<data_dir>/update-check.json` for 24h.
    /// Default forces a fresh check; `--check` reuses the cache. Never downloads or
    /// replaces binaries.
    Update {
        /// Use the cached 24h result instead of forcing a fresh check.
        #[arg(long)]
        check: bool,
        /// Emit the update check result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Serve a local web UI for running tasks, approving actions and merging branches (bound to 127.0.0.1).
    Web {
        /// TCP port to listen on (defaults to 7878).
        #[arg(long, default_value_t = web::DEFAULT_PORT)]
        port: u16,
    },
    /// List scheduled jobs or dispatch due ones (cron-driven, no daemon needed).
    Schedule {
        #[command(subcommand)]
        action: schedule_cmd::ScheduleAction,
    },
    /// Push a finished run's branch and open a GitHub pull request.
    Pr {
        #[command(subcommand)]
        action: pr_cmd::PrAction,
    },
    /// Run a declarative TOML eval suite or grade a recorded run against budgets.
    Eval {
        #[command(subcommand)]
        action: eval_cmd::EvalAction,
    },
    /// Draft (dry-run by default) a GitHub issue or pull request for Dingo itself.
    Contribute {
        #[command(subcommand)]
        action: ContributeAction,
    },
    /// Manage notification channels and Telegram pairing.
    Notify {
        #[command(subcommand)]
        action: NotifyAction,
    },
    /// Scheduled test, dependency, and code quality maintenance checks.
    Maintenance {
        #[command(subcommand)]
        action: MaintenanceAction,
    },
    /// Inspect, approve, or revoke trusted hooks, MCP servers, and skills.
    Trust {
        #[command(subcommand)]
        action: TrustAction,
    },
    /// Inspect and edit remembered permission rules for tool actions.
    Perm {
        #[command(subcommand)]
        action: PermAction,
    },
}

#[derive(Debug, Subcommand)]
enum SkillsCommand {
    /// Report how the discovered skills fit an injected prompt character budget.
    Cost {
        /// Maximum description characters kept per skill.
        #[arg(long, default_value_t = 160)]
        max_desc_chars: usize,
        /// Total character budget across all skill entries.
        #[arg(long, default_value_t = 4000)]
        budget: usize,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum LearnAction {
    /// Scan idle completed root runs for pending skill candidates.
    Idle {
        /// Ignore the idle_after_hours wait and idle_learn toggle.
        #[arg(long)]
        force: bool,
        /// Print eligible runs and prompt without calling the model or writing files.
        #[arg(long)]
        dry_run: bool,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Args)]
struct RoleMutationArgs {
    /// Role name (writes `.dingo/roles/<name>.md`).
    name: String,
    /// One-line role description.
    #[arg(long)]
    description: Option<String>,
    /// Role instructions markdown (written to the role body).
    #[arg(long)]
    instructions: Option<String>,
    /// Optional backend override for this role.
    #[arg(long)]
    provider: Option<ProviderId>,
    /// Optional model override for this role.
    #[arg(long)]
    model: Option<String>,
    /// Already-installed skill names to prioritize (comma-separated or repeated).
    #[arg(long, value_delimiter = ',')]
    skills: Vec<String>,
    /// Default soul/persona name for this role (`--soul ""` clears on edit).
    #[arg(long, alias = "default-soul", alias = "default_soul")]
    soul: Option<String>,
    /// Permission profile: read-only or write (`--permission ""` is invalid; omit to keep).
    #[arg(long, alias = "permission-profile")]
    permission: Option<RolePermissionProfile>,
    /// Write to `$HOME/.dingo/roles` instead of the project.
    #[arg(long)]
    global: bool,
    /// Overwrite an existing role on create.
    #[arg(long)]
    force: bool,
    /// Emit a machine-readable JSON object.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Subcommand)]
enum RolesCommand {
    /// Create a role markdown file.
    Create(RoleMutationArgs),
    /// Edit an existing role markdown file; only passed options change.
    Edit(RoleMutationArgs),
    /// Delete a role markdown file.
    Delete {
        /// Role name.
        name: String,
        /// Delete from `$HOME/.dingo/roles` instead of the project.
        #[arg(long)]
        global: bool,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum SoulsCommand {
    /// Create a soul markdown file under `.dingo/souls/<name>.md`.
    Create {
        /// Soul name (written lowercase).
        name: String,
        /// Display label (defaults to title-cased name).
        #[arg(long)]
        label: Option<String>,
        /// Short tagline describing the working style.
        #[arg(long)]
        tagline: Option<String>,
        /// Prompt trigger phrases (comma-separated or repeated).
        #[arg(long, value_delimiter = ',')]
        triggers: Vec<String>,
        /// Optional effort hint (low, medium, high, xhigh).
        #[arg(long)]
        effort: Option<String>,
        /// Risk profile: conservative, balanced, or bold.
        #[arg(long)]
        risk: Option<String>,
        /// Soul instructions markdown.
        #[arg(long)]
        instructions: Option<String>,
        /// Write to `$HOME/.dingo/souls` instead of the project.
        #[arg(long)]
        global: bool,
        /// Overwrite an existing soul file.
        #[arg(long)]
        force: bool,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum MemoryAction {
    /// List pinned and recent memories for the current project.
    List {
        /// Filter by kind (observation, decision, gotcha, handoff, preference).
        #[arg(long)]
        kind: Option<String>,
        /// Maximum entries to display.
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Search memories for the current project using FTS/keyword lookup.
    Search {
        /// Search query keywords.
        query: String,
        /// Filter by kind (observation, decision, gotcha, handoff, preference).
        #[arg(long)]
        kind: Option<String>,
        /// Maximum entries to display.
        #[arg(long, default_value_t = 15)]
        limit: usize,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Add a persistent memory entry for the current project.
    Add {
        /// Short title or summary.
        title: String,
        /// Optional longer body (defaults to `title`).
        #[arg(long)]
        body: Option<String>,
        /// Entry kind (observation, decision, gotcha, handoff, preference).
        #[arg(long, default_value = "observation")]
        kind: String,
        /// Optional tag(s) to attach.
        #[arg(long)]
        tag: Vec<String>,
        /// Pin this memory near the top of session context injection.
        #[arg(long)]
        pinned: bool,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Print full details of a memory entry by numeric ID.
    Get {
        /// Numeric memory ID.
        id: i64,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Delete a memory entry by numeric ID.
    Delete {
        /// Numeric memory ID.
        id: i64,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Capture or refresh a manual handoff summary for a run.
    Handoff {
        /// Optional run ID/prefix/callsign (defaults to `DINGO_RUN_ID` or latest project run).
        #[arg(long)]
        run_id: Option<String>,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum DocsAction {
    /// Initialize optional `docs/wiki/` single-source knowledge base and `.remember/now.md`.
    Init {
        /// Relative wiki directory under project root (defaults to `docs/wiki`).
        #[arg(long)]
        wiki_dir: Option<String>,
        /// Overwrite existing scaffold files.
        #[arg(long)]
        force: bool,
        /// Skip installing the default git `post-commit` docs check hook.
        #[arg(long)]
        no_git_hook: bool,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Check `[[wikilinks]]`, orphan pages missing from `index.md`, and taxonomy drift.
    Check {
        /// Relative wiki directory under project root.
        #[arg(long)]
        wiki_dir: Option<String>,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Run commit/merge docs gate evaluation (invoked by the default `post-commit` hook).
    Hook {
        /// Trigger source (`post-commit`, `merge`, `run_finished`, or `manual`).
        #[arg(long, default_value = "post-commit")]
        trigger: String,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Clear any pending `.dingo/docs-gate.json` stale-code reminder.
    Resolve {
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum ContributeAction {
    /// Prepare a sanitized GitHub issue (dry-run unless `--execute`).
    Issue {
        /// Issue title.
        #[arg(long)]
        title: String,
        /// Short problem summary.
        #[arg(long)]
        summary: String,
        /// Diagnostics text to attach (secrets are redacted).
        #[arg(long, default_value = "")]
        diagnostics: String,
        /// Actually run `gh issue create` instead of previewing it.
        #[arg(long)]
        execute: bool,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Prepare a pull request from the current branch (dry-run unless `--execute`).
    Pr {
        /// Actually run `gh pr create` instead of previewing it.
        #[arg(long)]
        execute: bool,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum NotifyAction {
    /// Show enabled channels and pending pairings.
    Status {
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Send a test notification through every enabled channel.
    Test {
        /// Message body.
        #[arg(long, default_value = "Test notification from Dingo")]
        message: String,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Issue a one-hour pairing code for a Telegram user.
    Pair {
        /// Telegram user ID.
        #[arg(long)]
        user: i64,
        /// Optional Telegram username (informational).
        #[arg(long)]
        username: Option<String>,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Approve a pairing code and allow its user in `notify.toml`.
    Approve {
        /// Pairing code shown by `dingo notify pair`.
        code: String,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum MaintenanceAction {
    /// Show detected/configured maintenance checks, next schedule, and last results.
    Status {
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Run maintenance checks immediately and record results.
    Run {
        /// Optional single check ID to run.
        #[arg(long)]
        id: Option<String>,
        /// Filter by category (tests, dependencies, quality).
        #[arg(long)]
        category: Option<String>,
        /// Only run checks currently due according to their cron schedule.
        #[arg(long)]
        due_only: bool,
        /// Per-check timeout in seconds.
        #[arg(long, default_value_t = 120)]
        timeout: u64,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Write detected default maintenance checks to `.dingo/maintenance.toml`.
    Init {
        /// Overwrite existing `.dingo/maintenance.toml`.
        #[arg(long)]
        force: bool,
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum TrustAction {
    /// List recorded trust approvals.
    List {
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Approve (or re-approve) an artifact's current contents for one project.
    ///
    /// Prints everything the approval covers: the commands, servers, prompts, and rules. It
    /// does not cover the contents of the scripts and programs these start, so a script an
    /// approved command names can change later without a new approval.
    ///
    /// Refused inside a Dingo run, because approving is the user's decision. A process that
    /// outlived the one that started it can hide that it belongs to a run.
    Approve {
        /// Artifact kind: hook, config, permissions, schedules, or maintenance (the project's
        /// .dingo/hooks.toml, config.toml, and so on), mcp, skill, or claude, opencode, codex, or
        /// agy (the project's own settings for that CLI, which are off until approved).
        kind: String,
        /// MCP server name for `mcp`, file path for `skill`; the other kinds take none.
        target: Option<String>,
        /// Project root the approval binds to (defaults to the current directory).
        #[arg(long)]
        project: Option<PathBuf>,
        /// Optional human-readable label.
        #[arg(long)]
        label: Option<String>,
    },
    /// Remove a recorded approval.
    Revoke {
        /// Artifact kind: hook, config, permissions, schedules, maintenance, mcp, skill, claude,
        /// opencode, codex, or agy.
        kind: String,
        /// MCP server name for `mcp`, file path for `skill`; the other kinds take none.
        target: Option<String>,
        /// Project root the approval is bound to (defaults to the current directory).
        #[arg(long)]
        project: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
enum PermAction {
    /// List remembered permission rules.
    List {
        /// Emit a machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Remember an allow rule for an action and resource glob.
    Allow {
        /// Tool action (e.g. `bash`, `write`, or `*`).
        action: String,
        /// Resource glob matched against the action target (e.g. `cargo test*`).
        resource_glob: String,
        /// Project root to scope the rule to (defaults to the current directory).
        #[arg(long)]
        project: Option<PathBuf>,
        /// Optional human-readable note.
        #[arg(long)]
        note: Option<String>,
    },
    /// Remember a deny rule for an action and resource glob.
    Deny {
        /// Tool action (e.g. `bash`, `write`, or `*`).
        action: String,
        /// Resource glob matched against the action target (e.g. `rm -rf *`).
        resource_glob: String,
        /// Project root to scope the rule to (defaults to the current directory).
        #[arg(long)]
        project: Option<PathBuf>,
        /// Optional human-readable note.
        #[arg(long)]
        note: Option<String>,
    },
    /// Delete a remembered rule by ID.
    Revoke {
        /// Rule ID shown by `dingo perm list`.
        rule_id: String,
    },
}

fn main() -> ExitCode {
    match run_cli() {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err}");
            exit_code(classify_error_message(&err))
        }
    }
}

fn run_cli() -> Result<ExitCode, String> {
    let cli = Cli::try_parse().unwrap_or_else(|err| {
        let replaced =
            env::args().find_map(|arg| dingo_core::store::old_names::replaced_option(&arg));
        match replaced.filter(|_| err.kind() == clap::error::ErrorKind::UnknownArgument) {
            Some(hint) => {
                eprintln!("error: {hint}");
                std::process::exit(2)
            }
            None => err.exit(),
        }
    });
    // Before anything that settings of the caller could make fail.
    if matches!(cli.command, Some(Commands::InsideRun)) {
        let inside = trust::inside_run();
        return Ok(ExitCode::from(if inside {
            INSIDE_RUN_EXIT_CODE
        } else {
            0
        }));
    }
    let base_data_dir = resolve_data_dir().map_err(|e| e.to_string())?;
    let effective_profile = cli
        .profile
        .clone()
        .or_else(|| env::var("DINGO_PROFILE").ok());
    let data_dir = if matches!(cli.command, Some(Commands::Dispatch { .. }))
        && cli.profile.is_none()
        && env::var_os("DINGO_RUN_ID").is_some()
    {
        env::var_os("DINGO_DATA_DIR")
            .map(PathBuf::from)
            .unwrap_or(resolve_profile_data_dir(
                &base_data_dir,
                effective_profile.as_deref(),
            )?)
    } else {
        resolve_profile_data_dir(&base_data_dir, effective_profile.as_deref())?
    };
    let cwd = env::current_dir().map_err(|e| format!("cannot read current directory: {e}"))?;

    match cli.command {
        None => handle_attach(&cwd, &data_dir, true),
        // Answered above.
        Some(Commands::InsideRun) => Ok(ExitCode::SUCCESS),
        Some(Commands::SessionTools {
            socket,
            turn,
            browser,
        }) => {
            session_tools::serve(&socket, &turn, browser)?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Commands::PreviewHelper {
            format,
            path,
            part,
            from,
            memory_mb,
        }) => {
            preview::limit_memory(memory_mb * 1024 * 1024);
            println!("{}", preview::run_helper(&format, &path, part, from)?);
            Ok(ExitCode::SUCCESS)
        }
        Some(Commands::DelegateTools { parent }) => {
            let data_dir = env::var_os("DINGO_DATA_DIR")
                .map(PathBuf::from)
                .unwrap_or(data_dir);
            session_tools::serve_dispatch(&data_dir, &parent)?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Commands::Serve) => {
            spawn_background_update_check(&data_dir);
            run_server(&data_dir).map_err(|e| e.to_string())?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Commands::Attach { no_auto_start }) => handle_attach(&cwd, &data_dir, !no_auto_start),
        Some(Commands::Init {
            force,
            with_docs,
            json,
        }) => handle_init(&cwd, &data_dir, force, with_docs, json),
        Some(Commands::Run {
            prompt,
            provider,
            model,
            watchdog,
            no_review,
            no_tui,
            auto_merge,
            effort,
            tools,
            disabled_tools,
            json,
        }) => handle_run(
            &cwd,
            &data_dir,
            prompt,
            provider,
            model,
            watchdog,
            no_review,
            no_tui,
            auto_merge,
            effort,
            tools,
            disabled_tools,
            json,
        ),
        Some(Commands::Status { limit, json }) => handle_status(&data_dir, limit, json),
        Some(Commands::Merge {
            run_id,
            yes,
            diff_only,
            squash,
            json,
        }) => handle_merge(&data_dir, &run_id, yes, diff_only, squash, json),
        Some(Commands::MergeQueue { squash, json }) => handle_merge_queue(&data_dir, squash, json),
        Some(Commands::Rewind {
            run_id,
            steps,
            keep_files,
            json,
        }) => handle_rewind(&data_dir, &run_id, steps, keep_files, json),
        Some(Commands::Compare {
            prompt,
            providers,
            no_review,
            json,
        }) => handle_compare(&cwd, &data_dir, prompt, providers, no_review, json),
        Some(Commands::Dispatch {
            prompt,
            parent,
            provider,
            model,
            role,
            soul,
            no_review,
            wait,
            json,
        }) => handle_dispatch_with_soul(
            &cwd, &data_dir, prompt, parent, provider, model, role, soul, no_review, wait, json,
        ),
        Some(Commands::Skills { command, json }) => handle_skills(&cwd, command, json),
        Some(Commands::Learn { action }) => handle_learn(&cwd, &data_dir, action),
        Some(Commands::Steer {
            run_id,
            message,
            wake_on_restart,
            json,
        }) => handle_steer(&data_dir, &run_id, &message, wake_on_restart, json),
        Some(Commands::Mcp { server, json }) => {
            handle_mcp(&cwd, &data_dir, server.as_deref(), json)
        }
        Some(Commands::Results { run_id }) => handle_results(&data_dir, &run_id),
        Some(Commands::Compact { run_id, json }) => handle_compact(&data_dir, &run_id, json),
        Some(Commands::Roles { command, json }) => handle_roles(&cwd, command, json),
        Some(Commands::Souls { command, json }) => handle_souls(&cwd, command, json),
        Some(Commands::Logs {
            run_id,
            json,
            follow,
        }) => handle_logs(&data_dir, &run_id, json, follow),
        Some(Commands::Search { query, limit, json }) => {
            handle_search(&data_dir, &query, limit, json)
        }
        Some(Commands::Fork {
            run_id,
            prompt,
            json,
        }) => handle_fork(&data_dir, &run_id, prompt, json),
        Some(Commands::Gc { keep, yes, json }) => handle_gc(&data_dir, keep, yes, json),
        Some(Commands::Delete {
            run_id,
            yes,
            force,
            json,
        }) => handle_delete(&data_dir, &run_id, yes, force, json),
        Some(Commands::Workflows { json }) => handle_workflows(&cwd, json),
        Some(Commands::Workflow {
            task,
            name,
            parent,
            preflight,
            json,
        }) => handle_workflow(&cwd, &data_dir, task, name, parent, preflight, json),
        Some(Commands::WorkflowRetryStep { run, step, json }) => {
            handle_workflow_retry_step(&cwd, &data_dir, run, step, json)
        }
        Some(Commands::Goal {
            goal,
            verify,
            allow_no_verify,
            max_iter,
            parent,
            provider,
            model,
            json,
        }) => handle_goal(
            &cwd,
            &data_dir,
            goal,
            verify,
            allow_no_verify,
            max_iter,
            parent,
            provider,
            model,
            json,
        ),
        Some(Commands::Memory { action }) => handle_memory(&cwd, &data_dir, action),
        Some(Commands::Docs { action }) => handle_docs(&cwd, &data_dir, action),
        Some(Commands::Quota { json }) => handle_quota(&data_dir, json),
        Some(Commands::Models { backend, json }) => handle_models(&data_dir, backend, json),
        Some(Commands::Doctor { json }) => handle_doctor(&cwd, &data_dir, json),
        Some(Commands::Replay {
            run_id,
            export,
            real_names,
            format,
            json,
        }) => handle_replay(
            &data_dir,
            &run_id,
            export,
            real_names,
            format.as_deref(),
            json,
        ),
        Some(Commands::Version { json }) => handle_version(&data_dir, json),
        Some(Commands::Update { check, json }) => handle_update(&data_dir, check, json),
        Some(Commands::Web { port }) => {
            let listener = web::claim_port(port)?;
            spawn_background_update_check(&data_dir);
            web::run_web(&data_dir, listener)?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Commands::Schedule { action }) => {
            schedule_cmd::handle_schedule(&cwd, &data_dir, action)
        }
        Some(Commands::Pr { action }) => pr_cmd::handle_pr(&data_dir, action),
        Some(Commands::Eval { action }) => eval_cmd::handle_eval(&cwd, &data_dir, action),
        Some(Commands::Contribute { action }) => handle_contribute(&cwd, action),
        Some(Commands::Notify { action }) => handle_notify(&data_dir, action),
        Some(Commands::Maintenance { action }) => handle_maintenance(&cwd, &data_dir, action),
        Some(Commands::Trust { action }) => handle_trust(&cwd, &data_dir, action),
        Some(Commands::Perm { action }) => handle_perm(&cwd, &data_dir, action),
    }
}

/// How the running daemon's build compares with this `dingo` binary.
#[derive(Debug, PartialEq, Eq)]
enum DaemonBuild {
    Current,
    Stale {
        pid: u32,
        active_runs: usize,
    },
    /// Daemon predates the `version` request and cannot be asked to stop.
    Legacy,
    Unreachable,
}

fn classify_daemon_reply(reply: Option<ServerMessage>, local_build: &str) -> DaemonBuild {
    match reply {
        Some(ServerMessage::Version {
            build_id,
            pid,
            active_runs,
            ..
        }) => {
            if build_id == local_build {
                DaemonBuild::Current
            } else {
                DaemonBuild::Stale { pid, active_runs }
            }
        }
        Some(ServerMessage::Error { .. }) => DaemonBuild::Legacy,
        _ => DaemonBuild::Unreachable,
    }
}

/// Parses one daemon NDJSON line into `(req_id, message)`, tolerating legacy
/// daemons that emit a bare [`ServerMessage`] without an envelope.
fn parse_server_line(line: &str) -> Option<(Option<String>, ServerMessage)> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(env) = serde_json::from_str::<ServerEnvelope>(trimmed) {
        return Some((env.req_id, env.message));
    }
    serde_json::from_str::<ServerMessage>(trimmed)
        .ok()
        .map(|m| (None, m))
}

/// Sends a correlation-tagged [`ClientEnvelope`] to the daemon.
fn send_client_request(
    stream: &mut LocalStream,
    req_id: &str,
    request: ClientRequest,
) -> io::Result<()> {
    let envelope = ClientEnvelope {
        req_id: Some(req_id.to_owned()),
        protocol_version: Some(PROTOCOL_VERSION),
        request,
    };
    let line = serde_json::to_string(&envelope)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    writeln!(stream, "{line}")?;
    stream.flush()
}

fn daemon_request_once(data_dir: &Path, req: &ClientRequest) -> Option<ServerMessage> {
    let req_id = next_req_id();
    let mut stream = LocalStream::connect(socket_path(data_dir)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    send_client_request(&mut stream, &req_id, req.clone()).ok()?;
    let mut reader = BufReader::new(stream);
    // Skip broadcasts that may arrive before the direct reply.
    for _ in 0..32 {
        let mut buf = String::new();
        if reader.read_line(&mut buf).ok()? == 0 {
            return None;
        }
        let Some((rid, msg)) = parse_server_line(&buf) else {
            continue;
        };
        if let Some(rid) = rid {
            if rid != req_id {
                continue;
            }
        }
        if matches!(
            msg,
            ServerMessage::Version { .. }
                | ServerMessage::Error { .. }
                | ServerMessage::Pong
                | ServerMessage::Started { .. }
        ) {
            return Some(msg);
        }
    }
    None
}

/// A `dingo` process in the background that works in `data_dir`. `-p` may have chosen the
/// profile here, or overruled `DINGO_PROFILE`, so the new process and the ones it starts get
/// it spelled out.
fn dingo_for(data_dir: &Path) -> Result<Command, String> {
    let exe = env::current_exe().map_err(|e| format!("cannot locate dingo binary: {e}"))?;
    Ok(dingo_at(exe, data_dir))
}

/// Like [`dingo_for`], for the `dingo` binary at `program`.
pub(crate) fn dingo_at(program: PathBuf, data_dir: &Path) -> Command {
    let mut command = Command::new(program);
    match dingo_core::config::profile_of_data_dir(data_dir) {
        Some(profile) => command.args(["-p", &profile]).env("DINGO_PROFILE", profile),
        None => command.env_remove("DINGO_PROFILE"),
    };
    command
}

/// How long the first start may take. It creates the database, and on Windows the virus scanner
/// reads the new program before it runs.
const DAEMON_START_LIMIT: Duration = Duration::from_secs(30);

pub(crate) fn spawn_daemon(data_dir: &Path) -> Result<(), String> {
    // A file, since the daemon outlives this process and a pipe would break with it.
    let log = data_dir.join("daemon.start.log");
    let stderr = fs::create_dir_all(data_dir)
        .and_then(|()| fs::File::create(&log))
        .map_or_else(|_| Stdio::null(), Stdio::from);
    let mut command = dingo_for(data_dir)?;
    command
        .arg("serve")
        .env_remove(web::KEY_STDIN_ENV)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr);
    // Closing a terminal window ends its foreground process group. The daemon runs the
    // agents, so it must not be in that group.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let mut child = command
        .spawn()
        .map_err(|e| format!("failed to start dingo daemon: {e}"))?;
    let up = wait_for_daemon(&mut child, &log, DAEMON_START_LIMIT, || {
        is_daemon_running(data_dir)
    });
    // Collected when it ends, or it stays in the list of processes as long as this one runs.
    thread::spawn(move || child.wait());
    up
}

/// Waits until `is_up`, or until `child` ends, whose last words are then in `log`.
fn wait_for_daemon(
    child: &mut std::process::Child,
    log: &Path,
    limit: Duration,
    is_up: impl Fn() -> bool,
) -> Result<(), String> {
    let deadline = Instant::now() + limit;
    loop {
        // Asked before `is_up`: a daemon that ends because another one is running is no error.
        let ended = child.try_wait().ok().flatten();
        if is_up() {
            return Ok(());
        }
        if let Some(status) = ended {
            let said = fs::read(log).unwrap_or_default();
            let said = String::from_utf8_lossy(&said);
            let said = said.trim().trim_start_matches("error: ");
            return Err(if said.is_empty() {
                format!("the Dingo daemon ended while it was starting ({status}). Run `dingo serve` to see why.")
            } else {
                format!("the Dingo daemon ended while it was starting: {said}")
            });
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "timed out waiting for the Dingo daemon: no answer within {} seconds. Try again in a moment, or run `dingo serve` to see what it does.",
                limit.as_secs()
            ));
        }
        thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(unix)]
extern "C" {
    fn flock(fd: std::os::raw::c_int, operation: std::os::raw::c_int) -> std::os::raw::c_int;
}

#[cfg(unix)]
const LOCK_EX: std::os::raw::c_int = 2;

/// Holds an advisory lock so concurrent clients serialize daemon restarts.
struct DaemonStartLock {
    _file: fs::File,
}

#[cfg(windows)]
impl Drop for DaemonStartLock {
    fn drop(&mut self) {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::UnlockFileEx;
        use windows_sys::Win32::System::IO::OVERLAPPED;
        let mut overlapped = OVERLAPPED::default();
        unsafe {
            UnlockFileEx(self._file.as_raw_handle() as _, 0, 1, 0, &mut overlapped);
        }
    }
}

fn acquire_daemon_start_lock(data_dir: &Path) -> Result<DaemonStartLock, String> {
    let path = data_dir.join("daemon.start.lock");
    let file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| format!("cannot open daemon start lock {}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX) };
        if rc != 0 {
            return Err(format!(
                "cannot lock daemon start lock {}: {}",
                path.display(),
                io::Error::last_os_error()
            ));
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{LockFileEx, LOCKFILE_EXCLUSIVE_LOCK};
        use windows_sys::Win32::System::IO::OVERLAPPED;
        let mut overlapped = OVERLAPPED::default();
        let ok = unsafe {
            LockFileEx(
                file.as_raw_handle() as _,
                LOCKFILE_EXCLUSIVE_LOCK,
                0,
                1,
                0,
                &mut overlapped,
            )
        };
        if ok == 0 {
            return Err(format!(
                "cannot lock daemon start lock {}: {}",
                path.display(),
                io::Error::last_os_error()
            ));
        }
    }
    Ok(DaemonStartLock { _file: file })
}

/// Resolves a home directory from explicit environment values. Windows prefers
/// `USERPROFILE`, then `HOME`, then `HOMEDRIVE` + `HOMEPATH`; Unix only uses `HOME`.
fn home_dir_from_parts(
    userprofile: Option<&str>,
    home: Option<&str>,
    homedrive: Option<&str>,
    homepath: Option<&str>,
) -> Option<PathBuf> {
    let clean = |value: Option<&str>| {
        value
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
    };
    if let Some(path) = clean(userprofile) {
        return Some(path);
    }
    if let Some(path) = clean(home) {
        return Some(path);
    }
    match (clean(homedrive), clean(homepath)) {
        (Some(drive), Some(path)) => {
            let mut combined = drive.into_os_string();
            combined.push(path);
            Some(PathBuf::from(combined))
        }
        _ => None,
    }
}

/// Returns the current user's home directory using the same precedence as core config.
pub(crate) fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        home_dir_from_parts(
            env::var("USERPROFILE").ok().as_deref(),
            env::var("HOME").ok().as_deref(),
            env::var("HOMEDRIVE").ok().as_deref(),
            env::var("HOMEPATH").ok().as_deref(),
        )
    }
    #[cfg(not(windows))]
    {
        home_dir_from_parts(None, env::var("HOME").ok().as_deref(), None, None)
    }
}

#[cfg(test)]
mod home_dir_tests {
    use super::home_dir_from_parts;
    use std::path::PathBuf;

    #[test]
    fn home_dir_from_parts_matches_core_config_precedence() {
        assert_eq!(
            home_dir_from_parts(Some("C:\\Users\\alice"), Some("/home/alice"), None, None),
            Some(PathBuf::from("C:\\Users\\alice"))
        );
        assert_eq!(
            home_dir_from_parts(Some("  "), Some("/home/alice"), None, None),
            Some(PathBuf::from("/home/alice"))
        );
        assert_eq!(
            home_dir_from_parts(None, None, Some("C:"), Some("\\Users\\bob")),
            Some(PathBuf::from("C:\\Users\\bob"))
        );
        assert_eq!(home_dir_from_parts(None, Some(" "), None, None), None);
    }
}

fn is_busy_shutdown_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("busy") || lower.contains("active runs") || lower.contains("refusing shutdown")
}

/// Restarts a daemon left over from an older install so new requests are understood.
///
/// A `flock` guard serializes concurrent clients, and a stale daemon is asked to
/// shut down only if idle so active runs are never killed.
pub(crate) fn is_daemon_stale(data_dir: &Path) -> bool {
    if !is_daemon_running(data_dir) {
        return false;
    }
    matches!(
        daemon_build(data_dir),
        DaemonBuild::Stale { .. } | DaemonBuild::Legacy
    )
}

fn daemon_build(data_dir: &Path) -> DaemonBuild {
    let reply = daemon_request_once(data_dir, &ClientRequest::Version);
    classify_daemon_reply(reply, &current_build_id())
}

/// Refuses a message with the parts of a meeting unless the daemon is this build. An older one
/// ignores the field that names them, and its agent would get paths that it may not read.
pub(crate) fn check_daemon_takes_meetings(data_dir: &Path) -> Result<(), String> {
    match daemon_build(data_dir) {
        DaemonBuild::Current => Ok(()),
        DaemonBuild::Stale { .. } | DaemonBuild::Legacy => Err(
            "Dingo was updated, but another version of it still runs in the background and cannot \
             pass on this meeting. Wait until the running sessions are done, reload Dingo and send \
             the message again."
                .to_owned(),
        ),
        DaemonBuild::Unreachable => {
            Err("Dingo did not answer in the background. Send the message again.".to_owned())
        }
    }
}

fn ensure_current_daemon(data_dir: &Path) -> Result<(), String> {
    let _guard = acquire_daemon_start_lock(data_dir)?;
    match daemon_build(data_dir) {
        DaemonBuild::Current | DaemonBuild::Unreachable => Ok(()),
        DaemonBuild::Stale { active_runs, .. } if active_runs > 0 => {
            eprintln!(
                "warning: Dingo daemon is from an older build but has {active_runs} active run(s); \
                 restart it after they finish (`dingo` will do it automatically)."
            );
            Ok(())
        }
        DaemonBuild::Stale { pid, .. } => {
            match daemon_request_once(data_dir, &ClientRequest::ShutdownIfIdle) {
                Some(ServerMessage::Pong) => {}
                Some(ServerMessage::Error { message }) if is_busy_shutdown_error(&message) => {
                    eprintln!(
                        "notice: Dingo daemon (pid {pid}) is busy ({message}); leaving it running so active work is not interrupted."
                    );
                    return Ok(());
                }
                Some(ServerMessage::Error { message }) => {
                    eprintln!(
                        "notice: Dingo daemon (pid {pid}) rejected idle shutdown ({message}); trying a plain shutdown."
                    );
                    if let Some(ServerMessage::Error { message }) =
                        daemon_request_once(data_dir, &ClientRequest::Shutdown)
                    {
                        if is_busy_shutdown_error(&message) {
                            eprintln!(
                                "notice: Dingo daemon (pid {pid}) is busy ({message}); leaving it running."
                            );
                        } else {
                            eprintln!(
                                "warning: Dingo daemon (pid {pid}) refused restart ({message}); continuing with existing daemon."
                            );
                        }
                        return Ok(());
                    }
                }
                Some(_) => {}
                None => {
                    eprintln!(
                        "notice: Dingo daemon (pid {pid}) did not confirm an idle shutdown; leaving it running."
                    );
                    return Ok(());
                }
            }
            for _ in 0..40 {
                if !is_daemon_running(data_dir) {
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
            if is_daemon_running(data_dir) {
                return Err(format!(
                    "old Dingo daemon (pid {pid}) did not stop; run `kill {pid}` and retry"
                ));
            }
            eprintln!("Restarted Dingo daemon with the newly installed build.");
            spawn_daemon(data_dir)
        }
        DaemonBuild::Legacy => {
            // It cannot say its process id, and its command line may name no profile.
            let sock = socket_path(data_dir);
            let stop = if cfg!(unix) {
                format!(" with `kill $(lsof -t '{}')`", sock.display())
            } else {
                String::new()
            };
            eprintln!(
                "warning: Dingo daemon is from an older build and does not support new commands \
                 (e.g. delete). Stop it{stop} and run `dingo` again."
            );
            Ok(())
        }
    }
}

fn handle_attach(cwd: &Path, data_dir: &Path, auto_start: bool) -> Result<ExitCode, String> {
    if is_daemon_running(data_dir) && auto_start {
        ensure_current_daemon(data_dir)?;
    }
    if !is_daemon_running(data_dir) {
        if !auto_start {
            return Err("Dingo daemon is not running (run `dingo serve` first)".to_owned());
        }
        spawn_daemon(data_dir)?;
    }

    attach::run_attach(cwd, data_dir)?;
    Ok(ExitCode::SUCCESS)
}

fn handle_init(
    cwd: &Path,
    data_dir: &Path,
    force: bool,
    with_docs: bool,
    json_output: bool,
) -> Result<ExitCode, String> {
    let config_path = init_project(cwd, force).map_err(|e| e.to_string())?;
    let provider_role = cwd.join(".dingo/roles/hunter.md");
    let watchdog_role = cwd.join(".dingo/roles/watchdog.md");
    let docs_report = if with_docs {
        Some(init_project_docs(cwd, None, force)?)
    } else {
        None
    };
    // The user asked for this file and Dingo wrote every byte of it, so its default
    // [verify] command needs no separate review. An agent's own `init` still does.
    if !trust::inside_run() {
        trust::approve_project_file(data_dir, TrustKind::Config, cwd, None, now_ms())
            .map_err(|e| format!("cannot approve {}: {e}", config_path.display()))?;
    }

    if json_output {
        let value = serde_json::json!({
            "initialized": true,
            "config": config_path.display().to_string(),
            "roles": [
                provider_role.display().to_string(),
                watchdog_role.display().to_string(),
            ],
            "docs": docs_report.as_ref().map(|report| serde_json::json!({
                "wiki_dir": report.wiki_dir.display().to_string(),
                "created": report.created.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
                "skipped": report.skipped.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
                "git_hook": report.git_hook_path.as_ref().map(|p| p.display().to_string()),
            })),
        });
        println!("{value}");
    } else {
        println!("Initialized Dingo configuration:");
        println!("  {}", config_path.display());
        println!("  {}", provider_role.display());
        println!("  {}", watchdog_role.display());
        if let Some(ref report) = docs_report {
            println!(
                "Initialized optional knowledge base at {} ({} created, {} skipped)",
                report.wiki_dir.display(),
                report.created.len(),
                report.skipped.len()
            );
            if let Some(ref hook) = report.git_hook_path {
                println!("  git post-commit hook: {}", hook.display());
            }
        } else {
            println!(
                "Tip: run `dingo docs init` to enable an optional project wiki and `.remember/now.md` handoff."
            );
        }
    }
    Ok(exit_code(EXIT_OK))
}

#[allow(clippy::too_many_arguments)]
fn handle_run(
    cwd: &Path,
    data_dir: &Path,
    prompt_arg: Option<String>,
    provider: Option<ProviderId>,
    model: Option<String>,
    watchdog: Option<ProviderId>,
    no_review: bool,
    no_tui: bool,
    auto_merge: bool,
    effort: Option<EffortLevel>,
    tools: Vec<String>,
    disabled_tools: Vec<String>,
    json_output: bool,
) -> Result<ExitCode, String> {
    let prompt = resolve_prompt_input(prompt_arg)?;
    let config = ProjectConfig::load_for_new_run(cwd, data_dir).map_err(|e| e.to_string())?;

    let (role_provider, mut provider_model) = config.resolve_role_with_file(cwd, "hunter");
    // `--effort` applies to this run only and beats the role/default effort from config.
    let provider_effort = effort.or_else(|| config.resolve_effort("hunter"));
    let watchdog_effort = effort.or_else(|| config.resolve_effort("watchdog"));
    let active_provider = provider.unwrap_or(role_provider);
    if provider.is_some_and(|w| w != role_provider) {
        provider_model = None;
    }
    if model.as_deref().is_some_and(|m| !m.trim().is_empty()) {
        provider_model = model;
    }
    let (rev_provider, watchdog_model) = config.resolve_role_with_file(cwd, "watchdog");
    let active_watchdog = if no_review {
        None
    } else {
        watchdog.or(Some(rev_provider))
    };
    let merge_policy = if auto_merge {
        MergePolicy::AutoMerge
    } else {
        MergePolicy::ManualApproval
    };

    let role_instructions = load_role_instructions(cwd, "hunter");
    let watchdog_instructions = load_role_instructions(cwd, "watchdog");
    let parent_run_id = env::var("DINGO_RUN_ID")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());

    let mut permission_policy = load_role_permission_policy(cwd, data_dir, "hunter");
    if !tools.is_empty() {
        permission_policy.enabled_tools = Some(
            tools
                .into_iter()
                .map(|t| t.trim().to_owned())
                .filter(|t| !t.is_empty())
                .collect(),
        );
    }
    if !disabled_tools.is_empty() {
        for tool in disabled_tools {
            let trimmed = tool.trim();
            if !trimmed.is_empty()
                && !permission_policy
                    .disabled_tools
                    .iter()
                    .any(|d| d == trimmed)
            {
                permission_policy.disabled_tools.push(trimmed.to_owned());
            }
        }
    }
    let prompt = accept(data_dir, cwd, prompt)?;
    let options = RunOptions {
        actor: dingo_core::actor::ActorContext::user(),
        project_root: cwd.to_path_buf(),
        data_dir: data_dir.to_path_buf(),
        prompt,
        provider: active_provider,
        watchdog: active_watchdog,
        merge_policy,
        isolated_worktree: false,
        max_retries: config.defaults.max_retries,
        max_tool_calls: config.defaults.max_tool_calls,
        verify: config.verify,
        role_instructions,
        watchdog_instructions,
        parent_run_id,
        role_name: "hunter".to_owned(),
        cancel_flag: None,
        permission_policy,
        approval_handler: None,
    };

    // Accepted for scripts that were written when this command had its own window.
    let _ = no_tui;
    let record = {
        let store = open_store(data_dir)?;
        let provider_adapter = adapter_for_with_model_effort(
            active_provider,
            provider_model.as_deref(),
            provider_effort,
        );
        let watchdog_adapter = active_watchdog
            .map(|k| adapter_for_with_model_effort(k, watchdog_model.as_deref(), watchdog_effort));

        let mut printer = Printer::new(View::of(data_dir, cwd), json_output);
        let mut current_run_id: Option<String> = None;
        dingo_core::engine::execute_run_with_routing(
            &store,
            provider_adapter.as_ref(),
            watchdog_adapter.as_deref(),
            &options,
            Some(dingo_core::config::RoleModelConfig {
                provider: Some(options.provider),
                model: provider_model,
                effort: provider_effort,
            }),
            &mut |progress| {
                if let RunProgress::RunStarted { run_id, .. } = &progress {
                    current_run_id = Some(run_id.clone());
                }
                printer.print(current_run_id.as_deref().unwrap_or_default(), progress);
            },
        )
        .map_err(|e| e.to_string())?
    };

    let store = open_store(data_dir)?;
    let verifications = store.list_verifications(&record.id).unwrap_or_default();
    let passed_count = verifications.iter().filter(|v| v.passed).count();
    let results = last_results(data_dir, &record);
    let code = code_with_results(run_exit_code(&record, &verifications), &results);

    if json_output {
        println!(
            "{}",
            run_result_json(&record, &verifications, &results, code)
        );
    } else {
        println!();
        println!("Run summary:");
        println!("  run_id: {}", record.id);
        println!("  status: {}", record.status.as_str());
        println!("  backend: {}", record.provider);
        if let Some(ref branch) = record.branch_name {
            println!("  branch: {branch}");
        }
        println!(
            "  tokens: in={} out={}",
            record.input_tokens, record.output_tokens
        );
        println!(
            "  verifications: {}/{} passed",
            passed_count,
            verifications.len()
        );
        if let Some(skipped) = verifications.iter().find(|v| v.not_run) {
            println!("  verification did not run: {}", skipped.detail());
        }
        if record.status == RunStatus::ReadyForMerge && record.branch_name.is_some() {
            let short_id: String = record.id.chars().take(8).collect();
            println!("  next: dingo merge {short_id}");
        }
        if let Some(ref err) = record.error {
            eprintln!("  error: {err}");
        }
        print_results(&results);
    }

    Ok(exit_code(code))
}

/// Lets text of the user into the session of `folder`, and tells them what is not sure about it.
fn accept(data_dir: &Path, folder: &Path, text: String) -> Result<UserText, String> {
    let accepted = UserText::from(text).accept(data_dir, folder);
    let accepted = accepted.map_err(|err| err.to_string())?;
    if let Some(notice) = private_chat::about_left(accepted.left()) {
        eprintln!("{notice}");
    }
    Ok(accepted.into())
}

/// What the last turn of a private session brought back to the folder of the user, `None` for an
/// ordinary session, or why nobody can say it.
type LastResults = Result<Option<Turn>, String>;

fn last_results(data_dir: &Path, run: &RunRecord) -> LastResults {
    // A view takes a folder that it cannot place for an ordinary one.
    match PrivateWorkspaces::new(data_dir).session_at(&run.project_root) {
        Ok(Some(_)) => {}
        Ok(None) => return Ok(None),
        // The sandbox of an agent hides the folder of the copies, and no agent starts a private
        // session.
        Err(_) if dingo_core::trust::inside_run() => return Ok(None),
        Err(why) => return Err(why.to_string()),
    }
    let turn = View::of(data_dir, &run.project_root).turns(run)?.pop();
    let turn = turn.ok_or("Dingo has no record of what this session brought back.")?;
    Ok(Some(turn.on_screen()))
}

/// A script must not go on with results that are not there.
fn code_with_results(code: u8, results: &LastResults) -> u8 {
    let brought = results
        .as_ref()
        .map(|turn| turn.as_ref().map(|it| &it.brought));
    match brought {
        Ok(None | Some(Brought::Back(_))) => code,
        Ok(Some(Brought::Missing { .. })) | Err(_) if code == EXIT_OK => EXIT_ERROR,
        _ => code,
    }
}

fn print_results(results: &LastResults) {
    match results {
        Ok(None) => {}
        Ok(Some(turn)) => print!("{}", results_text(turn)),
        Err(why) => eprintln!("  results: Dingo cannot say what came back. {why}"),
    }
}

fn results_text(turn: &Turn) -> String {
    let mut lines = vec![format!("  results: {turn}")];
    if let Brought::Back(results) = &turn.brought {
        let folder = results.folder.iter();
        lines.extend(folder.map(|folder| format!("  folder: {}", folder.display())));
        lines.extend(results.written.iter().map(|file| format!("    {file}")));
        let not_returned = results.not_returned.iter();
        lines.extend(not_returned.map(|(file, why)| format!("    not returned: {file} ({why})")));
        let unknown = results.unknown.iter();
        lines.extend(unknown.map(|(file, code)| {
            format!("    no real name is known for {code}, it stays in: {file}")
        }));
        let deleted = results.deleted.iter();
        lines.extend(deleted.map(|file| {
            format!("    the agent deleted it, your original was not touched: {file}")
        }));
        let changed = results.changed_originals.iter();
        lines
            .extend(changed.map(|file| format!("    your original was changed meanwhile: {file}")));
    }
    lines.join("\n") + "\n"
}

/// Tries again to bring the results of the last turn back.
fn handle_results(data_dir: &Path, run_id: &str) -> Result<ExitCode, String> {
    let store = open_store(data_dir)?;
    let run = store
        .find_run_by_prefix(run_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("run '{run_id}' not found"))?;
    private_chat::bring_results_again(&store, data_dir, &run.id)?;
    let results = last_results(data_dir, &run);
    print_results(&results);
    Ok(exit_code(code_with_results(EXIT_OK, &results)))
}

/// Prints a run while it works, with the real names of a private session.
struct Printer {
    view: View,
    live: private_view::Live,
    json: Option<JsonEventStream>,
}

impl Printer {
    fn new(view: View, json_output: bool) -> Self {
        if let Some(why) = view.names_are_hidden() {
            eprintln!("The names stay hidden: {why}");
        }
        Self {
            live: view.live(),
            view,
            json: json_output.then(JsonEventStream::new),
        }
    }

    fn print(&mut self, run_id: &str, progress: RunProgress) {
        // Send the original masked event to automation before the terminal restores names.
        if let Some(json) = &mut self.json {
            json.emit_progress(run_id, &progress);
            return;
        }
        if let RunProgress::Agent { role, event } = progress {
            for (role, event) in self.live.next(&role, event) {
                let event = event.on_screen();
                print_progress(&RunProgress::Agent { role, event });
            }
            return;
        }
        self.finish();
        let shown = self.view.all(progress).on_screen();
        print_progress(&shown);
    }

    /// Prints the end of an answer that broke off in the middle of a word.
    fn finish(&mut self) {
        if let Some((role, event)) = self.live.finish() {
            let event = event.on_screen();
            print_progress(&RunProgress::Agent { role, event });
        }
    }
}

/// Monotonic NDJSON event stream state for `--json` output.
struct JsonEventStream {
    seq: u64,
}

impl JsonEventStream {
    fn new() -> Self {
        Self { seq: 0 }
    }

    fn emit_progress(&mut self, run_id: &str, progress: &RunProgress) {
        // A lead agent reads this stream when it delegates with `dingo dispatch --json`.
        if let RunProgress::Agent {
            event: AgentEvent::Thinking { .. },
            ..
        } = progress
        {
            return;
        }
        self.seq += 1;
        println!("{}", progress_envelope(run_id, self.seq, progress));
    }
}

/// Builds the structured NDJSON envelope for a single [`RunProgress`] event.
fn progress_envelope(run_id: &str, seq: u64, progress: &RunProgress) -> serde_json::Value {
    let timestamp_ms = now_ms();
    match progress {
        RunProgress::RunStarted { role_name, .. } => serde_json::json!({
            "type": "run_started",
            "run_id": run_id,
            "role": role_name,
            "timestamp_ms": timestamp_ms,
            "schema_version": EVENT_SCHEMA_VERSION,
            "seq": seq,
            "payload": serde_json::to_value(progress).unwrap_or(serde_json::Value::Null),
        }),
        RunProgress::StatusChanged {
            status,
            attempt,
            max_attempts,
        } => serde_json::json!({
            "type": "status_changed",
            "run_id": run_id,
            "timestamp_ms": timestamp_ms,
            "schema_version": EVENT_SCHEMA_VERSION,
            "seq": seq,
            "payload": {
                "status": status,
                "attempt": attempt,
                "max_attempts": max_attempts,
            },
        }),
        RunProgress::WorktreeCreated { path, branch } => serde_json::json!({
            "type": "worktree_created",
            "run_id": run_id,
            "timestamp_ms": timestamp_ms,
            "schema_version": EVENT_SCHEMA_VERSION,
            "seq": seq,
            "payload": {
                "path": path.display().to_string(),
                "branch": branch,
            },
        }),
        RunProgress::Agent { role, event } => serde_json::json!({
            "type": "event",
            "run_id": run_id,
            "role": role,
            "timestamp_ms": timestamp_ms,
            "schema_version": EVENT_SCHEMA_VERSION,
            "seq": seq,
            "event": event,
        }),
        RunProgress::Verification(result) => serde_json::json!({
            "type": "verification",
            "run_id": run_id,
            "timestamp_ms": timestamp_ms,
            "schema_version": EVENT_SCHEMA_VERSION,
            "seq": seq,
            "payload": result,
        }),
        RunProgress::ReviewOutcome { approved, feedback } => serde_json::json!({
            "type": "review_outcome",
            "run_id": run_id,
            "timestamp_ms": timestamp_ms,
            "schema_version": EVENT_SCHEMA_VERSION,
            "seq": seq,
            "payload": {
                "approved": approved,
                "feedback": feedback,
            },
        }),
    }
}

/// Builds the final `run_result` NDJSON summary line.
fn run_result_json(
    record: &RunRecord,
    verifications: &[VerificationResult],
    results: &LastResults,
    exit_code: u8,
) -> serde_json::Value {
    let exec_dir = record
        .worktree_path
        .as_deref()
        .unwrap_or(record.project_root.as_path());
    let mut line = serde_json::json!({
        "type": "run_result",
        "run_id": record.id,
        "status": record.status,
        "exec_dir": exec_dir.display().to_string(),
        "worktree_path": record.worktree_path.as_ref().map(|p| p.display().to_string()),
        "verifications": verifications,
        "usage": {
            "input_tokens": record.input_tokens,
            "output_tokens": record.output_tokens,
            "cache_read_tokens": record.cache_read_tokens,
            "cache_write_tokens": record.cache_write_tokens,
        },
        "exit_code": exit_code,
    });
    match results {
        Ok(None) => {}
        // Automation may log this line. Keep names, paths and free-form errors in the local view.
        Ok(Some(turn)) => {
            line["results"] = match &turn.brought {
                Brought::Back(files) => serde_json::json!({
                    "state": "back",
                    "counts": {
                        "written": files.written.len(),
                        "not_returned": files.not_returned.len(),
                        "unknown": files.unknown.len(),
                        "deleted": files.deleted.len(),
                        "changed_originals": files.changed_originals.len(),
                    },
                }),
                Brought::Missing { .. } => serde_json::json!({"state": "missing"}),
            };
        }
        Err(_) => line["results"] = serde_json::json!({"state": "unknown"}),
    }
    line
}

/// Builds an NDJSON envelope for a stored event (`dingo logs --json`).
fn stored_event_json(run_id: &str, event: &StoredEvent) -> serde_json::Value {
    serde_json::json!({
        "type": "event",
        "run_id": run_id,
        "seq": event.seq,
        "role": event.role,
        "timestamp_ms": event.created_at_ms,
        "schema_version": EVENT_SCHEMA_VERSION,
        "event": event.event,
    })
}

fn print_progress(progress: &RunProgress) {
    match progress {
        RunProgress::RunStarted {
            run_id,
            parent_run_id,
            role_name,
            provider,
            prompt,
            name,
            ..
        } => {
            let role_name = dingo_core::role_display_name(role_name);
            let tag = name
                .as_deref()
                .map(|n| format!(" name={n}"))
                .unwrap_or_default();
            if let Some(parent) = parent_run_id {
                println!(
                    "[run_started] id={run_id}{tag} parent={parent} role={role_name} backend={provider} prompt={prompt}"
                );
            } else {
                println!(
                    "[run_started] id={run_id}{tag} role={role_name} backend={provider} prompt={prompt}"
                );
            }
        }
        RunProgress::StatusChanged {
            status,
            attempt,
            max_attempts,
        } => {
            println!(
                "[status] {} (attempt {}/{})",
                status.as_str(),
                attempt,
                max_attempts
            );
        }
        RunProgress::WorktreeCreated { path, branch } => {
            println!("[worktree] {branch} ({})", path.display());
        }
        RunProgress::Agent { role, event } => print_event(role, event),
        RunProgress::Verification(res) => {
            println!(
                "[verify] [{}] {} ({})",
                res.label(),
                res.command,
                res.detail()
            );
        }
        RunProgress::ReviewOutcome { approved, feedback } => {
            if *approved {
                println!("[review] VERDICT: APPROVE");
            } else {
                let msg = feedback.as_deref().unwrap_or("rejected");
                eprintln!("[review] VERDICT: REJECT: {msg}");
            }
        }
    }
}

fn print_event(role: &str, event: &AgentEvent) {
    let role = dingo_core::role_display_name(role);
    match event {
        AgentEvent::Started { cli, model, .. } => match model {
            Some(m) => println!("[{role}:started] cli={cli} model={m}"),
            None => println!("[{role}:started] cli={cli}"),
        },
        AgentEvent::TextDelta { text } => {
            println!("[{role}:text] {text}");
        }
        AgentEvent::Thinking { .. } => {}
        AgentEvent::ToolCall { name, .. } => {
            println!("[{role}:tool_call] {name}");
        }
        AgentEvent::ToolResult { name, is_error, .. } => {
            println!("[{role}:tool_result] {name} error={is_error}");
        }
        AgentEvent::Usage {
            input_tokens,
            output_tokens,
            ..
        } => {
            println!("[{role}:usage] in={input_tokens} out={output_tokens}");
        }
        AgentEvent::Completed { summary } => match summary {
            Some(text) if !text.trim().is_empty() => println!("[{role}:completed] {text}"),
            _ => println!("[{role}:completed]"),
        },
        AgentEvent::Failed { message } => {
            eprintln!("[{role}:failed] {message}");
        }
        AgentEvent::Notice { text, .. } => {
            eprintln!("[{role}:notice] {text}");
        }
        AgentEvent::Unknown => {
            eprintln!("[{role}:unknown] event from a newer schema version skipped");
        }
    }
}

fn handle_status(data_dir: &Path, limit: usize, json_output: bool) -> Result<ExitCode, String> {
    let store = open_store(data_dir)?;
    let runs = store.list_runs(limit).map_err(|e| e.to_string())?;
    let runs = shown_runs(data_dir, runs);

    if json_output {
        let items: Vec<_> = runs
            .iter()
            .map(|run| {
                serde_json::json!({
                    "id": run.id,
                    "name": run.display_name(),
                    "status": run.status,
                    "provider": run.provider,
                    "branch": run.branch_name,
                    "input_tokens": run.input_tokens,
                    "output_tokens": run.output_tokens,
                    "cache_hit_pct": compute_cache_hit_pct(
                        run.input_tokens,
                        run.cache_read_tokens,
                        run.cache_write_tokens,
                    ),
                    "prompt": run.prompt,
                    "end": run.end.as_ref().map(|end| end.to_json()),
                    "waits_until_ms": run.waits_until_ms,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::json!({"count": items.len(), "runs": items})
        );
        return Ok(exit_code(EXIT_OK));
    }

    if runs.is_empty() {
        println!("No runs recorded yet.");
        return Ok(exit_code(EXIT_OK));
    }

    println!(
        "{:<10} {:<14} {:<16} {:<10} {:<16} {:<16} {:<7} PROMPT",
        "ID", "NAME", "STATUS", "BACKEND", "BRANCH", "TOKENS(IN/OUT)", "CACHE"
    );
    for run in runs {
        let short_id: String = run.id.chars().take(8).collect();
        let callsign = truncate_single_line(&run.display_name(), 14);
        let branch = run.branch_name.as_deref().unwrap_or("-");
        let tokens = format!("{}/{}", run.input_tokens, run.output_tokens);
        let cache = compute_cache_hit_pct(
            run.input_tokens,
            run.cache_read_tokens,
            run.cache_write_tokens,
        )
        .map(|p| format!("{p}%"))
        .unwrap_or_else(|| "-".to_owned());
        let prompt = truncate_single_line(&run.prompt, 36);
        println!(
            "{:<10} {:<14} {:<16} {:<10} {:<16} {:<16} {:<7} {}",
            short_id,
            callsign,
            run.status.as_str(),
            run.provider.name(),
            branch,
            tokens,
            cache,
            prompt
        );
        if let Some(end) = &run.end {
            println!("{:<10} {}", "", end_line(end));
        }
        if let Some(until) = run.waits_until_ms {
            println!(
                "{:<10} waits until {}",
                "",
                dingo_core::clock::iso8601_at(until)
            );
        }
    }

    Ok(exit_code(EXIT_OK))
}

/// Why a run broke off, on one line below its row.
fn end_line(end: &dingo_core::store::ends::RunEnd) -> String {
    let when = dingo_core::clock::format_timestamp_with_relative(end.at_ms);
    let mut line = format!("{when}: {}", end.reason());
    if let Some(signal) = end.signal {
        line.push_str(&format!(" Signal {signal}."));
    }
    let said = end.last_error.as_deref().and_then(|e| e.lines().last());
    if let Some(said) = said.filter(|said| !line.contains(said)) {
        line.push_str(&format!(" Last error: {}", truncate_single_line(said, 120)));
    }
    line
}

#[allow(clippy::too_many_arguments)]
fn handle_merge(
    data_dir: &Path,
    run_id: &str,
    yes: bool,
    diff_only: bool,
    squash: bool,
    json_output: bool,
) -> Result<ExitCode, String> {
    let store = open_store(data_dir)?;
    let run = store
        .find_run_by_prefix(run_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("run '{run_id}' not found"))?;

    if !matches!(run.status, RunStatus::ReadyForMerge | RunStatus::Completed) {
        return Err(format!(
            "run '{}' is '{}', expected 'ready_for_merge' or 'completed'",
            run.id,
            run.status.as_str()
        ));
    }

    let branch_name = run
        .branch_name
        .as_deref()
        .ok_or_else(|| format!("run '{}' has no isolated git worktree branch", run.id))?;
    let base_branch = run
        .base_branch
        .as_deref()
        .ok_or_else(|| format!("run '{}' is missing base branch metadata", run.id))?;

    if diff_only {
        let diff = diff_worktree_branch(&run.project_root, base_branch, branch_name, false)
            .map_err(|e| e.to_string())?;
        if json_output {
            println!(
                "{}",
                serde_json::json!({
                    "run_id": run.id,
                    "branch": branch_name,
                    "base_branch": base_branch,
                    "diff_only": true,
                    "merged": false,
                    "diff": diff,
                })
            );
        } else if diff.trim().is_empty() {
            println!("(no file changes on branch {branch_name})");
        } else {
            println!("{diff}");
        }
        return Ok(exit_code(EXIT_OK));
    }

    if let Some(objection) = dingo_core::diff_review::merge_objection(data_dir, &run) {
        return Err(objection);
    }

    let stat = diff_worktree_branch(&run.project_root, base_branch, branch_name, true)
        .map_err(|e| e.to_string())?;
    if !json_output {
        if stat.trim().is_empty() {
            println!("Diff stat: (no file changes on branch {branch_name})");
        } else {
            println!("Diff stat:\n{stat}");
        }
    }

    if !yes && !json_output {
        print!("Merge branch '{branch_name}' into '{base_branch}'? [y/N]: ");
        io::stdout().flush().map_err(|e| e.to_string())?;
        let mut answer = String::new();
        io::stdin()
            .read_line(&mut answer)
            .map_err(|e| e.to_string())?;
        let trimmed = answer.trim().to_ascii_lowercase();
        if trimmed != "y" && trimmed != "yes" {
            println!("Merge cancelled.");
            return Ok(exit_code(EXIT_CANCELLED));
        }
    }

    let stacked = Stacked::on(
        &store,
        &run.project_root,
        Some(branch_name),
        Some(base_branch),
    );
    merge_worktree_branch_with_options(
        &run.project_root,
        run.worktree_path.as_deref(),
        branch_name,
        base_branch,
        squash,
    )
    .map_err(|e| e.to_string())?;

    stacked.forget(&store, &run.id).map_err(|e| e.to_string())?;
    store
        .transition_run_status(&run.id, RunStatus::Completed, None, None)
        .map_err(|e| e.to_string())?;

    if json_output {
        println!(
            "{}",
            serde_json::json!({
                "run_id": run.id,
                "branch": branch_name,
                "base_branch": base_branch,
                "diff_only": false,
                "merged": true,
                "squash": squash,
            })
        );
    } else if squash {
        println!(
            "Squash merged {branch_name} into {base_branch} (run {})",
            run.id
        );
    } else {
        println!("Merged {branch_name} into {base_branch} (run {})", run.id);
    }
    Ok(exit_code(EXIT_OK))
}

fn handle_merge_queue(
    data_dir: &Path,
    squash: bool,
    json_output: bool,
) -> Result<ExitCode, String> {
    let store = open_store(data_dir)?;
    let _ = reconcile_stale_merge_runs(&store, &HashSet::new());
    let queued = eligible_merge_runs(&store, &HashSet::new())?;

    if queued.is_empty() {
        if json_output {
            println!("{}", serde_json::json!({"outcomes": [], "failed": false}));
        } else {
            println!("No pending worktree branches queued for merge.");
        }
        return Ok(exit_code(EXIT_OK));
    }

    let mut had_conflict = false;
    let mut had_verify_failure = false;
    let mut had_error = false;
    let mut had_not_verified = false;
    let mut json_outcomes = Vec::with_capacity(queued.len());
    let report = |project_root: &Path, outcome: &MergeQueueOutcome| {
        let (status, tag, detail) = match &outcome.status {
            MergeQueueStatus::Merged => ("merged", "MERGED", None),
            MergeQueueStatus::Conflict(msg) => {
                had_conflict = true;
                ("conflict", "CONFLICT", Some(msg.clone()))
            }
            MergeQueueStatus::VerificationFailed(cmd) => {
                had_verify_failure = true;
                ("verification_failed", "VERIFY FAILED", Some(cmd.clone()))
            }
            MergeQueueStatus::NotVerified(reason) => {
                had_not_verified = true;
                ("not_verified", "NOT VERIFIED", Some(reason.clone()))
            }
            MergeQueueStatus::Error(msg) => {
                had_error = true;
                ("error", "ERROR", Some(msg.clone()))
            }
        };
        if json_output {
            json_outcomes.push(serde_json::json!({
                "run_id": outcome.run_id,
                "project_root": project_root,
                "branch": outcome.branch_name,
                "status": status,
                "detail": detail,
            }));
            return;
        }
        let short = &outcome.run_id[..outcome.run_id.len().min(8)];
        let run = format!(
            "[{tag}] {short} ({}) in {}",
            outcome.branch_name,
            project_root.display()
        );
        match (&outcome.status, detail) {
            (MergeQueueStatus::VerificationFailed(cmd), _) => println!("{run}: `{cmd}`"),
            (MergeQueueStatus::NotVerified(_), Some(reason)) => {
                println!("{run}: not merged, {reason}")
            }
            (_, Some(detail)) => println!("{run}: {detail}"),
            (_, None) => println!("{run}"),
        }
    };
    merge_queued_runs(&store, data_dir, queued, squash, |_, _| Ok(()), report);

    if json_output {
        println!(
            "{}",
            serde_json::json!({
                "outcomes": json_outcomes,
                "failed": had_conflict || had_verify_failure || had_error || had_not_verified,
            })
        );
    }

    let code = if had_conflict {
        EXIT_CONFLICT_OR_BUSY
    } else if had_verify_failure {
        EXIT_VERIFY_OR_REVIEW_FAILED
    } else if had_error {
        EXIT_ERROR
    } else if had_not_verified {
        EXIT_NOT_VERIFIED
    } else {
        EXIT_OK
    };
    Ok(exit_code(code))
}

fn handle_rewind(
    data_dir: &Path,
    run_id: &str,
    steps: usize,
    keep_files: bool,
    json_output: bool,
) -> Result<ExitCode, String> {
    let store = open_store(data_dir)?;
    let cp = dingo_core::rewind::rewind_run_with_options(&store, run_id, steps.max(1), !keep_files)
        .map_err(|e| e.to_string())?;
    let short_sha = &cp.commit_sha[..cp.commit_sha.len().min(8)];
    if json_output {
        println!(
            "{}",
            serde_json::json!({
                "run_id": cp.run_id,
                "label": cp.label,
                "commit_sha": cp.commit_sha,
            })
        );
    } else {
        let what = if keep_files {
            "files kept".to_owned()
        } else {
            format!("commit {short_sha}")
        };
        println!("Rewound run {} to {} ({what})", cp.run_id, cp.label);
    }
    Ok(exit_code(EXIT_OK))
}

fn handle_compare(
    cwd: &Path,
    data_dir: &Path,
    prompt: String,
    providers: Vec<ProviderId>,
    no_review: bool,
    json_output: bool,
) -> Result<ExitCode, String> {
    let backends = if providers.is_empty() {
        vec![ProviderId::CLAUDE, ProviderId::OPENCODE]
    } else {
        providers
    };

    let config = ProjectConfig::load_for_new_run(cwd, data_dir).map_err(|e| e.to_string())?;
    let policy = load_role_permission_policy(cwd, data_dir, "hunter");
    let (rev_provider, watchdog_model) = config.resolve_role_with_file(cwd, "watchdog");
    let active_watchdog = if no_review { None } else { Some(rev_provider) };
    let role_instructions = load_role_instructions(cwd, "hunter");
    let watchdog_instructions = load_role_instructions(cwd, "watchdog");

    let mut handles = Vec::with_capacity(backends.len());
    for kind in backends {
        let cwd_owned = cwd.to_path_buf();
        let data_owned = data_dir.to_path_buf();
        let prompt_owned = prompt.clone();
        let verify = config.verify.clone();
        let policy_owned = policy.clone();
        let role_inst = role_instructions.clone();
        let rev_inst = watchdog_instructions.clone();
        let rev_model = watchdog_model.clone();
        let max_retries = config.defaults.max_retries;
        let max_tool_calls = config.defaults.max_tool_calls;
        let provider_effort = config.resolve_effort("hunter");
        let watchdog_effort = config.resolve_effort("watchdog");

        handles.push(thread::spawn(move || {
            let store = open_store(&data_owned)?;
            let provider_adapter = adapter_for_with_model_effort(kind, None, provider_effort);
            let watchdog_adapter = active_watchdog
                .map(|k| adapter_for_with_model_effort(k, rev_model.as_deref(), watchdog_effort));
            let options = RunOptions {
                actor: dingo_core::actor::ActorContext::user(),
                project_root: cwd_owned,
                data_dir: data_owned,
                parent_run_id: None,
                role_name: "hunter".to_owned(),
                prompt: prompt_owned.into(),
                provider: kind,
                watchdog: active_watchdog,
                merge_policy: MergePolicy::ManualApproval,
                isolated_worktree: true,
                max_retries,
                max_tool_calls,
                verify,
                role_instructions: role_inst,
                watchdog_instructions: rev_inst,
                cancel_flag: None,
                permission_policy: policy_owned,
                approval_handler: None,
            };
            execute_run(
                &store,
                provider_adapter.as_ref(),
                watchdog_adapter.as_deref(),
                &options,
                &mut |_| {},
            )
            .map_err(|e| e.to_string())
        }));
    }

    if !json_output {
        println!(
            "{:<10} {:<14} {:<16} {:<14} DIFF STAT",
            "ID", "BACKEND", "STATUS", "TOKENS(I/O)"
        );
    }
    let store = open_store(data_dir)?;
    let mut all_ok = true;
    let mut skipped_checks = Vec::new();
    let mut json_results = Vec::with_capacity(handles.len());
    for handle in handles {
        match handle
            .join()
            .unwrap_or_else(|_| Err("compare runner panicked".to_owned()))
        {
            Ok(run) => {
                if run.status == RunStatus::Failed {
                    all_ok = false;
                }
                let verifications = store.list_verifications(&run.id).unwrap_or_default();
                let skipped = verifications.iter().find(|v| v.not_run);
                let verification = if skipped.is_some() {
                    "not_run"
                } else if verifications.iter().any(VerificationResult::failed) {
                    "failed"
                } else if verifications.is_empty() {
                    "none"
                } else {
                    "passed"
                };
                let short = &run.id[..run.id.len().min(8)];
                if let Some(skipped) = skipped {
                    skipped_checks.push(format!("{short}: {}", skipped.detail()));
                }
                let tokens = format!("{}/{}", run.input_tokens, run.output_tokens);
                let stat = match (run.base_branch.as_deref(), run.branch_name.as_deref()) {
                    (Some(base), Some(branch)) => {
                        diff_worktree_branch(&run.project_root, base, branch, true)
                            .unwrap_or_default()
                    }
                    _ => String::new(),
                };
                if json_output {
                    json_results.push(serde_json::json!({
                        "run_id": run.id,
                        "provider": run.provider,
                        "status": run.status,
                        "input_tokens": run.input_tokens,
                        "output_tokens": run.output_tokens,
                        "verification": verification,
                        "diff_stat": stat,
                    }));
                } else {
                    println!(
                        "{:<10} {:<14} {:<16} {:<14} {}",
                        short,
                        run.provider,
                        run.status.as_str(),
                        tokens,
                        truncate_single_line(&stat, 64)
                    );
                }
            }
            Err(err) => {
                all_ok = false;
                eprintln!("[ERROR] {err}");
            }
        }
    }

    if json_output {
        println!(
            "{}",
            serde_json::json!({
                "ok": all_ok && skipped_checks.is_empty(),
                "results": json_results,
            })
        );
    } else {
        for skipped in &skipped_checks {
            println!("verification did not run for {skipped}");
        }
    }

    Ok(exit_code(if !all_ok {
        EXIT_ERROR
    } else if !skipped_checks.is_empty() {
        EXIT_NOT_VERIFIED
    } else {
        EXIT_OK
    }))
}

#[allow(clippy::too_many_arguments)]
fn handle_dispatch(
    cwd: &Path,
    data_dir: &Path,
    prompt: String,
    parent: Option<String>,
    provider: Option<ProviderId>,
    model: Option<String>,
    role: Option<String>,
    no_review: bool,
    wait: bool,
    json_output: bool,
) -> Result<ExitCode, String> {
    handle_dispatch_with_soul(
        cwd,
        data_dir,
        prompt,
        parent,
        provider,
        model,
        role,
        None,
        no_review,
        wait,
        json_output,
    )
}

#[allow(clippy::too_many_arguments)]
fn handle_dispatch_with_soul(
    cwd: &Path,
    data_dir: &Path,
    prompt: String,
    parent: Option<String>,
    provider: Option<ProviderId>,
    model: Option<String>,
    role: Option<String>,
    soul: Option<String>,
    no_review: bool,
    wait: bool,
    json_output: bool,
) -> Result<ExitCode, String> {
    let raw_parent = parent.or_else(|| {
        env::var("DINGO_RUN_ID")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    });
    let queued_run_id = env::var("DINGO_QUEUED_RUN_ID")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    if queued_run_id.is_some() {
        env::remove_var("DINGO_QUEUED_RUN_ID");
    }
    // What a detached process has to be told to execute this same dispatch.
    let mut detached_args: Vec<String> = vec!["dispatch".to_owned()];
    for (flag, value) in [
        ("--parent", raw_parent.clone()),
        ("--provider", provider.map(|w| w.to_string())),
        ("--model", model.clone()),
        ("--role", role.clone()),
        ("--soul", soul.clone()),
    ] {
        detached_args.extend(value.map(|value| format!("{flag}={value}")));
    }
    if no_review {
        detached_args.push("--no-review".to_owned());
    }
    detached_args.extend(["--".to_owned(), prompt.clone()]);
    let wait = wait || queued_run_id.is_some();

    if raw_parent.is_some() && (provider.is_some() || model.is_some()) {
        return Err("delegated tasks must use role routing".into());
    }
    let requested_role = role
        .map(|r| dingo_core::role_id_for_name(&r))
        .filter(|r| !r.is_empty());
    let active_role = requested_role
        .clone()
        .unwrap_or_else(|| "hunter".to_owned());
    if requested_role.is_some() {
        validate_known_role(cwd, &active_role).map_err(|e| e.to_string())?;
    }

    let config = ProjectConfig::load_for_new_run(cwd, data_dir).map_err(|e| e.to_string())?;
    let role_summary = load_role_summary(cwd, &active_role);
    let selected_soul = resolve_soul_selection(
        cwd,
        soul.as_deref(),
        role_summary
            .as_ref()
            .and_then(|summary| summary.default_soul.as_deref()),
    )?;
    let selected_soul_name = selected_soul.as_ref().map(|soul| soul.name.clone());
    let overrides = dingo_core::config::load_persisted_role_overrides(data_dir);
    let (role_provider, mut role_model) =
        dingo_core::config::resolve_role_with_overrides(&config, cwd, &overrides, &active_role);
    let provider_effort =
        dingo_core::config::resolve_effort_with_overrides(&config, &overrides, None, &active_role);
    let watchdog_effort = config.resolve_effort("watchdog");
    let active_provider = provider.unwrap_or(role_provider);
    if provider.is_some_and(|w| w != role_provider) {
        role_model = None;
    }
    let explicit_model = model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_owned);
    if let Some(ref m) = explicit_model {
        role_model = Some(m.clone());
    }

    if queued_run_id.is_none() && is_daemon_running(data_dir) {
        // Dispatch only needs the existing socket. The daemon resolves parent IDs.
        // Taking the daemon restart lock here would require a writable data directory.
        if is_daemon_stale(data_dir) {
            eprintln!(
                "warning: {}. {}",
                dingo_core::doctor::OLDER_DAEMON,
                dingo_core::doctor::REPLACE_OLDER_DAEMON
            );
        }
        let mut stream = LocalStream::connect(socket_path(data_dir))
            .map_err(|e| format!("cannot connect to daemon socket: {e}"))?;
        if !wait {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        }
        let mut reader = BufReader::new(
            stream
                .try_clone()
                .map_err(|e| format!("cannot clone daemon socket: {e}"))?,
        );
        let req_id = next_req_id();
        let request = ClientRequest::Start {
            bot_id: None,
            trigger: None,
            project_root: cwd.to_path_buf(),
            prompt: prompt.clone().into(),
            provider,
            watchdog: None,
            no_review,
            auto_merge: false,
            parent_run_id: raw_parent,
            role_name: Some(active_role.clone()),
            isolated_worktree: false,
            model: explicit_model,
            effort: None,
            soul: selected_soul_name.clone(),
            meeting_draft: None,
        };
        send_client_request(&mut stream, &req_id, request)
            .map_err(|e| format!("failed to write dispatch request: {e}"))?;

        let mut target_run_id: Option<String> = None;
        let mut printer: Option<Printer> = None;
        let mut buf = String::new();
        loop {
            buf.clear();
            let n = reader
                .read_line(&mut buf)
                .map_err(|e| format!("{START_UNCONFIRMED}: failed reading daemon response: {e}"))?;
            if n == 0 {
                return Err(format!(
                    "{START_UNCONFIRMED}: daemon closed connection while dispatching run"
                ));
            }
            let Some((rid, msg)) = parse_server_line(&buf) else {
                continue;
            };
            if let Some(rid) = rid {
                if rid != req_id {
                    continue;
                }
            }
            match msg {
                ServerMessage::Started { run_id } => {
                    target_run_id = Some(run_id.clone());
                    if !wait {
                        if json_output {
                            println!(
                                "{}",
                                serde_json::json!({
                                    "type": "dispatched",
                                    "run_id": run_id,
                                    "role": active_role,
                                    "provider": active_provider,
                                })
                            );
                        } else {
                            let display_role = dingo_core::role_display_name(&active_role);
                            println!("Dispatched {display_role} run {run_id}");
                        }
                        return Ok(exit_code(EXIT_OK));
                    }
                }
                ServerMessage::Error { message } => return Err(message),
                ServerMessage::TextAccepted { left } => {
                    if let Some(notice) = private_chat::about_left(Some(left)) {
                        eprintln!("{notice}");
                    }
                }
                ServerMessage::Progress { run_id, progress } => {
                    if target_run_id.is_none() {
                        if let RunProgress::RunStarted { .. } = &progress {
                            target_run_id = Some(run_id.clone());
                            if !wait {
                                if json_output {
                                    println!(
                                        "{}",
                                        serde_json::json!({
                                            "type": "dispatched",
                                            "run_id": run_id,
                                            "role": active_role,
                                            "provider": active_provider,
                                        })
                                    );
                                } else {
                                    let display_role = dingo_core::role_display_name(&active_role);
                                    println!("Dispatched {display_role} run {run_id}");
                                }
                                return Ok(exit_code(EXIT_OK));
                            }
                        }
                    }
                    if target_run_id.as_deref() == Some(run_id.as_str()) {
                        let new = || Printer::new(View::of(data_dir, cwd), json_output);
                        printer.get_or_insert_with(new).print(&run_id, progress);
                    }
                }
                ServerMessage::RunCompleted { run }
                    if target_run_id.as_deref() == Some(run.id.as_str()) =>
                {
                    let store = open_store(data_dir)?;
                    let verifications = store.list_verifications(&run.id).unwrap_or_default();
                    return Ok(finish_dispatch(data_dir, &run, &verifications, json_output));
                }
                _ => {}
            }
        }
    }

    if env::var_os("DINGO_RUN_ID").is_some() && endpoint_exists(socket_path(data_dir)) {
        return Err("Dingo daemon socket unavailable. Use the Dingo spawn_subagent tool or check the session permissions.".into());
    }
    let resolved_parent = match raw_parent {
        Some(prefix) => {
            let store = open_store(data_dir)?;
            let run = store
                .find_run_by_prefix(&prefix)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("parent run '{prefix}' not found"))?;
            Some(run.id)
        }
        None => None,
    };

    let (rev_provider, watchdog_model) = config.resolve_role_with_file(cwd, "watchdog");
    let active_watchdog = if no_review
        || matches!(
            dingo_core::role_id_for_name(&active_role).as_str(),
            "alpha" | "scout"
        ) {
        None
    } else {
        Some(rev_provider)
    };
    let role_instructions = apply_soul_to_instructions(
        load_run_role_instructions(cwd, &active_role),
        selected_soul.as_ref(),
    );
    let permission_policy = load_role_permission_policy(cwd, data_dir, &active_role);
    let options = RunOptions {
        actor: dingo_core::actor::ActorContext::for_parent_run(
            data_dir,
            resolved_parent.as_deref(),
        ),
        project_root: cwd.to_path_buf(),
        data_dir: data_dir.to_path_buf(),
        prompt: accept(data_dir, cwd, prompt)?,
        provider: active_provider,
        watchdog: active_watchdog,
        merge_policy: MergePolicy::ManualApproval,
        isolated_worktree: false,
        max_retries: config.defaults.max_retries,
        max_tool_calls: config.defaults.max_tool_calls,
        verify: config.verify,
        role_instructions,
        watchdog_instructions: load_role_instructions(cwd, "watchdog"),
        parent_run_id: resolved_parent,
        role_name: active_role,
        cancel_flag: None,
        permission_policy,
        approval_handler: None,
    };

    let store = open_store(data_dir)?;
    let routing = dingo_core::config::RoleModelConfig {
        provider: Some(options.provider),
        model: role_model.clone(),
        effort: provider_effort,
    };
    let queued_initial = if let Some(qid) = queued_run_id {
        Some(
            store
                .get_run(&qid)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("queued run '{qid}' not found"))?,
        )
    } else if !wait {
        let initial =
            dingo_core::engine::create_queued_run(&store, &options, Some(routing.clone()), None)
                .map_err(|e| e.to_string())?;
        let mut child = dingo_for(data_dir)?;
        child.args(detached_args);
        child.env("DINGO_QUEUED_RUN_ID", &initial.id);
        child
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            child.process_group(0);
        }
        child.spawn().map_err(|e| {
            let err = format!("{RUN_FAILED_AT_START}: {e}");
            let _ = store.transition_run_status(&initial.id, RunStatus::Failed, None, Some(&err));
            err
        })?;
        if json_output {
            println!(
                "{}",
                serde_json::json!({
                    "type": "dispatched",
                    "run_id": initial.id,
                    "role": options.role_name,
                    "provider": options.provider,
                })
            );
        } else {
            let display_role = dingo_core::role_display_name(&options.role_name);
            println!("Dispatched {display_role} run {}", initial.id);
        }
        return Ok(exit_code(EXIT_OK));
    } else {
        None
    };
    let provider_adapter =
        adapter_for_with_model_effort(options.provider, role_model.as_deref(), provider_effort);
    let watchdog_adapter = options
        .watchdog
        .map(|k| adapter_for_with_model_effort(k, watchdog_model.as_deref(), watchdog_effort));
    let mut printer = Printer::new(View::of(data_dir, cwd), json_output);
    let mut current_run_id: Option<String> = None;
    let mut on_progress = |progress: RunProgress| {
        if let RunProgress::RunStarted { run_id, .. } = &progress {
            current_run_id = Some(run_id.clone());
        }
        printer.print(current_run_id.as_deref().unwrap_or_default(), progress);
    };
    let record = if let Some(initial) = queued_initial {
        dingo_core::engine::execute_queued_run_with_routing(
            &store,
            provider_adapter.as_ref(),
            watchdog_adapter.as_deref(),
            &options,
            initial,
            &mut on_progress,
        )
    } else {
        dingo_core::engine::execute_run_with_routing(
            &store,
            provider_adapter.as_ref(),
            watchdog_adapter.as_deref(),
            &options,
            Some(routing),
            &mut on_progress,
        )
    }
    .map_err(|e| e.to_string())?;

    let verifications = store.list_verifications(&record.id).unwrap_or_default();
    Ok(finish_dispatch(
        data_dir,
        &record,
        &verifications,
        json_output,
    ))
}

fn finish_dispatch(
    data_dir: &Path,
    run: &RunRecord,
    verifications: &[VerificationResult],
    json_output: bool,
) -> ExitCode {
    let results = last_results(data_dir, run);
    let code = code_with_results(run_exit_code(run, verifications), &results);
    if json_output {
        println!("{}", run_result_json(run, verifications, &results, code));
    } else {
        println!("Run {} finished ({})", run.id, run.status.as_str());
        print_results(&results);
    }
    exit_code(code)
}

fn handle_skills(
    cwd: &Path,
    command: Option<SkillsCommand>,
    json_output: bool,
) -> Result<ExitCode, String> {
    match command {
        Some(SkillsCommand::Cost {
            max_desc_chars,
            budget,
            json,
        }) => handle_skills_cost(cwd, max_desc_chars, budget, json_output || json),
        None => handle_skills_list(cwd, json_output),
    }
}

fn handle_learn(cwd: &Path, data_dir: &Path, action: LearnAction) -> Result<ExitCode, String> {
    match action {
        LearnAction::Idle {
            force,
            dry_run,
            json,
        } => handle_learn_idle(cwd, data_dir, force, dry_run, json),
    }
}

fn handle_learn_idle(
    cwd: &Path,
    data_dir: &Path,
    force: bool,
    dry_run: bool,
    json_output: bool,
) -> Result<ExitCode, String> {
    let config = ProjectConfig::load_from_dir(cwd)
        .map_err(|e| e.to_string())?
        .unwrap_or_default();
    if !config.skills.idle_learn && !force {
        if json_output {
            println!(
                "{}",
                serde_json::json!({
                    "enabled": false,
                    "reason": "idle_learn is disabled in [skills]",
                    "scanned_runs": 0,
                    "scanned_run_ids": [],
                    "new_candidates": [],
                    "merged_candidates": 0,
                    "skipped": 0,
                    "dry_run": dry_run,
                })
            );
        } else {
            println!("Idle learning is disabled ([skills].idle_learn = false). Pass --force to run once.");
        }
        return Ok(exit_code(EXIT_OK));
    }

    let store = open_store(data_dir)?;
    let idle_after_hours = if force {
        Some(0)
    } else {
        Some(config.skills.idle_after_hours)
    };
    let result = run_idle_explore_with_options(
        &store,
        data_dir,
        cwd,
        None,
        now_ms(),
        dry_run,
        idle_after_hours,
        Some(config.skills.idle_explore_limit),
    )?;

    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&result).map_err(|e| e.to_string())?
        );
    } else if dry_run {
        println!(
            "Dry run: {} idle run(s) would be scanned ({} new candidates written).",
            result.scanned_runs,
            result.scanned_run_ids.len()
        );
        for run_id in &result.scanned_run_ids {
            println!("  - {run_id}");
        }
        if let Some(prompt) = &result.prompt {
            println!(
                "
Learner prompt:
{prompt}"
            );
        }
    } else {
        println!(
            "Idle explore scanned {} run(s): {} new candidate(s), {} merged, {} skipped.",
            result.scanned_runs,
            result.new_candidates.len(),
            result.merged_candidates,
            result.skipped
        );
        for candidate in &result.new_candidates {
            println!(
                "  + {} ({}) — {} [confidence {:.2}]",
                candidate.slug,
                candidate.title,
                candidate.one_line_description,
                candidate.confidence
            );
        }
    }
    Ok(exit_code(EXIT_OK))
}

fn handle_skills_cost(
    cwd: &Path,
    max_desc_chars: usize,
    budget: usize,
    json_output: bool,
) -> Result<ExitCode, String> {
    let inputs: Vec<SkillBudgetInput> = discover_skills(cwd)
        .into_iter()
        .map(|skill| SkillBudgetInput {
            name: skill.name,
            description: skill.description,
        })
        .collect();
    let report = apply_skill_budget(&inputs, max_desc_chars, budget);
    let total_skills = report.full_entries.len() + report.downgraded_count;

    if json_output {
        println!(
            "{}",
            serde_json::json!({
                "total_skills": total_skills,
                "full_entries": report.full_entries.len(),
                "name_only_entries": report.name_only_entries.len(),
                "downgraded_count": report.downgraded_count,
                "downgraded": report.name_only_entries,
                "max_desc_chars": max_desc_chars,
                "budget": budget,
                "total_chars": report.total_chars,
                "estimated_tokens": report.estimated_tokens,
            })
        );
        return Ok(exit_code(EXIT_OK));
    }

    let mut out = String::new();
    out.push_str(&format!("{:<20} VALUE\n", "METRIC"));
    out.push_str(&format!("{:<20} {total_skills}\n", "total skills"));
    out.push_str(&format!(
        "{:<20} {}\n",
        "full entries",
        report.full_entries.len()
    ));
    out.push_str(&format!(
        "{:<20} {}\n",
        "name-only entries",
        report.name_only_entries.len()
    ));
    out.push_str(&format!(
        "{:<20} {}/{budget}\n",
        "total chars", report.total_chars
    ));
    out.push_str(&format!(
        "{:<20} {}\n",
        "estimated tokens", report.estimated_tokens
    ));
    out.push_str(&format!(
        "{:<20} {}\n",
        "downgraded",
        if report.name_only_entries.is_empty() {
            "none".to_owned()
        } else {
            report.name_only_entries.join(", ")
        }
    ));
    print!("{out}");
    Ok(exit_code(EXIT_OK))
}

fn handle_skills_list(cwd: &Path, json_output: bool) -> Result<ExitCode, String> {
    let skills = discover_skills(cwd);
    if json_output {
        let items: Vec<_> = skills
            .iter()
            .map(|skill| {
                serde_json::json!({
                    "name": skill.name,
                    "path": skill.path.display().to_string(),
                    "description": skill.description,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::json!({"count": items.len(), "skills": items})
        );
        return Ok(exit_code(EXIT_OK));
    }
    if skills.is_empty() {
        println!("No skills discovered.");
        return Ok(exit_code(EXIT_OK));
    }

    println!("{:<28} {:<44} DESCRIPTION", "NAME", "PATH");
    for skill in skills {
        println!(
            "{:<28} {:<44} {}",
            skill.name,
            skill.path.display(),
            truncate_single_line(&skill.description, 60)
        );
    }
    Ok(exit_code(EXIT_OK))
}

fn handle_steer(
    data_dir: &Path,
    run_id: &str,
    message: &str,
    wake_on_restart: bool,
    json_output: bool,
) -> Result<ExitCode, String> {
    let id = format!("{}{}", dingo_core::inbox::FROM_USER, new_uuid_v4());
    let text = UserText::from(message);
    let (queued, left) = enqueue_from_user(data_dir, run_id, &id, &text, wake_on_restart, now_ms())
        .map_err(|e| format!("cannot enqueue steer for run '{run_id}': {e}"))?;
    if let Some(notice) = private_chat::about_left(left) {
        eprintln!("{notice}");
    }

    if json_output {
        let pretty = serde_json::to_string_pretty(&queued).map_err(|e| e.to_string())?;
        println!("{pretty}");
    } else {
        println!(
            "steer enqueued: run={} id={} seq={} wake_on_restart={}",
            queued.run_id, queued.id, queued.enqueued_seq, queued.wake_on_restart
        );
    }
    Ok(exit_code(EXIT_OK))
}

fn handle_compact(data_dir: &Path, run_id: &str, json_output: bool) -> Result<ExitCode, String> {
    let store = open_store(data_dir)?;
    let summary = compact_run(&store, run_id).map_err(|e| e.to_string())?;
    let run = store
        .find_run_by_prefix(run_id)
        .map_err(|e| e.to_string())?;
    let summary = match run {
        Some(run) => {
            let view = View::of(data_dir, &run.project_root);
            view.text(&summary).on_screen()
        }
        None => summary,
    };
    if json_output {
        println!(
            "{}",
            serde_json::json!({"run_id": run_id, "summary": summary})
        );
    } else {
        println!("{summary}");
    }
    Ok(exit_code(EXIT_OK))
}

fn handle_mcp(
    cwd: &Path,
    data_dir: &Path,
    server: Option<&str>,
    json_output: bool,
) -> Result<ExitCode, String> {
    let servers = discover_mcp_servers(cwd);
    let Some(name) = server.map(str::trim).filter(|s| !s.is_empty()) else {
        if json_output {
            let items: Vec<_> = servers
                .iter()
                .map(|(name, cfg)| {
                    serde_json::json!({
                        "name": name,
                        "command": cfg.command,
                        "args": cfg.args,
                    })
                })
                .collect();
            println!(
                "{}",
                serde_json::json!({"count": items.len(), "servers": items})
            );
            return Ok(exit_code(EXIT_OK));
        }
        if servers.is_empty() {
            println!("No MCP servers configured (.mcp.json or .dingo/mcp.json).");
            return Ok(exit_code(EXIT_OK));
        }
        println!("{:<24} {:<24} ARGS", "SERVER", "COMMAND");
        for (name, cfg) in servers {
            println!("{:<24} {:<24} {}", name, cfg.command, cfg.args.join(" "));
        }
        return Ok(exit_code(EXIT_OK));
    };

    let cfg = servers
        .get(name)
        .ok_or_else(|| format!("MCP server '{name}' not found in .mcp.json / .dingo/mcp.json"))?;
    let options = McpConnectOptions {
        data_dir: Some(data_dir.to_path_buf()),
        ..Default::default()
    };
    let mut client =
        McpClient::connect_with_options(cfg, cwd, options).map_err(|e| e.to_string())?;
    let tools = client.list_tools().map_err(|e| e.to_string())?;
    if json_output {
        let items: Vec<_> = tools
            .iter()
            .map(|tool| {
                serde_json::json!({
                    "name": tool.name,
                    "description": tool.description,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::json!({"server": name, "count": items.len(), "tools": items})
        );
        return Ok(exit_code(EXIT_OK));
    }
    if tools.is_empty() {
        println!("MCP server '{name}' exposes no tools.");
        return Ok(exit_code(EXIT_OK));
    }

    println!("{:<32} DESCRIPTION", "TOOL");
    for tool in tools {
        let desc = tool.description.as_deref().unwrap_or("-");
        println!("{:<32} {}", tool.name, truncate_single_line(desc, 72));
    }
    Ok(exit_code(EXIT_OK))
}

fn truncate_single_line(input: &str, max_chars: usize) -> String {
    let single = input.split_whitespace().collect::<Vec<_>>().join(" ");
    let count = single.chars().count();
    if count <= max_chars {
        single
    } else {
        let mut truncated: String = single.chars().take(max_chars.saturating_sub(3)).collect();
        truncated.push_str("...");
        truncated
    }
}

fn resolve_prompt_input(prompt_arg: Option<String>) -> Result<String, String> {
    if let Some(p) = prompt_arg {
        let trimmed = p.trim();
        if !trimmed.is_empty() {
            return Ok(p);
        }
    }
    if !io::stdin().is_terminal() {
        let mut stdin_buf = String::new();
        io::stdin()
            .read_to_string(&mut stdin_buf)
            .map_err(|e| format!("failed reading prompt from stdin: {e}"))?;
        let trimmed = stdin_buf.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_owned());
        }
    }
    Err("prompt is required (pass <PROMPT> or pipe input via stdin)".to_owned())
}

fn handle_roles(
    cwd: &Path,
    command: Option<RolesCommand>,
    json_output: bool,
) -> Result<ExitCode, String> {
    match command {
        None => handle_roles_list(cwd, json_output),
        Some(RolesCommand::Create(mut args)) => {
            args.json = args.json || json_output;
            handle_role_create(cwd, args)
        }
        Some(RolesCommand::Edit(mut args)) => {
            args.json = args.json || json_output;
            handle_role_edit(cwd, args)
        }
        Some(RolesCommand::Delete { name, global, json }) => {
            handle_role_delete(cwd, &name, global, json_output || json)
        }
    }
}

fn handle_roles_list(cwd: &Path, json_output: bool) -> Result<ExitCode, String> {
    let roles = discover_roles(cwd);
    if json_output {
        let items: Vec<_> = roles
            .iter()
            .map(|role| {
                serde_json::json!({
                    "name": role.name,
                    "provider": role.provider,
                    "model": role.model,
                    "path": role.path.display().to_string(),
                    "description": role.description,
                    "skills": role.skills,
                    "default_soul": role.default_soul,
                    "permission": role.permission,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::json!({
                "builtin": BUILTIN_ROLE_NAMES,
                "custom": items,
            })
        );
        return Ok(exit_code(EXIT_OK));
    }

    println!(
        "Built-in roles: {}",
        BUILTIN_ROLE_NAMES
            .iter()
            .map(|name| dingo_core::role_display_name(name))
            .collect::<Vec<_>>()
            .join(", ")
    );
    if roles.is_empty() {
        println!("No custom role markdown files found (.dingo/roles/*.md or ~/.dingo/roles/*.md).");
        return Ok(exit_code(EXIT_OK));
    }

    println!(
        "\n{:<20} {:<14} {:<40} DESCRIPTION",
        "ROLE", "BACKEND", "PATH"
    );
    for role in roles {
        let provider_label = role
            .provider
            .map(|w| w.to_string())
            .unwrap_or_else(|| "-".to_owned());
        println!(
            "{:<20} {:<14} {:<40} {}",
            dingo_core::role_display_name(&role.name),
            provider_label,
            role.path.display(),
            truncate_single_line(&role.description, 48)
        );
    }
    Ok(exit_code(EXIT_OK))
}

fn role_target_path(cwd: &Path, global: bool, valid_name: &str) -> PathBuf {
    if global {
        crate::home_dir()
            .unwrap_or_default()
            .join(".dingo")
            .join("roles")
            .join(format!("{valid_name}.md"))
    } else {
        cwd.join(".dingo")
            .join("roles")
            .join(format!("{valid_name}.md"))
    }
}

fn role_output_json(status: &str, def: &RoleDefinition, path: &Path) -> serde_json::Value {
    serde_json::json!({
        "status": status,
        "name": def.name,
        "path": path.display().to_string(),
        "description": def.description,
        "provider": def.provider,
        "model": def.model,
        "skills": def.skills,
        "default_soul": def.default_soul,
        "permission": def.permission,
        "instructions": def.instructions,
    })
}

fn handle_role_create(cwd: &Path, args: RoleMutationArgs) -> Result<ExitCode, String> {
    let valid_name = validate_role_name(&args.name).map_err(|e| e.to_string())?;
    let target = role_target_path(cwd, args.global, &valid_name);
    if target.exists() && !args.force {
        return Err(format!(
            "role '{valid_name}' already exists at {}; use `dingo roles edit {valid_name}` or --force",
            target.display()
        ));
    }
    let def = RoleDefinition {
        name: valid_name.clone(),
        description: args
            .description
            .filter(|d| !d.trim().is_empty())
            .unwrap_or_else(|| format!("Custom {valid_name} role")),
        instructions: args
            .instructions
            .filter(|i| !i.trim().is_empty())
            .unwrap_or_else(|| format!("Act as the {valid_name} role.")),
        provider: args.provider,
        model: args.model,
        skills: args.skills,
        default_soul: args.soul,
        permission: args.permission,
    };
    let path = write_role_definition(cwd, args.global, &def).map_err(|e| e.to_string())?;
    if args.json {
        println!("{}", role_output_json("created", &def, &path));
    } else {
        println!("Created role '{valid_name}' at {}", path.display());
    }
    Ok(exit_code(EXIT_OK))
}

fn handle_role_edit(cwd: &Path, args: RoleMutationArgs) -> Result<ExitCode, String> {
    let valid_name = validate_role_name(&args.name).map_err(|e| e.to_string())?;
    let mut def = RoleDefinition::load(cwd, &valid_name)
        .ok_or_else(|| format!("role '{valid_name}' not found"))?;
    if let Some(description) = args.description {
        def.description = description;
    }
    if let Some(instructions) = args.instructions {
        def.instructions = instructions;
    }
    if args.provider.is_some() {
        def.provider = args.provider;
    }
    if let Some(model) = args.model {
        def.model = Some(model)
            .map(|m| m.trim().to_owned())
            .filter(|m| !m.is_empty());
    }
    if !args.skills.is_empty() {
        def.skills = args.skills;
    }
    if let Some(soul) = args.soul {
        def.default_soul = Some(soul)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_lowercase());
    }
    if let Some(permission) = args.permission {
        def.permission = Some(permission);
    }
    let path = write_role_definition(cwd, args.global, &def).map_err(|e| e.to_string())?;
    if args.json {
        println!("{}", role_output_json("updated", &def, &path));
    } else {
        println!("Updated role '{valid_name}' at {}", path.display());
    }
    Ok(exit_code(EXIT_OK))
}

fn handle_role_delete(
    cwd: &Path,
    name: &str,
    global: bool,
    json_output: bool,
) -> Result<ExitCode, String> {
    let valid = validate_role_name(name).map_err(|e| e.to_string())?;
    let path = delete_role(cwd, global, &valid).map_err(|e| e.to_string())?;
    if json_output {
        println!(
            "{}",
            serde_json::json!({
                "status": "deleted",
                "name": valid,
                "path": path.display().to_string(),
            })
        );
    } else {
        println!("Deleted role '{valid}' ({})", path.display());
    }
    Ok(exit_code(EXIT_OK))
}

fn handle_souls(
    cwd: &Path,
    command: Option<SoulsCommand>,
    json_output: bool,
) -> Result<ExitCode, String> {
    match command {
        None => handle_souls_list(cwd, json_output),
        Some(SoulsCommand::Create {
            name,
            label,
            tagline,
            triggers,
            effort,
            risk,
            instructions,
            global,
            force,
            json,
        }) => {
            let normalized_name = name.trim().to_ascii_lowercase();
            if validate_role_name(&normalized_name).is_err() {
                return Err(format!(
                    "invalid soul name '{name}': use ASCII letters, digits, '-' or '_'"
                ));
            }
            let target = if global {
                crate::home_dir()
                    .unwrap_or_default()
                    .join(".dingo")
                    .join("souls")
                    .join(format!("{normalized_name}.md"))
            } else {
                cwd.join(".dingo")
                    .join("souls")
                    .join(format!("{normalized_name}.md"))
            };
            if target.exists() && !force {
                return Err(format!(
                    "soul '{normalized_name}' already exists at {}; pass --force to overwrite",
                    target.display()
                ));
            }
            let parsed_risk = risk.as_deref().unwrap_or("balanced").parse::<SoulRisk>()?;
            let normalized_effort = match effort
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                Some(value) => Some(value.parse::<EffortLevel>()?.to_string()),
                None => None,
            };
            let draft = SoulDraft {
                name: normalized_name.clone(),
                label,
                tagline: tagline.unwrap_or_default(),
                triggers,
                effort: normalized_effort,
                risk: parsed_risk,
                instructions: instructions.unwrap_or_default(),
            };
            let path = create_soul(cwd, global, &draft).map_err(|e| e.to_string())?;
            if json || json_output {
                println!(
                    "{}",
                    serde_json::json!({
                        "status": "created",
                        "name": normalized_name,
                        "path": path.display().to_string(),
                        "label": draft.label.unwrap_or_else(|| normalized_name.clone()),
                        "tagline": draft.tagline,
                        "triggers": draft.triggers,
                        "effort": draft.effort,
                        "risk": draft.risk,
                    })
                );
            } else {
                println!("Created soul '{normalized_name}' at {}", path.display());
            }
            Ok(exit_code(EXIT_OK))
        }
    }
}

fn handle_souls_list(cwd: &Path, json_output: bool) -> Result<ExitCode, String> {
    let souls = discover_souls(cwd);
    if json_output {
        println!(
            "{}",
            serde_json::json!({
                "count": souls.len(),
                "souls": souls,
            })
        );
        return Ok(exit_code(EXIT_OK));
    }
    println!("{:<16} {:<10} {:<14} TAGLINE", "SOUL", "SOURCE", "RISK");
    for soul in souls {
        println!(
            "{:<16} {:<10} {:<14} {}",
            soul.name,
            soul.source,
            soul.risk.as_str(),
            truncate_single_line(&soul.tagline, 60)
        );
    }
    Ok(exit_code(EXIT_OK))
}

fn stored_event_body(event: &AgentEvent) -> String {
    match event {
        AgentEvent::Started { cli, model, .. } => {
            format!(
                "started cli={} model={}",
                cli,
                model.as_deref().unwrap_or("-")
            )
        }
        AgentEvent::TextDelta { text } => text.trim_end().to_owned(),
        AgentEvent::ToolCall { name, .. } => format!("tool_call: {name}"),
        AgentEvent::ToolResult {
            name,
            is_error,
            output,
        } => format!(
            "tool_result: {name} (error={is_error}) {}",
            truncate_single_line(output, 100)
        ),
        AgentEvent::Completed { summary } => format!(
            "completed: {}",
            summary.as_deref().unwrap_or("(no summary)")
        ),
        AgentEvent::Failed { message } => format!("error: {message}"),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn print_stored_event(event: &StoredEvent, json_output: bool) -> Result<(), String> {
    // Agents may run `dingo logs`, and reasoning must not reach another model.
    if matches!(event.event, AgentEvent::Thinking { .. }) {
        return Ok(());
    }
    if json_output {
        println!("{}", stored_event_json(&event.role, event));
    } else {
        println!(
            "[{:>3}] [{}] {}",
            event.seq,
            dingo_core::role_display_name(&event.role),
            stored_event_body(&event.event)
        );
    }
    Ok(())
}

fn is_follow_terminal(status: RunStatus) -> bool {
    matches!(
        status,
        RunStatus::Completed | RunStatus::ReadyForMerge | RunStatus::Failed | RunStatus::Cancelled
    )
}

/// The events of a run after `after`, with the real names of a private session.
fn shown_events(
    store: &SqliteStore,
    data_dir: &Path,
    run: &RunRecord,
    after: i64,
    is_working: bool,
) -> Result<Vec<StoredEvent>, String> {
    let view = View::of(data_dir, &run.project_root);
    if !view.is_private() {
        let events = store.list_events_after(&run.id, after);
        return events.map_err(|e| e.to_string());
    }
    let all = store.list_events(&run.id).map_err(|e| e.to_string())?;
    let shown = view.events(all, is_working, |event| event.seq > after);
    Ok(shown.into_iter().map(|event| event.on_screen()).collect())
}

/// Runs for the eyes of the user, with the real names of a private session.
fn shown_runs(data_dir: &Path, runs: Vec<RunRecord>) -> Vec<RunRecord> {
    let shown = |run: RunRecord| View::of(data_dir, &run.project_root).all(run).on_screen();
    runs.into_iter().map(shown).collect()
}

fn shown_prompt(data_dir: &Path, run: &RunRecord) -> String {
    let view = View::of(data_dir, &run.project_root);
    view.text(&run.prompt).on_screen()
}

fn handle_logs(
    data_dir: &Path,
    run_id: &str,
    json_output: bool,
    follow: bool,
) -> Result<ExitCode, String> {
    let store = open_store(data_dir)?;
    let run = store
        .find_run_by_prefix(run_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("run '{run_id}' not found"))?;
    let is_working = follow && !is_follow_terminal(run.status);
    let events = shown_events(&store, data_dir, &run, -1, is_working)?;
    if events.is_empty() && !json_output && !follow {
        println!("No events recorded for run {}.", run.id);
        return Ok(exit_code(EXIT_OK));
    }

    let mut last_seq = -1i64;
    for ev in &events {
        last_seq = last_seq.max(ev.seq);
        print_stored_event(ev, json_output)?;
    }

    if follow {
        loop {
            thread::sleep(Duration::from_millis(150));
            let current = store.get_run(&run.id).map_err(|e| e.to_string())?;
            // The end of the last answer waits until the run is over.
            let is_over = current.map_or(true, |run| is_follow_terminal(run.status));
            for ev in &shown_events(&store, data_dir, &run, last_seq, !is_over)? {
                last_seq = last_seq.max(ev.seq);
                print_stored_event(ev, json_output)?;
            }
            if is_over {
                break;
            }
        }
    }
    Ok(exit_code(EXIT_OK))
}

fn handle_search(
    data_dir: &Path,
    query: &str,
    limit: usize,
    json_output: bool,
) -> Result<ExitCode, String> {
    let store = open_store(data_dir)?;
    let runs = store.search_runs(query, limit).map_err(|e| e.to_string())?;
    let runs = shown_runs(data_dir, runs);
    if json_output {
        let items: Vec<_> = runs
            .iter()
            .map(serde_json::to_value)
            .collect::<Result<_, _>>()
            .map_err(|e| e.to_string())?;
        println!(
            "{}",
            serde_json::json!({"query": query, "count": items.len(), "runs": items})
        );
        return Ok(exit_code(EXIT_OK));
    }
    if runs.is_empty() {
        println!("No runs matched '{query}'.");
        return Ok(exit_code(EXIT_OK));
    }

    println!(
        "{:<10} {:<14} {:<15} {:<14} {:<13} PROMPT",
        "ID", "NAME", "STATUS", "ROLE", "BACKEND"
    );
    for run in runs {
        println!(
            "{:<10} {:<14} {:<15} {:<14} {:<13} {}",
            &run.id[..run.id.len().min(8)],
            truncate_single_line(&run.display_name(), 14),
            run.status.as_str(),
            truncate_single_line(&dingo_core::role_display_name(&run.role_name), 14),
            run.provider,
            truncate_single_line(&run.prompt, 56),
        );
    }
    Ok(exit_code(EXIT_OK))
}

fn handle_fork(
    data_dir: &Path,
    run_id: &str,
    prompt: Option<String>,
    json_output: bool,
) -> Result<ExitCode, String> {
    if prompt.is_none() && is_daemon_running(data_dir) {
        ensure_current_daemon(data_dir)?;
        let mut stream = LocalStream::connect(socket_path(data_dir))
            .map_err(|e| format!("cannot connect to Dingo daemon: {e}"))?;
        let req_id = next_req_id();
        send_client_request(
            &mut stream,
            &req_id,
            ClientRequest::Fork {
                run_id: run_id.to_owned(),
            },
        )
        .map_err(|e| format!("write error: {e}"))?;

        let reader = BufReader::new(stream);
        for line_res in reader.lines() {
            let line = line_res.map_err(|e| format!("read error: {e}"))?;
            let Some((rid, msg)) = parse_server_line(&line) else {
                continue;
            };
            if let Some(rid) = rid {
                if rid != req_id {
                    continue;
                }
            }
            match msg {
                ServerMessage::Forked {
                    source_run_id,
                    new_run,
                } => {
                    if json_output {
                        println!(
                            "{}",
                            serde_json::json!({
                                "source_run_id": source_run_id,
                                "new_run_id": new_run.id,
                            })
                        );
                    } else {
                        println!(
                            "Forked {} -> {}",
                            &source_run_id[..source_run_id.len().min(8)],
                            new_run.id
                        );
                    }
                    return Ok(exit_code(EXIT_OK));
                }
                ServerMessage::Error { message } => return Err(message),
                _ => {}
            }
        }
    }

    let store = open_store(data_dir)?;
    let forked = store
        .fork_run(run_id, prompt.as_deref())
        .map_err(|e| e.to_string())?;
    if json_output {
        println!(
            "{}",
            serde_json::json!({"source_run_id": run_id, "new_run_id": forked.id})
        );
    } else {
        println!("Forked run -> {}", forked.id);
    }
    Ok(exit_code(EXIT_OK))
}

/// One finished run's worktree considered by `dingo gc`.
struct SweepItem {
    run_id: String,
    project_root: std::path::PathBuf,
    worktree_path: std::path::PathBuf,
    branch_name: String,
    base_branch: Option<String>,
    /// `None` = removable; `Some(reason)` = kept because removing would lose work.
    blocked: Option<String>,
}

/// Plans which finished runs' isolated worktrees and `dingo/*` branches `gc` may delete.
///
/// Active runs and shared worktrees are skipped; dirty or unmerged ones are returned as
/// blocked so the user can see why they were kept. Nothing is modified here.
fn plan_worktree_sweep(
    store: &SqliteStore,
    runs: &[RunRecord],
) -> Result<Vec<SweepItem>, StoreError> {
    use dingo_core::workspace::{sweep_decision, SweepDecision};
    let mut items = Vec::new();
    for run in runs {
        if run.status.is_unfinished() {
            continue;
        }
        let (Some(wt), Some(branch)) = (run.worktree_path.as_ref(), run.branch_name.as_ref())
        else {
            continue;
        };
        if let Some(active) = store.active_run_in_worktree(&run.id, wt)? {
            items.push(SweepItem {
                run_id: run.id.clone(),
                project_root: run.project_root.clone(),
                worktree_path: wt.clone(),
                branch_name: branch.clone(),
                base_branch: run.base_branch.clone(),
                blocked: Some(format!("run '{active}' is still working in it")),
            });
            continue;
        }
        let is_shared = store.is_worktree_shared(&run.id, wt)?;
        let base = run.base_branch.as_deref();
        match sweep_decision(&run.project_root, Some(wt), Some(branch), base, is_shared) {
            SweepDecision::Nothing => {}
            SweepDecision::Removable => items.push(SweepItem {
                run_id: run.id.clone(),
                project_root: run.project_root.clone(),
                worktree_path: wt.clone(),
                branch_name: branch.clone(),
                base_branch: run.base_branch.clone(),
                blocked: None,
            }),
            SweepDecision::Blocked(reason) => items.push(SweepItem {
                run_id: run.id.clone(),
                project_root: run.project_root.clone(),
                worktree_path: wt.clone(),
                branch_name: branch.clone(),
                base_branch: run.base_branch.clone(),
                blocked: Some(reason),
            }),
        }
    }
    Ok(items)
}

/// Deletes every removable item (re-checked with `force = false`) and clears the stored
/// worktree reference. Returns the number of worktrees removed.
fn apply_worktree_sweep(store: &SqliteStore, items: &[SweepItem]) -> usize {
    let mut removed = 0usize;
    for item in items.iter().filter(|i| i.blocked.is_none()) {
        let (branch, base) = (Some(item.branch_name.as_str()), item.base_branch.as_deref());
        let stacked = Stacked::on(store, &item.project_root, branch, base);
        match dingo_core::workspace::cleanup_unshared_worktree_checked(
            &item.project_root,
            Some(&item.worktree_path),
            branch,
            base,
            false,
            false,
        ) {
            Ok(_) => {
                let _ = stacked.forget(store, &item.run_id);
                removed += 1;
            }
            Err(err) => eprintln!("gc: kept {}: {err}", item.branch_name),
        }
    }
    removed
}

fn sweep_json(items: &[SweepItem]) -> Vec<serde_json::Value> {
    items
        .iter()
        .map(|i| {
            serde_json::json!({
                "run_id": i.run_id,
                "branch": i.branch_name,
                "path": i.worktree_path,
                "action": if i.blocked.is_some() { "kept" } else { "remove" },
                "reason": i.blocked,
            })
        })
        .collect()
}

/// Splits old finished runs into records `gc` may delete and ones it must keep.
///
/// A run whose sweep item is blocked still owns unmerged or dirty work. Deleting its record
/// would orphan that worktree and its `dingo/*` branch — no later `gc` could find them — so the
/// record stays until the user merges or force-deletes the work.
fn partition_gc_candidates<'a>(
    runs: &'a [RunRecord],
    sweep: &[SweepItem],
    keep: usize,
) -> (Vec<&'a RunRecord>, Vec<&'a RunRecord>) {
    let mut deletable = Vec::new();
    let mut kept = Vec::new();
    for run in runs.iter().skip(keep) {
        if !matches!(
            run.status,
            RunStatus::Completed
                | RunStatus::Failed
                | RunStatus::Cancelled
                | RunStatus::ReadyForMerge
        ) {
            continue;
        }
        let blocked = sweep
            .iter()
            .any(|item| item.run_id == run.id && item.blocked.is_some());
        if blocked {
            kept.push(run);
        } else {
            deletable.push(run);
        }
    }
    (deletable, kept)
}

fn handle_gc(
    data_dir: &Path,
    keep: usize,
    yes: bool,
    json_output: bool,
) -> Result<ExitCode, String> {
    let store = open_store(data_dir)?;
    let runs = store.list_runs(10_000).map_err(|e| e.to_string())?;
    let sweep = plan_worktree_sweep(&store, &runs).map_err(|e| e.to_string())?;
    let (candidates, kept_unmerged) = partition_gc_candidates(&runs, &sweep, keep);
    let removable = sweep.iter().filter(|i| i.blocked.is_none()).count();
    let list_stale_drafts = || {
        attach::stale_draft_attachments(data_dir, attach::DRAFT_ATTACHMENT_MAX_AGE, |id| {
            dingo_core::draft_parts::is_draft(&store, id)
        })
    };
    let stale_drafts = list_stale_drafts();

    if json_output {
        let ids: Vec<&str> = candidates.iter().map(|r| r.id.as_str()).collect();
        let kept_ids: Vec<&str> = kept_unmerged.iter().map(|r| r.id.as_str()).collect();
        if !yes {
            println!(
                "{}",
                serde_json::json!({
                    "keep": keep,
                    "would_delete": ids.len(),
                    "deleted": 0,
                    "dry_run": true,
                    "run_ids": ids,
                    "kept_unmerged": kept_ids,
                    "worktrees": sweep_json(&sweep),
                    "worktrees_removed": 0,
                    "draft_images": stale_drafts.len(),
                    "draft_images_removed": 0,
                })
            );
            return Ok(exit_code(EXIT_OK));
        }
        let worktrees_removed = apply_worktree_sweep(&store, &sweep);
        let drafts_removed = attach::remove_draft_files(&list_stale_drafts());
        let mut deleted = 0usize;
        for r in &candidates {
            if let Err(why) = private_chat::delete_copy_of(&store, data_dir, r) {
                eprintln!("{}: {why}", r.id);
                continue;
            }
            store.delete_run(&r.id).map_err(|e| e.to_string())?;
            let _ = attach::remove_run_attachments(data_dir, &r.id);
            deleted += 1;
        }
        println!(
            "{}",
            serde_json::json!({
                "keep": keep,
                "would_delete": ids.len(),
                "deleted": deleted,
                "dry_run": false,
                "run_ids": ids,
                "kept_unmerged": kept_ids,
                "worktrees": sweep_json(&sweep),
                "worktrees_removed": worktrees_removed,
                "draft_images": stale_drafts.len(),
                "draft_images_removed": drafts_removed,
            })
        );
        return Ok(exit_code(EXIT_OK));
    }

    for item in sweep.iter().filter(|i| i.blocked.is_some()) {
        println!(
            "Keeping {} ({}): {}",
            item.branch_name,
            &item.run_id[..item.run_id.len().min(8)],
            item.blocked.as_deref().unwrap_or_default()
        );
    }
    for run in &kept_unmerged {
        let short = &run.id[..run.id.len().min(8)];
        println!(
            "Keeping run {short} ({}): its worktree is in use or holds unmerged or dirty work; merge it or run `dingo delete {short} --force`.",
            run.status.as_str()
        );
    }

    if candidates.is_empty() && removable == 0 && stale_drafts.is_empty() {
        if kept_unmerged.is_empty() {
            println!("No old finished runs or merged worktrees to prune (keeping newest {keep}).");
        } else {
            println!(
                "Nothing to prune; {} run(s) kept because their worktrees are in use or hold unmerged or dirty work.",
                kept_unmerged.len()
            );
        }
        return Ok(exit_code(EXIT_OK));
    }

    if !yes {
        if !candidates.is_empty() {
            println!(
                "About to delete {} run(s) older than the newest {keep}:",
                candidates.len()
            );
            for r in candidates.iter().take(10) {
                println!(
                    "  {} ({}, {})",
                    &r.id[..r.id.len().min(8)],
                    r.status.as_str(),
                    truncate_single_line(&shown_prompt(data_dir, r), 50)
                );
            }
        }
        if removable > 0 {
            println!("About to remove {removable} merged, clean worktree(s)/branch(es):");
            for item in sweep.iter().filter(|i| i.blocked.is_none()).take(10) {
                println!("  {}", item.branch_name);
            }
        }
        if !stale_drafts.is_empty() {
            println!(
                "About to delete {} unsent file(s) older than 7 days.",
                stale_drafts.len()
            );
        }
        print!(
            "Delete {} run(s), {removable} worktree(s) and {} unsent file(s)? [y/N]: ",
            candidates.len(),
            stale_drafts.len()
        );
        io::stdout().flush().map_err(|e| e.to_string())?;
        let mut answer = String::new();
        io::stdin()
            .read_line(&mut answer)
            .map_err(|e| e.to_string())?;
        if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            println!("Aborted.");
            return Ok(exit_code(EXIT_CANCELLED));
        }
    }

    let worktrees_removed = apply_worktree_sweep(&store, &sweep);
    let drafts_removed = attach::remove_draft_files(&list_stale_drafts());
    let mut deleted = 0usize;
    let mut left = Vec::new();
    for r in candidates {
        if let Err(why) = private_chat::delete_copy_of(&store, data_dir, r) {
            eprintln!("{}: {why}", r.id);
            continue;
        }
        left.extend(store.delete_run_rows(&r.id).map_err(|e| e.to_string())?);
        let _ = attach::remove_run_attachments(data_dir, &r.id);
        deleted += 1;
    }
    if deleted > 0 {
        store.clean_up_deleted_runs(&left);
    }
    println!(
        "Deleted {deleted} run(s), removed {worktrees_removed} worktree(s) and {drafts_removed} unsent file(s)."
    );
    Ok(exit_code(EXIT_OK))
}

fn handle_delete(
    data_dir: &Path,
    run_id_or_prefix: &str,
    yes: bool,
    force: bool,
    json_output: bool,
) -> Result<ExitCode, String> {
    if is_daemon_running(data_dir) {
        ensure_current_daemon(data_dir)?;
    }
    let store = open_store(data_dir)?;
    let Some(run) = store
        .find_run_by_prefix(run_id_or_prefix)
        .map_err(|e| e.to_string())?
    else {
        return Err(format!("run '{run_id_or_prefix}' not found"));
    };

    if matches!(
        run.status,
        RunStatus::Queued | RunStatus::Running | RunStatus::Verifying | RunStatus::Reviewing
    ) {
        return Err(format!(
            "run '{}' is active ({}); {}",
            run.display_name(),
            run.status.as_str(),
            dingo_core::store::HOW_TO_STOP_A_RUN
        ));
    }

    let short_id = &run.id[..run.id.len().min(8)];
    let shown = View::of(data_dir, &run.project_root)
        .all(run.clone())
        .on_screen();
    let display_name = shown.display_name();
    if !yes {
        if json_output {
            println!(
                "{}",
                serde_json::json!({
                    "run_id": run.id,
                    "name": display_name,
                    "deleted": false,
                    "requires_confirmation": true,
                })
            );
            return Ok(exit_code(EXIT_USAGE));
        }
        println!(
            "Session: {display_name} ({short_id}, {}, {})",
            run.status.as_str(),
            truncate_single_line(&shown.prompt, 60)
        );
        print!("Delete session {display_name}? [y/N]: ");
        io::stdout().flush().map_err(|e| e.to_string())?;
        let mut answer = String::new();
        io::stdin()
            .read_line(&mut answer)
            .map_err(|e| e.to_string())?;
        if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            println!("Aborted.");
            return Ok(exit_code(EXIT_CANCELLED));
        }
    }

    let is_shared = store
        .worktree_shared_for_delete(&run)
        .map_err(|e| e.to_string())?;
    let (branch, base) = (run.branch_name.as_deref(), run.base_branch.as_deref());
    let stacked = Stacked::on(&store, &run.project_root, branch, base);
    let removed_worktree = dingo_core::workspace::cleanup_unshared_worktree_checked(
        &run.project_root,
        run.worktree_path.as_deref(),
        branch,
        base,
        is_shared,
        force,
    )?;

    let stays = private_chat::delete_copy_of(&store, data_dir, &run)?;
    store.delete_run(&run.id).map_err(|e| e.to_string())?;
    stacked.settle(&store).map_err(|e| e.to_string())?;
    let _ = attach::remove_run_attachments(data_dir, &run.id);
    if json_output {
        println!(
            "{}",
            serde_json::json!({
                "run_id": run.id,
                "name": display_name,
                "deleted": true,
                "removed_worktree": removed_worktree,
                "stays": stays,
            })
        );
    } else if removed_worktree {
        println!("Deleted session {display_name} ({short_id}), removed worktree.");
    } else {
        println!("Deleted session {display_name} ({short_id}).");
        if let Some(stays) = stays {
            println!("{stays}");
        }
    }
    Ok(exit_code(EXIT_OK))
}

fn handle_workflows(cwd: &Path, json_output: bool) -> Result<ExitCode, String> {
    let cfg = ProjectConfig::load_from_dir(cwd)
        .map_err(|e| e.to_string())?
        .unwrap_or_default();
    let default_wf = cfg.default_workflow_name();
    let workflows = discover_workflows(cwd);

    if json_output {
        let items: Vec<_> = workflows
            .iter()
            .map(|wf| {
                serde_json::json!({
                    "name": wf.name,
                    "source": wf.source,
                    "steps": wf.steps,
                    "description": wf.description,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::json!({
                "default": default_wf,
                "count": items.len(),
                "workflows": items,
            })
        );
        return Ok(exit_code(EXIT_OK));
    }

    println!("Default workflow: {default_wf}\n");
    println!(
        "{:<18} {:<10} {:<36} DESCRIPTION",
        "NAME", "SOURCE", "STEPS"
    );
    for wf in workflows {
        let label = if wf.name.eq_ignore_ascii_case(default_wf) {
            format!("{}*", wf.name)
        } else {
            wf.name
        };
        println!(
            "{:<18} {:<10} {:<36} {}",
            label,
            wf.source,
            truncate_single_line(&wf.steps.join(" -> "), 36),
            truncate_single_line(&wf.description, 48),
        );
    }
    Ok(exit_code(EXIT_OK))
}

fn workflow_exit_code(succeeded: bool) -> u8 {
    if succeeded {
        EXIT_OK
    } else {
        EXIT_VERIFY_OR_REVIEW_FAILED
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_workflow(
    cwd: &Path,
    data_dir: &Path,
    task: String,
    name: Option<String>,
    parent: Option<String>,
    preflight_only: bool,
    json_output: bool,
) -> Result<ExitCode, String> {
    let cfg = ProjectConfig::load_from_dir(cwd)
        .map_err(|e| e.to_string())?
        .unwrap_or_default();
    let wf_name = name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| cfg.default_workflow_name())
        .to_owned();

    if preflight_only {
        let preflight =
            preflight_workflow_live(cwd, data_dir, Some(&wf_name)).map_err(|e| e.to_string())?;
        if json_output {
            println!(
                "{}",
                serde_json::to_string_pretty(&preflight).map_err(|e| e.to_string())?
            );
        } else {
            println!(
                "Workflow '{}' preflight (runnable={}, skipped={}):",
                preflight.workflow_name,
                preflight.runnable_steps(),
                preflight.skipped_steps()
            );
            for seat in &preflight.seats {
                let action = match seat.action {
                    dingo_core::workflows::WorkflowSeatAction::Run => "run",
                    dingo_core::workflows::WorkflowSeatAction::Substitute => "substitute",
                    dingo_core::workflows::WorkflowSeatAction::Skip => "skip",
                };
                let warning = seat
                    .warning
                    .as_deref()
                    .map(|w| format!(" — {w}"))
                    .unwrap_or_default();
                println!(
                    "- {} [{}] backend={} model={} action={}{}",
                    seat.step_id,
                    dingo_core::role_display_name(&seat.role),
                    seat.provider,
                    seat.model.as_deref().unwrap_or("-"),
                    action,
                    warning
                );
            }
            for warning in &preflight.warnings {
                println!("warning: {warning}");
            }
        }
        return Ok(exit_code(EXIT_OK));
    }

    let _ = open_store(data_dir)?;
    let resolved_parent = match parent {
        Some(prefix) => {
            let store = open_store(data_dir)?;
            let run = store
                .find_run_by_prefix(&prefix)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("parent run '{prefix}' not found"))?;
            Some(run.id)
        }
        None => env::var("DINGO_RUN_ID")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty()),
    };

    if is_daemon_running(data_dir) {
        ensure_current_daemon(data_dir)?;
        let mut stream = LocalStream::connect(socket_path(data_dir))
            .map_err(|e| format!("cannot connect to Dingo daemon: {e}"))?;
        let req_id = next_req_id();
        send_client_request(
            &mut stream,
            &req_id,
            ClientRequest::RunWorkflow {
                project_root: cwd.to_path_buf(),
                workflow_name: Some(wf_name.clone()),
                task: task.clone(),
                parent_run_id: resolved_parent.clone(),
                models: Vec::new(),
            },
        )
        .map_err(|e| format!("write error: {e}"))?;

        let reader = BufReader::new(stream);
        for line_res in reader.lines() {
            let line = line_res.map_err(|e| format!("read error: {e}"))?;
            let Some((rid, msg)) = parse_server_line(&line) else {
                continue;
            };
            if let Some(rid) = rid {
                if rid != req_id {
                    continue;
                }
            }
            match msg {
                ServerMessage::WorkflowCompleted {
                    workflow_name,
                    succeeded,
                    summary,
                } if workflow_name.eq_ignore_ascii_case(&wf_name) => {
                    if json_output {
                        println!(
                            "{}",
                            serde_json::json!({
                                "type": "workflow_result",
                                "workflow": workflow_name,
                                "succeeded": succeeded,
                                "summary": summary,
                            })
                        );
                    } else {
                        println!("{summary}");
                    }
                    return Ok(exit_code(workflow_exit_code(succeeded)));
                }
                ServerMessage::Error { message } => return Err(message),
                _ => {}
            }
        }
    }

    let result = execute_workflow_direct(cwd, data_dir, &wf_name, &task, resolved_parent)
        .map_err(|e| e.to_string())?;
    if json_output {
        println!(
            "{}",
            serde_json::to_string(&result).map_err(|e| e.to_string())?
        );
    } else {
        for step in &result.steps {
            println!(
                "[{}] {} ({}) -> {}",
                step.step_id,
                step.callsign,
                dingo_core::role_display_name(&step.role),
                step.status.as_str()
            );
        }
    }
    Ok(exit_code(workflow_exit_code(result.succeeded)))
}

fn handle_workflow_retry_step(
    cwd: &Path,
    data_dir: &Path,
    run: String,
    step: String,
    json_output: bool,
) -> Result<ExitCode, String> {
    if is_daemon_running(data_dir) {
        ensure_current_daemon(data_dir)?;
        let mut stream = LocalStream::connect(socket_path(data_dir))
            .map_err(|e| format!("cannot connect to Dingo daemon: {e}"))?;
        let req_id = next_req_id();
        send_client_request(
            &mut stream,
            &req_id,
            ClientRequest::RetryWorkflowStep {
                run_id: run.clone(),
                step_id: step.clone(),
                project_root: Some(cwd.to_path_buf()),
            },
        )
        .map_err(|e| format!("write error: {e}"))?;
        let reader = BufReader::new(stream);
        for line_res in reader.lines() {
            let line = line_res.map_err(|e| format!("read error: {e}"))?;
            let Some((rid, msg)) = parse_server_line(&line) else {
                continue;
            };
            if let Some(rid) = rid {
                if rid != req_id {
                    continue;
                }
            }
            match msg {
                ServerMessage::WorkflowCompleted {
                    workflow_name,
                    succeeded,
                    summary,
                } if summary.contains(&format!("step '{step}'")) => {
                    if json_output {
                        println!(
                            "{}",
                            serde_json::json!({
                                "type": "workflow_retry_result",
                                "workflow": workflow_name,
                                "run_id": run,
                                "step_id": step,
                                "succeeded": succeeded,
                                "summary": summary,
                            })
                        );
                    } else {
                        println!("{summary}");
                    }
                    return Ok(exit_code(workflow_exit_code(succeeded)));
                }
                ServerMessage::Error { message } => return Err(message),
                _ => {}
            }
        }
    }

    let result = execute_retry_workflow_step_direct(cwd, data_dir, &run, &step)
        .map_err(|e| e.to_string())?;
    if json_output {
        println!(
            "{}",
            serde_json::to_string(&result).map_err(|e| e.to_string())?
        );
    } else {
        for outcome in &result.steps {
            println!(
                "[{}] {} ({}) -> {}",
                outcome.step_id,
                outcome.callsign,
                dingo_core::role_display_name(&outcome.role),
                outcome.status.as_str()
            );
        }
    }
    Ok(exit_code(workflow_exit_code(result.succeeded)))
}

fn goal_exit_code(succeeded: bool, cancelled: bool) -> u8 {
    if cancelled {
        EXIT_CANCELLED
    } else if succeeded {
        EXIT_OK
    } else {
        EXIT_VERIFY_OR_REVIEW_FAILED
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_goal(
    cwd: &Path,
    data_dir: &Path,
    goal: String,
    verify: Option<String>,
    allow_no_verify: bool,
    max_iter: u32,
    parent: Option<String>,
    provider: Option<ProviderId>,
    model: Option<String>,
    json_output: bool,
) -> Result<ExitCode, String> {
    let trimmed_goal = goal.trim().to_owned();
    if trimmed_goal.is_empty() {
        return Err("goal cannot be empty".to_owned());
    }

    let _ = open_store(data_dir)?;
    let resolved_parent = match parent {
        Some(prefix) => {
            let store = open_store(data_dir)?;
            let run = store
                .find_run_by_prefix(&prefix)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("parent run '{prefix}' not found"))?;
            Some(run.id)
        }
        None => env::var("DINGO_RUN_ID")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty()),
    };

    if is_daemon_running(data_dir) {
        ensure_current_daemon(data_dir)?;
        let mut stream = LocalStream::connect(socket_path(data_dir))
            .map_err(|e| format!("cannot connect to Dingo daemon: {e}"))?;
        let req_id = next_req_id();
        send_client_request(
            &mut stream,
            &req_id,
            ClientRequest::RunGoal {
                project_root: cwd.to_path_buf(),
                goal: trimmed_goal.clone(),
                verify_command: verify.clone(),
                allow_no_verify,
                max_iterations: Some(max_iter.max(1)),
                parent_run_id: resolved_parent.clone(),
                provider,
                model: model.clone(),
            },
        )
        .map_err(|e| format!("write error: {e}"))?;

        let mut collected: Vec<GoalIterationOutcome> = Vec::new();
        let reader = BufReader::new(stream);
        for line_res in reader.lines() {
            let line = line_res.map_err(|e| format!("read error: {e}"))?;
            let Some((rid, msg)) = parse_server_line(&line) else {
                continue;
            };
            if let Some(rid) = rid {
                if rid != req_id {
                    continue;
                }
            }
            match msg {
                ServerMessage::GoalIteration {
                    goal: iter_goal,
                    iteration,
                    max_iterations,
                    run_id,
                    callsign,
                    status,
                    verify_passed,
                    remaining_todos,
                    made_progress,
                    summary,
                    verify_error,
                    ..
                } if iter_goal == trimmed_goal => {
                    let outcome = GoalIterationOutcome {
                        iteration,
                        run_id,
                        callsign,
                        status,
                        verify_passed,
                        remaining_todos,
                        made_progress,
                        summary,
                        verify_error,
                    };
                    if json_output {
                        collected.push(outcome);
                    } else {
                        println!(
                            "{}",
                            format_goal_iteration_summary(&outcome, max_iterations)
                        );
                    }
                }
                ServerMessage::GoalCompleted {
                    goal: completed_goal,
                    succeeded,
                    stop_reason,
                    iterations,
                    ..
                } if completed_goal == trimmed_goal => {
                    let cancelled = stop_reason.to_ascii_lowercase().contains("cancel");
                    if json_output {
                        println!(
                            "{}",
                            serde_json::json!({
                                "type": "goal_result",
                                "goal": completed_goal,
                                "succeeded": succeeded,
                                "cancelled": cancelled,
                                "stop_reason": stop_reason,
                                "iterations_run": iterations,
                                "iterations": collected,
                            })
                        );
                    } else {
                        println!(
                            "Goal {} ({iterations} iter(s)): {stop_reason}",
                            if succeeded { "SUCCEEDED" } else { "STOPPED" }
                        );
                    }
                    return Ok(exit_code(goal_exit_code(succeeded, cancelled)));
                }
                ServerMessage::Error { message } => return Err(message),
                _ => {}
            }
        }
    }

    let opts = GoalOptions {
        goal: trimmed_goal,
        verify_command: verify
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty()),
        allow_no_verify,
        max_iterations: max_iter.max(1),
        provider,
        model: model.map(|m| m.trim().to_owned()).filter(|m| !m.is_empty()),
        ..GoalOptions::default()
    };
    let result = execute_goal_direct(cwd, data_dir, &opts, resolved_parent)?;
    if json_output {
        println!(
            "{}",
            serde_json::json!({
                "type": "goal_result",
                "goal": result.goal,
                "succeeded": result.succeeded,
                "cancelled": result.cancelled,
                "stop_reason": result.stop_reason,
                "iterations_run": result.iterations.len(),
                "iterations": result.iterations,
            })
        );
    } else {
        for iter in &result.iterations {
            println!(
                "{}",
                format_goal_iteration_summary(iter, opts.max_iterations)
            );
        }
        println!(
            "Goal {} ({} iter(s)): {}",
            if result.succeeded {
                "SUCCEEDED"
            } else {
                "STOPPED"
            },
            result.iterations.len(),
            result.stop_reason
        );
    }
    Ok(exit_code(goal_exit_code(
        result.succeeded,
        result.cancelled,
    )))
}

fn handle_memory(cwd: &Path, data_dir: &Path, action: MemoryAction) -> Result<ExitCode, String> {
    let store = open_store(data_dir)?;
    match action {
        MemoryAction::List { kind, limit, json } => {
            let parsed_kind = kind
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::parse::<MemoryKind>)
                .transpose()?;
            let entries = store
                .list_memories(cwd, parsed_kind, limit)
                .map_err(|e| e.to_string())?;
            if json {
                let items: Vec<_> = entries
                    .iter()
                    .map(serde_json::to_value)
                    .collect::<Result<_, _>>()
                    .map_err(|e| e.to_string())?;
                println!(
                    "{}",
                    serde_json::json!({"count": items.len(), "memories": items})
                );
                return Ok(exit_code(EXIT_OK));
            }
            if entries.is_empty() {
                println!("No memories stored for {}.", cwd.display());
                return Ok(exit_code(EXIT_OK));
            }
            for e in entries {
                let pin = if e.pinned { "*" } else { "" };
                let tags = if e.tags.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", dingo_core::role_names::display_tags(&e.tags))
                };
                println!(
                    "#{:<4} [{}{}] {}{}",
                    e.id,
                    e.kind.as_str(),
                    pin,
                    e.title,
                    tags
                );
            }
            Ok(exit_code(EXIT_OK))
        }
        MemoryAction::Search {
            query,
            kind,
            limit,
            json,
        } => {
            let parsed_kind = kind
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::parse::<MemoryKind>)
                .transpose()?;
            let entries = store
                .search_memories(cwd, &query, parsed_kind, limit)
                .map_err(|e| e.to_string())?;
            if json {
                let items: Vec<_> = entries
                    .iter()
                    .map(serde_json::to_value)
                    .collect::<Result<_, _>>()
                    .map_err(|e| e.to_string())?;
                println!(
                    "{}",
                    serde_json::json!({"query": query, "count": items.len(), "memories": items})
                );
                return Ok(exit_code(EXIT_OK));
            }
            if entries.is_empty() {
                println!("No memories matched '{query}'.");
                return Ok(exit_code(EXIT_OK));
            }
            for e in entries {
                let pin = if e.pinned { "*" } else { "" };
                println!("#{:<4} [{}{}] {}", e.id, e.kind.as_str(), pin, e.title);
            }
            Ok(exit_code(EXIT_OK))
        }
        MemoryAction::Add {
            title,
            body,
            kind,
            tag,
            pinned,
            json,
        } => {
            let parsed_kind: MemoryKind = kind.parse()?;
            let body_text = body
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(title.trim());
            let entry = store
                .add_memory(
                    cwd,
                    None,
                    parsed_kind,
                    title.trim(),
                    body_text,
                    &tag,
                    &[],
                    pinned,
                )
                .map_err(|e| e.to_string())?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&entry).map_err(|e| e.to_string())?
                );
            } else {
                println!(
                    "Saved memory #{} [{}]: {}",
                    entry.id,
                    entry.kind.as_str(),
                    entry.title
                );
            }
            Ok(exit_code(EXIT_OK))
        }
        MemoryAction::Get { id, json } => {
            let entry = store
                .get_memory(id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("memory #{id} not found"))?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&entry).map_err(|e| e.to_string())?
                );
            } else {
                println!("#{} [{}] {}", entry.id, entry.kind.as_str(), entry.title);
                if !entry.tags.is_empty() {
                    println!(
                        "tags: {}",
                        dingo_core::role_names::display_tags(&entry.tags)
                    );
                }
                if !entry.files.is_empty() {
                    println!("files: {}", entry.files.join(", "));
                }
                println!("\n{}", entry.body);
            }
            Ok(exit_code(EXIT_OK))
        }
        MemoryAction::Delete { id, json } => {
            if !store.delete_memory(id).map_err(|e| e.to_string())? {
                return Err(format!("memory #{id} not found"));
            }
            if json {
                println!("{}", serde_json::json!({"deleted": id}));
            } else {
                println!("Deleted memory #{id}.");
            }
            Ok(exit_code(EXIT_OK))
        }
        MemoryAction::Handoff { run_id, json } => {
            let resolved_id = match run_id {
                Some(prefix) => {
                    store
                        .find_run_by_prefix(&prefix)
                        .map_err(|e| e.to_string())?
                        .ok_or_else(|| format!("run '{prefix}' not found"))?
                        .id
                }
                None => env::var("DINGO_RUN_ID")
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        let canon = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
                        store
                            .list_runs(50)
                            .ok()
                            .and_then(|runs| {
                                runs.into_iter().find(|r| {
                                    let r_canon = fs::canonicalize(&r.project_root)
                                        .unwrap_or_else(|_| r.project_root.clone());
                                    r_canon == canon || r.project_root == cwd
                                })
                            })
                            .map(|r| r.id)
                    })
                    .ok_or_else(|| {
                        "no runs found for current project; pass --run-id <id>".to_owned()
                    })?,
            };
            let entry = capture_run_handoff(&store, &resolved_id, "manual")?
                .ok_or_else(|| "project memory is disabled in .dingo/config.toml".to_owned())?;
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "run_id": resolved_id,
                        "entry": entry,
                    })
                );
            } else {
                println!(
                    "Captured handoff #{} for {}: {}",
                    entry.id,
                    &resolved_id[..resolved_id.len().min(8)],
                    entry.title
                );
            }
            Ok(exit_code(EXIT_OK))
        }
    }
}

/// Carries the user's approval of the project config over an edit Dingo made to it. Content
/// the user had not approved stays unapproved, and so does an edit from inside a run.
fn keep_config_approval(
    cwd: &Path,
    data_dir: &Path,
    edit: &dingo_core::docs::ConfigEdit,
) -> Result<(), String> {
    let kind = TrustKind::Config;
    let was_approved = trust::is_project_file_trusted(data_dir, kind, cwd, edit.before.as_bytes());
    if was_approved && !trust::inside_run() {
        trust::approve_trust(
            data_dir,
            kind,
            Some(cwd),
            dingo_core::config::PROJECT_CONFIG_REL_PATH,
            edit.after.as_bytes(),
            None,
            now_ms(),
        )
        .map_err(|e| format!("cannot approve the project config: {e}"))?;
    }
    if let Err(note) = trust::read_approved_project_file(data_dir, kind, cwd) {
        eprintln!("dingo: {note}");
    }
    Ok(())
}

fn handle_docs(cwd: &Path, data_dir: &Path, action: DocsAction) -> Result<ExitCode, String> {
    match action {
        DocsAction::Init {
            wiki_dir,
            force,
            no_git_hook,
            json,
        } => {
            let report =
                init_project_docs_with_options(cwd, wiki_dir.as_deref(), force, !no_git_hook)?;
            if let Some(edit) = &report.config_edit {
                keep_config_approval(cwd, data_dir, edit)?;
            }
            if json {
                let created: Vec<_> = report
                    .created
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect();
                let skipped: Vec<_> = report
                    .skipped
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect();
                println!(
                    "{}",
                    serde_json::json!({
                        "wiki_dir": report.wiki_dir.display().to_string(),
                        "created": created,
                        "skipped": skipped,
                        "git_hook": report.git_hook_path.as_ref().map(|p| p.display().to_string()),
                    })
                );
            } else {
                println!(
                    "Initialized knowledge base at {} ({} created, {} skipped):",
                    report.wiki_dir.display(),
                    report.created.len(),
                    report.skipped.len()
                );
                for path in &report.created {
                    println!("  + {}", path.display());
                }
                for path in &report.skipped {
                    println!("  = {} (kept)", path.display());
                }
                if let Some(ref hook) = report.git_hook_path {
                    println!("  git post-commit hook: {}", hook.display());
                }
            }
            Ok(exit_code(EXIT_OK))
        }
        DocsAction::Check { wiki_dir, json } => {
            let report = check_project_docs(cwd, wiki_dir.as_deref())?;
            let ok = report.broken_links.is_empty()
                && report.orphan_pages.is_empty()
                && report.taxonomy_warnings.is_empty();
            if json {
                let pending_gate: Vec<String> = load_docs_gate(cwd)
                    .map(|gate| gate.changed_code_files)
                    .unwrap_or_default();
                println!(
                    "{}",
                    serde_json::json!({
                        "ok": ok,
                        "wiki_dir": report.wiki_dir.display().to_string(),
                        "page_count": report.page_count,
                        "broken_links": report.broken_links,
                        "orphan_pages": report.orphan_pages,
                        "taxonomy_warnings": report.taxonomy_warnings,
                        "pending_gate_code_files": pending_gate,
                    })
                );
                return Ok(exit_code(if ok {
                    EXIT_OK
                } else {
                    EXIT_VERIFY_OR_REVIEW_FAILED
                }));
            }
            println!(
                "Wiki check at {} ({} markdown page(s)):",
                report.wiki_dir.display(),
                report.page_count
            );
            for item in &report.broken_links {
                println!("  [broken-link] {item}");
            }
            for item in &report.orphan_pages {
                println!("  [orphan] {item} (missing from index.md)");
            }
            for item in &report.taxonomy_warnings {
                println!("  [taxonomy] {item}");
            }
            if let Some(gate) = load_docs_gate(cwd) {
                if !gate.changed_code_files.is_empty() {
                    println!(
                        "  [pending-gate] {} code file(s) changed without wiki update (clear with `dingo docs resolve`)",
                        gate.changed_code_files.len()
                    );
                }
            }
            if ok {
                println!("  OK — no broken links, orphans, or taxonomy drift found.");
                Ok(exit_code(EXIT_OK))
            } else {
                Ok(exit_code(EXIT_VERIFY_OR_REVIEW_FAILED))
            }
        }
        DocsAction::Hook { trigger, json } => {
            let Ok(Some(cfg)) = ProjectConfig::load_from_dir(cwd) else {
                if json {
                    println!(
                        "{}",
                        serde_json::json!({"trigger": trigger, "enabled": false, "gate": null})
                    );
                }
                return Ok(exit_code(EXIT_OK));
            };
            if !cfg.docs.enabled {
                if json {
                    println!(
                        "{}",
                        serde_json::json!({"trigger": trigger, "enabled": false, "gate": null})
                    );
                }
                return Ok(exit_code(EXIT_OK));
            }
            match evaluate_and_record_docs_gate(cwd, &trigger, None) {
                Ok(Some(gate)) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::json!({
                                "trigger": trigger,
                                "enabled": true,
                                "gate": {
                                    "changed_code_files": gate.changed_code_files,
                                    "broken_links": gate.broken_links,
                                    "orphan_pages": gate.orphan_pages,
                                    "taxonomy_warnings": gate.taxonomy_warnings,
                                },
                            })
                        );
                    } else {
                        eprintln!(
                            "[docs-gate] pending after {trigger}: {} stale code file(s), {} broken link(s), {} orphan(s), {} warning(s)",
                            gate.changed_code_files.len(),
                            gate.broken_links.len(),
                            gate.orphan_pages.len(),
                            gate.taxonomy_warnings.len()
                        );
                    }
                }
                Ok(None) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::json!({"trigger": trigger, "enabled": true, "gate": null})
                        );
                    }
                }
                Err(err) => {
                    eprintln!("[docs-gate] skipped: {err}");
                }
            }
            Ok(exit_code(EXIT_OK))
        }
        DocsAction::Resolve { json } => {
            let resolved = resolve_docs_gate(cwd)?;
            if json {
                println!("{}", serde_json::json!({"resolved": resolved}));
            } else if resolved {
                println!("Cleared pending .dingo/docs-gate.json.");
            } else {
                println!("No pending docs gate found.");
            }
            Ok(exit_code(EXIT_OK))
        }
    }
}

fn handle_quota(data_dir: &Path, json: bool) -> Result<ExitCode, String> {
    let store = open_store(data_dir)?;
    let snapshot = collect_quota_snapshot(&store);
    if json {
        let pretty = serde_json::to_string_pretty(&snapshot).map_err(|e| e.to_string())?;
        println!("{pretty}");
    } else {
        for line in format_quota_lines(&snapshot) {
            println!("{line}");
        }
    }
    Ok(exit_code(EXIT_OK))
}

fn handle_models(
    data_dir: &Path,
    backend: Option<ProviderId>,
    json_output: bool,
) -> Result<ExitCode, String> {
    let store = open_store(data_dir)?;
    let snapshot = collect_quota_snapshot(&store);
    // Claude's subscription shares its limits with Claude Code.
    let wanted_provider = backend.map(|k| match k {
        ProviderId::CLAUDE_OAUTH => "claude",
        other => other.name(),
    });

    let providers: Vec<_> = snapshot
        .providers
        .iter()
        .filter(|p| match wanted_provider {
            Some(filter) => p.provider == filter,
            None => true,
        })
        .collect();

    if json_output {
        let items: Vec<_> = providers
            .iter()
            .map(|p| {
                let models: Vec<_> = p
                    .models
                    .iter()
                    .map(|m| {
                        serde_json::json!({
                            "id": m.id,
                            "display_name": m.display_name,
                            "remaining_pct": m.remaining_pct,
                        })
                    })
                    .collect();
                serde_json::json!({
                    "provider": p.provider,
                    "error": p.error,
                    "models": models,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::json!({"count": items.len(), "providers": items})
        );
        return Ok(exit_code(EXIT_OK));
    }

    for p in providers {
        println!("[{}]", p.provider);
        if let Some(ref err) = p.error {
            println!("  error: {err}");
        }
        if p.models.is_empty() {
            if p.provider == "claude" {
                println!(
                    "  claude-sonnet-5-5, claude-opus-5-5, claude-sonnet-4-5, claude-opus-4-5"
                );
            } else if p.error.is_none() {
                println!("  (no models returned)");
            }
        } else {
            for m in &p.models {
                let name = m.display_name.as_deref().unwrap_or("-");
                let rem = m
                    .remaining_pct
                    .map(|r| format!("{r}% left"))
                    .unwrap_or_else(|| "-".to_owned());
                println!("  {:<32} {:<26} {}", m.id, name, rem);
            }
        }
    }
    Ok(exit_code(EXIT_OK))
}

fn version_human_line(label: &str, channel: &str, git_hash: &str, build_id: &str) -> String {
    let channel_tag = if channel == "release" {
        "release"
    } else {
        "canary"
    };
    format!(
        "dingo {label} ({channel_tag}, git {git_hash}, protocol v{PROTOCOL_VERSION}, build {build_id})"
    )
}

fn version_payload(
    label: &str,
    channel: &str,
    git_hash: &str,
    build_id: &str,
) -> serde_json::Value {
    serde_json::json!({
        "version": label,
        "channel": channel,
        "git_hash": git_hash,
        "protocol_version": PROTOCOL_VERSION,
        "build_id": build_id,
    })
}

fn update_notice(check: &version::UpdateCheck) -> Option<String> {
    if !check.update_available {
        return None;
    }
    let latest = check.latest.as_deref()?;
    Some(format!(
        "Update available: {latest} (current {}); run `dingo update` to inspect.",
        check.current
    ))
}

fn cached_update_notice(data_dir: &Path) -> Option<String> {
    version::cached_update(data_dir)
        .as_ref()
        .and_then(update_notice)
}

/// Runs a non-blocking, best-effort update check on daemon/web startup.
fn spawn_background_update_check(data_dir: &Path) {
    let dir = data_dir.to_path_buf();
    let _ = thread::Builder::new()
        .name("dingo-update-check".to_owned())
        .spawn(move || {
            let _ = version::check_for_update(&dir, false);
        });
}

fn handle_version(data_dir: &Path, json_output: bool) -> Result<ExitCode, String> {
    let label = version::version_label();
    let channel = version::channel();
    let git_hash = env!("DINGO_GIT_HASH");
    let build_id = current_build_id();
    if json_output {
        let payload = version_payload(&label, channel, git_hash, &build_id);
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?
        );
    } else {
        println!(
            "{}",
            version_human_line(&label, channel, git_hash, &build_id)
        );
    }
    if let Some(notice) = cached_update_notice(data_dir) {
        if json_output {
            eprintln!("{notice}");
        } else {
            println!("{notice}");
        }
    }
    Ok(exit_code(EXIT_OK))
}

fn handle_update(data_dir: &Path, check: bool, json_output: bool) -> Result<ExitCode, String> {
    let result = version::check_for_update(data_dir, !check);
    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&result).map_err(|e| e.to_string())?
        );
    } else {
        println!("current: {} ({})", result.current, result.channel);
        match result.latest.as_deref() {
            Some(latest) => println!("latest: {latest}"),
            None if result.error.is_some() => println!("latest: unknown"),
            None => println!("latest: not configured"),
        }
        if result.update_available {
            let latest = result.latest.as_deref().unwrap_or("newer release");
            match result.url.as_deref() {
                Some(url) => {
                    println!(
                        "Update available: {latest} (current {}) — {url}",
                        result.current
                    )
                }
                None => println!("Update available: {latest} (current {})", result.current),
            }
        } else if result.error.is_none() {
            println!("up to date");
        }
        if let Some(error) = result.error.as_deref() {
            println!("error: {error}");
        }
        if result.error.is_none() && result.latest.is_none() {
            println!(
                "No update source configured. Set DINGO_UPDATE_URL or DINGO_UPDATE_REPO (owner/name)."
            );
        }
    }
    Ok(exit_code(if result.error.is_some() {
        EXIT_ERROR
    } else {
        EXIT_OK
    }))
}

fn handle_doctor(cwd: &Path, data_dir: &Path, json_output: bool) -> Result<ExitCode, String> {
    let report = run_doctor(cwd, data_dir, is_daemon_stale(data_dir));
    if json_output {
        let out = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
        println!("{out}");
    } else {
        println!("{}", format_doctor_report(&report));
    }
    Ok(exit_code(if report.ok { EXIT_OK } else { EXIT_ERROR }))
}

/// Real names may not go where the agent of a private session reads.
fn refuse_the_copy(data_dir: &Path, file: &Path) -> Result<(), String> {
    match PrivateWorkspaces::new(data_dir).session_at(file) {
        Ok(None) => Ok(()),
        Ok(Some(_)) => Err("Nothing was exported. The agent of a private session can read this place, so choose another one for a file with real names.".to_owned()),
        Err(why) => Err(format!("Nothing was exported. {why}")),
    }
}

fn handle_replay(
    data_dir: &Path,
    run_id: &str,
    export: Option<std::path::PathBuf>,
    real_names: bool,
    format: Option<&str>,
    json_output: bool,
) -> Result<ExitCode, String> {
    if let Some(path) = export.as_ref().filter(|_| real_names) {
        refuse_the_copy(data_dir, path)?;
    }
    let store = open_store(data_dir)?;
    let fmt = format
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let is_sharegpt_ext = export
        .as_ref()
        .and_then(|p| p.extension())
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("jsonl"));

    if fmt.as_deref() == Some("sharegpt") || (fmt.is_none() && is_sharegpt_ext) {
        let trajectory = if real_names {
            sharegpt_with_real_names(&store, data_dir, run_id)?.on_screen()
        } else {
            build_sharegpt_trajectory(&store, run_id)?
        };
        let line = format_sharegpt_jsonl(&trajectory)?;
        if let Some(path) = export {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                }
            }
            fs::write(&path, format!("{line}\n"))
                .map_err(|e| format!("failed to write {}: {e}", path.display()))?;
            if json_output {
                println!(
                    "{}",
                    serde_json::json!({
                        "exported": path.display().to_string(),
                        "format": "sharegpt",
                        "run_id": trajectory.id,
                        "turns": trajectory.conversations.len(),
                    })
                );
            } else {
                println!(
                    "Exported ShareGPT trajectory for {} ({} turns) to {}",
                    trajectory.callsign,
                    trajectory.conversations.len(),
                    path.display()
                );
            }
        } else {
            println!("{line}");
        }
        return Ok(exit_code(EXIT_OK));
    }

    if let Some(path) = export {
        // The user may pass a file on, so a private session keeps its pseudonyms there unless
        // they ask for the names.
        let timeline = if real_names {
            replay_with_real_names(&store, data_dir, run_id)?.on_screen()
        } else {
            build_replay_timeline(&store, run_id)?
        };
        let is_json = fmt.as_deref() == Some("json")
            || (fmt.is_none()
                && path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("json")));
        let content = if is_json {
            serde_json::to_string_pretty(&timeline).map_err(|e| e.to_string())?
        } else {
            format_replay_markdown(&timeline)
        };
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
        }
        fs::write(&path, content)
            .map_err(|e| format!("failed to write {}: {e}", path.display()))?;
        if json_output {
            println!(
                "{}",
                serde_json::json!({
                    "exported": path.display().to_string(),
                    "run_id": timeline.run_id,
                    "entries": timeline.entries.len(),
                })
            );
        } else {
            println!(
                "Exported replay timeline for {} ({} entries) to {}",
                timeline.callsign,
                timeline.entries.len(),
                path.display()
            );
        }
        return Ok(exit_code(EXIT_OK));
    }
    let timeline = if real_names {
        replay_with_real_names(&store, data_dir, run_id)?
    } else {
        replay_on_screen(&store, data_dir, run_id)?
    }
    .on_screen();
    if json_output || fmt.as_deref() == Some("json") {
        let out = serde_json::to_string_pretty(&timeline).map_err(|e| e.to_string())?;
        println!("{out}");
    } else if fmt.as_deref() == Some("markdown") {
        print!("{}", format_replay_markdown(&timeline));
    } else {
        print!("{}", format_replay_terminal(&timeline));
    }
    Ok(exit_code(EXIT_OK))
}

fn handle_contribute(cwd: &Path, action: ContributeAction) -> Result<ExitCode, String> {
    let (draft, execute, json) = match action {
        ContributeAction::Issue {
            title,
            summary,
            diagnostics,
            execute,
            json,
        } => (
            selfdev::prepare_issue_draft(&title, &summary, &diagnostics),
            execute,
            json,
        ),
        ContributeAction::Pr { execute, json } => (selfdev::prepare_pr_draft(cwd)?, execute, json),
    };
    let outcome = selfdev::execute_contribute(&draft, !execute)?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&outcome).map_err(|e| e.to_string())?
        );
    } else {
        let mode = if outcome.dry_run {
            "dry-run"
        } else {
            "executed"
        };
        println!("{} ({mode})", outcome.kind.as_str());
        println!("$ {}", outcome.command);
        if let Some(url) = &outcome.url {
            println!("{url}");
        }
        if outcome.dry_run {
            println!("Re-run with --execute to submit.");
        }
    }
    Ok(ExitCode::SUCCESS)
}

type PairingMap = serde_json::Map<String, serde_json::Value>;

fn load_notify_config(path: &Path) -> Result<Option<notify::NotifyConfig>, String> {
    if !path.is_file() {
        return Ok(None);
    }
    let raw = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    notify::NotifyConfig::from_toml_str(&raw)
        .map(Some)
        .map_err(|e| format!("{}: {e}", path.display()))
}

fn load_pairings(path: &Path) -> Result<PairingMap, String> {
    if !path.is_file() {
        return Ok(PairingMap::new());
    }
    let raw = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    serde_json::from_str(&raw).map_err(|e| format!("{}: {e}", path.display()))
}

fn save_pairings(path: &Path, pairings: &PairingMap) -> Result<(), String> {
    let raw = serde_json::to_string_pretty(pairings).map_err(|e| e.to_string())?;
    fs::write(path, raw).map_err(|e| format!("{}: {e}", path.display()))
}

fn pairing_issued_at(entry: &serde_json::Value) -> i64 {
    entry
        .get("issued_at_ms")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(0)
}

fn pairing_expired(entry: &serde_json::Value, now: i64) -> bool {
    now.saturating_sub(pairing_issued_at(entry)) >= notify::PAIRING_CODE_TTL_MS
}

/// Adds `user_id` to `[telegram].allowed_user_ids` in `notify.toml` text without a TOML writer.
fn add_allowed_user_id(text: &str, user_id: i64) -> Result<String, String> {
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let mut header = None;
    let mut key_line = None;
    let mut in_telegram = false;
    for (index, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_telegram = trimmed == "[telegram]";
            if in_telegram {
                header = Some(index);
            }
        } else if in_telegram
            && trimmed
                .strip_prefix("allowed_user_ids")
                .is_some_and(|rest| rest.trim_start().starts_with('='))
        {
            key_line = Some(index);
        }
    }
    match (key_line, header) {
        (Some(index), _) => {
            let line = &lines[index];
            let (Some(open), Some(close)) = (line.find('['), line.find(']')) else {
                return Err(
                    "allowed_user_ids must be a single-line array; edit notify.toml manually"
                        .to_owned(),
                );
            };
            let mut ids: Vec<i64> = line[open + 1..close]
                .split(',')
                .filter_map(|part| part.trim().parse().ok())
                .collect();
            if !ids.contains(&user_id) {
                ids.push(user_id);
            }
            let list: Vec<String> = ids.iter().map(i64::to_string).collect();
            lines[index] = format!("allowed_user_ids = [{}]", list.join(", "));
        }
        (None, Some(index)) => lines.insert(index + 1, format!("allowed_user_ids = [{user_id}]")),
        (None, None) => {
            lines.push(String::new());
            lines.push("[telegram]".to_owned());
            lines.push(format!("allowed_user_ids = [{user_id}]"));
        }
    }
    let updated = lines.join("\n") + "\n";
    let config = notify::NotifyConfig::from_toml_str(&updated).map_err(|e| e.to_string())?;
    if !config.telegram.is_user_allowed(user_id) {
        return Err("could not update allowed_user_ids; edit notify.toml manually".to_owned());
    }
    Ok(updated)
}

fn handle_notify(data_dir: &Path, action: NotifyAction) -> Result<ExitCode, String> {
    let config_path = data_dir.join(notify::NOTIFY_CONFIG_FILE);
    let pairings_path = data_dir.join("notify-pairings.json");
    match action {
        NotifyAction::Status { json } => {
            let config = load_notify_config(&config_path)?;
            let now = now_ms();
            let pending = load_pairings(&pairings_path)?
                .values()
                .filter(|entry| !pairing_expired(entry, now))
                .count();
            let mut channels = Vec::new();
            if let Some(config) = &config {
                for (name, enabled) in [
                    ("macos", config.macos_enabled),
                    ("telegram", config.telegram.enabled),
                    ("slack", config.slack.enabled),
                    ("discord", config.discord.enabled),
                ] {
                    if enabled {
                        channels.push(name);
                    }
                }
            }
            if json {
                let payload = serde_json::json!({
                    "config_present": config.is_some(),
                    "enabled_channels": channels,
                    "pending_pairings": pending,
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?
                );
            } else if config.is_none() {
                println!(
                    "No {} in {}.",
                    notify::NOTIFY_CONFIG_FILE,
                    data_dir.display()
                );
                println!("Pending pairings: {pending}");
            } else {
                let enabled = if channels.is_empty() {
                    "none".to_owned()
                } else {
                    channels.join(", ")
                };
                println!("Enabled channels: {enabled}");
                println!("Pending pairings: {pending}");
            }
            Ok(ExitCode::SUCCESS)
        }
        NotifyAction::Test { message, json } => {
            let config = load_notify_config(&config_path)?.ok_or_else(|| {
                format!(
                    "no {} in {}",
                    notify::NOTIFY_CONFIG_FILE,
                    data_dir.display()
                )
            })?;
            let event = notify::NotificationEvent::RunCompleted {
                run_id: "test".to_owned(),
                role: "dingo".to_owned(),
                status: "completed".to_owned(),
                summary: message,
            };
            let report = notify::send_notification(&config, &event);
            let describe = |outcome: &notify::DeliveryOutcome| match outcome {
                notify::DeliveryOutcome::Sent => ("sent", String::new()),
                notify::DeliveryOutcome::Skipped(reason) => ("skipped", (*reason).to_owned()),
                notify::DeliveryOutcome::Failed(error) => ("failed", error.clone()),
            };
            if json {
                let deliveries: Vec<_> = report
                    .deliveries
                    .iter()
                    .map(|d| {
                        let (status, detail) = describe(&d.outcome);
                        serde_json::json!({
                            "channel": d.channel.as_str(),
                            "status": status,
                            "detail": detail,
                        })
                    })
                    .collect();
                let payload = serde_json::json!({ "ok": report.is_ok(), "deliveries": deliveries });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?
                );
            } else {
                for delivery in &report.deliveries {
                    let (status, detail) = describe(&delivery.outcome);
                    if detail.is_empty() {
                        println!("{}: {status}", delivery.channel.as_str());
                    } else {
                        println!("{}: {status} ({detail})", delivery.channel.as_str());
                    }
                }
            }
            Ok(if report.is_ok() {
                ExitCode::SUCCESS
            } else {
                exit_code(1)
            })
        }
        NotifyAction::Pair {
            user,
            username,
            json,
        } => {
            let now = now_ms();
            let code = notify::PairingStore::new()
                .issue_code_at(user, now)
                .map_err(|e| e.to_string())?;
            let mut pairings = load_pairings(&pairings_path)?;
            pairings.retain(|_, entry| {
                !pairing_expired(entry, now)
                    && entry.get("user_id").and_then(serde_json::Value::as_i64) != Some(user)
            });
            pairings.insert(
                code.clone(),
                serde_json::json!({
                    "user_id": user,
                    "username": username,
                    "issued_at_ms": now,
                }),
            );
            fs::create_dir_all(data_dir).map_err(|e| e.to_string())?;
            save_pairings(&pairings_path, &pairings)?;
            let expires_at_ms = now.saturating_add(notify::PAIRING_CODE_TTL_MS);
            if json {
                let payload = serde_json::json!({
                    "code": code,
                    "user_id": user,
                    "expires_at_ms": expires_at_ms,
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?
                );
            } else {
                println!("Pairing code for user {user}: {code} (valid for 1 hour)");
                println!("Approve with: dingo notify approve {code}");
            }
            Ok(ExitCode::SUCCESS)
        }
        NotifyAction::Approve { code, json } => {
            let now = now_ms();
            let mut pairings = load_pairings(&pairings_path)?;
            let normalized = notify::normalize_pairing_code(&code);
            let entry = normalized.as_deref().and_then(|key| pairings.get(key));
            let failure = match entry {
                None => Some("unknown pairing code"),
                Some(entry) if pairing_expired(entry, now) => Some("pairing code expired"),
                Some(_) => None,
            };
            let user_id = entry
                .and_then(|entry| entry.get("user_id"))
                .and_then(serde_json::Value::as_i64);
            let (Some(key), Some(user_id), None) = (normalized, user_id, failure) else {
                let error = failure.unwrap_or("unknown pairing code");
                if json {
                    let payload = serde_json::json!({ "approved": false, "error": error });
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?
                    );
                } else {
                    eprintln!("{error}");
                }
                return Ok(exit_code(1));
            };
            let current = if config_path.is_file() {
                fs::read_to_string(&config_path).map_err(|e| e.to_string())?
            } else {
                notify::NotifyConfig::default_toml()
            };
            let updated = add_allowed_user_id(&current, user_id)?;
            fs::create_dir_all(data_dir).map_err(|e| e.to_string())?;
            fs::write(&config_path, updated)
                .map_err(|e| format!("{}: {e}", config_path.display()))?;
            pairings.remove(&key);
            save_pairings(&pairings_path, &pairings)?;
            if json {
                let payload = serde_json::json!({ "approved": true, "user_id": user_id });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?
                );
            } else {
                println!(
                    "Approved user {user_id}; added to {}",
                    config_path.display()
                );
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn handle_maintenance(
    cwd: &Path,
    data_dir: &Path,
    action: MaintenanceAction,
) -> Result<ExitCode, String> {
    use dingo_core::maintenance::{
        compute_maintenance_status, detect_maintenance_checks, load_approved_maintenance_config,
        load_maintenance_config, load_maintenance_history, maintenance_config_path,
        record_maintenance_result, run_maintenance_check, save_approved_maintenance_config,
        save_maintenance_config, MaintenanceCategory, MaintenanceConfig,
    };

    let now_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    match action {
        MaintenanceAction::Status { json } => {
            let cfg = load_maintenance_config(cwd)?;
            let history = load_maintenance_history(data_dir, cwd);
            let items = compute_maintenance_status(&cfg.checks, &history, now_unix);
            let path = maintenance_config_path(cwd);
            if json {
                let payload = serde_json::json!({
                    "project_root": cwd,
                    "config_path": path,
                    "has_config": path.is_file(),
                    "items": items,
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?
                );
            } else if items.is_empty() {
                println!("No maintenance checks detected for {}.", cwd.display());
            } else {
                println!(
                    "Maintenance checks ({}):",
                    if path.is_file() {
                        path.display().to_string()
                    } else {
                        "auto-detected".to_owned()
                    }
                );
                for item in &items {
                    let state = match &item.last_result {
                        Some(r) if r.passed => "PASS",
                        Some(_) => "FAIL",
                        None => "NEVER",
                    };
                    let due_tag = if item.due { " [DUE]" } else { "" };
                    println!(
                        "  {:<18} {:<12} {:<5} ({}) {}{}",
                        item.check.id,
                        item.check.category.as_str(),
                        state,
                        item.check.schedule,
                        item.check.command,
                        due_tag
                    );
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        MaintenanceAction::Run {
            id,
            category,
            due_only,
            timeout,
            json,
        } => {
            let cfg = load_approved_maintenance_config(cwd, data_dir)?;
            let history = load_maintenance_history(data_dir, cwd);
            let status_items = compute_maintenance_status(&cfg.checks, &history, now_unix);
            let cat_filter = match category.as_deref() {
                Some(raw) => Some(MaintenanceCategory::parse(raw)?),
                None => None,
            };
            let targets: Vec<_> = status_items
                .into_iter()
                .filter(|item| {
                    if let Some(ref target_id) = id {
                        item.check.id == *target_id
                    } else {
                        let cat_ok = cat_filter.map(|c| item.check.category == c).unwrap_or(true);
                        let due_ok = !due_only || item.due;
                        item.check.enabled && cat_ok && due_ok
                    }
                })
                .map(|item| item.check)
                .collect();
            if targets.is_empty() {
                if json {
                    println!("{}", serde_json::json!({ "ok": true, "results": [] }));
                } else {
                    println!("No matching maintenance checks to run.");
                }
                return Ok(ExitCode::SUCCESS);
            }
            let mut results = Vec::with_capacity(targets.len());
            let mut all_passed = true;
            for check in &targets {
                let res = run_maintenance_check(cwd, check, timeout.clamp(1, 600));
                if !res.passed {
                    all_passed = false;
                }
                record_maintenance_result(data_dir, cwd, res.clone(), 100)?;
                if !json {
                    println!(
                        "[{}] {} ({} ms): {}",
                        if res.passed { "PASS" } else { "FAIL" },
                        res.check_id,
                        res.duration_ms,
                        res.summary
                    );
                }
                results.push(res);
            }
            if json {
                let payload = serde_json::json!({
                    "ok": all_passed,
                    "results": results,
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?
                );
            }
            Ok(if all_passed {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            })
        }
        MaintenanceAction::Init { force, json } => {
            let path = maintenance_config_path(cwd);
            if path.is_file() && !force {
                return Err(format!(
                    "{} already exists (pass --force to overwrite)",
                    path.display()
                ));
            }
            let checks = detect_maintenance_checks(cwd);
            let cfg = MaintenanceConfig { checks };
            // An agent may write this file, but only the user approves it.
            if !trust::inside_run() {
                save_approved_maintenance_config(cwd, data_dir, &cfg)?;
            } else {
                save_maintenance_config(cwd, &cfg)?;
            }
            if json {
                let payload = serde_json::json!({
                    "ok": true,
                    "config_path": path,
                    "checks": cfg.checks,
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?
                );
            } else {
                println!(
                    "Wrote {} maintenance checks to {}",
                    cfg.checks.len(),
                    path.display()
                );
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// Parses a trust kind argument, including plural spellings and file names.
fn parse_trust_kind(raw: &str) -> Result<TrustKind, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "hook" | "hooks" => Ok(TrustKind::Hook),
        "config" | "config.toml" => Ok(TrustKind::Config),
        "permissions" | "permission" | "permissions.toml" => Ok(TrustKind::Permissions),
        "schedules" | "schedule" | "schedules.toml" => Ok(TrustKind::Schedules),
        "maintenance" | "maintenance.toml" => Ok(TrustKind::Maintenance),
        "mcp" | "mcps" | "mcp-server" | "mcp_server" => Ok(TrustKind::Mcp),
        "skill" | "skills" => Ok(TrustKind::Skill),
        "claude" => Ok(TrustKind::Claude),
        "opencode" => Ok(TrustKind::OpenCode),
        "codex" => Ok(TrustKind::Codex),
        "agy" => Ok(TrustKind::Agy),
        other => Err(format!(
            "invalid trust kind '{other}'; expected hook, config, permissions, schedules, maintenance, mcp, skill, claude, opencode, codex, or agy"
        )),
    }
}

fn rule_effect_label(effect: RuleEffect) -> &'static str {
    match effect {
        RuleEffect::Allow => "allow",
        RuleEffect::Deny => "deny",
        RuleEffect::Ask => "ask",
    }
}

fn short_sha(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}

/// What an approval names: the project it binds to (if any) and the path or name within it.
fn trust_key(
    kind: TrustKind,
    target: Option<String>,
    project: Option<PathBuf>,
    cwd: &Path,
) -> Result<(Option<PathBuf>, String), String> {
    let project_root = || {
        let root = project.clone().unwrap_or_else(|| cwd.to_path_buf());
        fs::canonicalize(&root).unwrap_or(root)
    };
    if TrustKind::VENDOR_CLIS.contains(&kind) {
        return match target {
            None => Ok((Some(project_root()), cli_settings::TRUST_PATH.to_owned())),
            Some(target) => Err(format!(
                "{0} approvals take no path (got '{target}'); they cover all that the project sets for {0}",
                kind.as_str()
            )),
        };
    }
    match (kind.project_file(), kind, target) {
        (Some(file), _, None) => Ok((Some(project_root()), file.to_owned())),
        (Some(file), _, Some(target)) => Err(format!(
            "{} approvals take no path (got '{target}'); they cover <project>/{file}",
            kind.as_str()
        )),
        (None, TrustKind::Mcp, Some(name)) => Ok((Some(project_root()), name)),
        (None, TrustKind::Mcp, None) => Err("mcp approvals need a server name".to_owned()),
        (None, _, Some(path)) if project.is_none() => {
            let path = cwd.join(path);
            let path = fs::canonicalize(&path).unwrap_or(path);
            Ok((None, path.to_string_lossy().into_owned()))
        }
        (None, _, Some(_)) => {
            Err("skill approvals are bound to the file path, not a project".to_owned())
        }
        (None, _, None) => Err("skill approvals need a file path".to_owned()),
    }
}

fn printable_path(path: &Path) -> String {
    trust::printable(&path.to_string_lossy())
}

fn describe_trust_entry(entry: &TrustEntry) -> String {
    let path = trust::printable(&entry.path);
    match &entry.project {
        Some(project) => {
            let project = trust::printable(project);
            format!("{} {path} in {project}", entry.kind.as_str())
        }
        None => format!("{} {path}", entry.kind.as_str()),
    }
}

/// Keeps `dingo trust <action>` the user's decision; see [`trust::inside_run`].
fn refuse_inside_run(action: &str) -> Result<(), String> {
    if !trust::inside_run() {
        return Ok(());
    }
    Err(format!(
        "`dingo trust {action}` is refused inside a Dingo run: only the user may do this, in a terminal of their own"
    ))
}

fn handle_trust(cwd: &Path, data_dir: &Path, action: TrustAction) -> Result<ExitCode, String> {
    match action {
        TrustAction::List { json } => {
            let entries = trust::load_trust_entries(data_dir).map_err(|e| e.to_string())?;
            if json {
                let payload = serde_json::json!({
                    "count": entries.len(),
                    "entries": entries,
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?
                );
                return Ok(exit_code(EXIT_OK));
            }
            if entries.is_empty() {
                println!("No trust approvals recorded in {}.", data_dir.display());
                return Ok(exit_code(EXIT_OK));
            }
            for entry in entries {
                let label = entry
                    .label
                    .as_deref()
                    .map(|label| format!("  # {label}"))
                    .unwrap_or_default();
                println!(
                    "{}  {}{}",
                    short_sha(&entry.sha256),
                    describe_trust_entry(&entry),
                    label
                );
            }
            Ok(exit_code(EXIT_OK))
        }
        TrustAction::Approve {
            kind,
            target,
            project,
            label,
        } => {
            refuse_inside_run("approve")?;
            let kind = parse_trust_kind(&kind)?;
            let (project, path) = trust_key(kind, target, project, cwd)?;
            let mut not_covered =
                "the contents of scripts and programs these commands start. They can change without a new approval."
                    .to_owned();
            // The lines shown come from the same read that is approved.
            let (covered, entry) = match (kind, project) {
                (kind, Some(project)) if kind.project_file().is_some() => {
                    let file = project.join(&path);
                    let name = printable_path(&file);
                    let content =
                        fs::read(&file).map_err(|e| format!("cannot approve {name}: {e}"))?;
                    let covered = trust::describe_project_file(&content)
                        .map_err(|e| format!("cannot approve {name}: {e}"))?;
                    let entry = trust::approve_trust(
                        data_dir,
                        kind,
                        Some(&project),
                        &path,
                        &content,
                        label,
                        now_ms(),
                    );
                    (covered, entry.map_err(|e| e.to_string())?)
                }
                (kind, Some(project)) if TrustKind::VENDOR_CLIS.contains(&kind) => {
                    let (cli, name) = (kind.as_str(), printable_path(&project));
                    let settings = cli_settings::RepoSettings::read(kind, &project)
                        .map_err(|e| format!("cannot approve {}", trust::printable(&e)))?;
                    if settings.is_empty() {
                        return Err(format!(
                            "{name} sets nothing for {cli} that needs an approval"
                        ));
                    }
                    not_covered = format!(
                        "{} Markdown file(s) in these folders that hold only text, and files that are not listed, such as scripts elsewhere that a listed one starts. They can change without a new approval.",
                        settings.plain_files
                    );
                    let entry = trust::approve_trust(
                        data_dir,
                        kind,
                        Some(&project),
                        &path,
                        &settings.approval_content(),
                        label,
                        now_ms(),
                    );
                    (settings.describe(), entry.map_err(|e| e.to_string())?)
                }
                (TrustKind::Mcp, Some(project)) => {
                    let cfg = dingo_core::mcp::find_server(&project, &path)
                        .map_err(|e| format!("{e} in {}", printable_path(&project)))?;
                    if !cfg.from_repo {
                        return Err(format!(
                            "MCP server '{path}' comes from your user config, not {}; it needs no approval",
                            printable_path(&project)
                        ));
                    }
                    let covered =
                        dingo_core::mcp::describe_server(&cfg).map_err(|e| e.to_string())?;
                    let entry =
                        dingo_core::mcp::trust_repo_server(data_dir, &project, &path, &cfg, label)
                            .map_err(|e| e.to_string())?;
                    (covered, entry)
                }
                (_, project) => {
                    let content = fs::read(&path)
                        .map_err(|e| format!("cannot read {path} for trust approval: {e}"))?;
                    let covered = vec![format!(
                        "{} line(s) of instructions",
                        String::from_utf8_lossy(&content).lines().count()
                    )];
                    let entry = trust::approve_trust(
                        data_dir,
                        kind,
                        project.as_deref(),
                        &path,
                        &content,
                        label,
                        now_ms(),
                    );
                    (covered, entry.map_err(|e| e.to_string())?)
                }
            };
            println!(
                "approved {} ({}), which covers:",
                describe_trust_entry(&entry),
                short_sha(&entry.sha256)
            );
            for line in covered {
                println!("  {line}");
            }
            if !matches!(
                kind,
                TrustKind::Skill | TrustKind::Permissions | TrustKind::Schedules
            ) {
                println!("Not covered: {not_covered}");
            }
            let target =
                matches!(kind, TrustKind::Mcp | TrustKind::Skill).then_some(entry.path.as_str());
            println!(
                "Not what you reviewed? Run `{}` from {}.",
                trust::trust_command(data_dir, "revoke", kind, target),
                trust::printable(entry.project.as_deref().unwrap_or("any directory"))
            );
            Ok(exit_code(EXIT_OK))
        }
        TrustAction::Revoke {
            kind,
            target,
            project,
        } => {
            // A revoked hook no longer runs, and it may be there to stop the agent.
            refuse_inside_run("revoke")?;
            let kind = parse_trust_kind(&kind)?;
            let (project, path) = trust_key(kind, target, project, cwd)?;
            let what = match &project {
                Some(project) => {
                    let (path, project) = (trust::printable(&path), printable_path(project));
                    format!("{} {path} in {project}", kind.as_str())
                }
                None => format!("{} {}", kind.as_str(), trust::printable(&path)),
            };
            if !trust::revoke_trust(data_dir, kind, project.as_deref(), &path)
                .map_err(|e| e.to_string())?
            {
                return Err(format!("no trust entry for {what}"));
            }
            println!("revoked {what}");
            Ok(exit_code(EXIT_OK))
        }
    }
}

/// Resolves the project root a permission rule is scoped to.
fn resolve_rule_project(project: Option<PathBuf>, cwd: &Path) -> String {
    let raw = project.unwrap_or_else(|| cwd.to_path_buf());
    let resolved = fs::canonicalize(&raw).unwrap_or(raw);
    resolved.to_string_lossy().into_owned()
}

fn remember_rule(
    cwd: &Path,
    data_dir: &Path,
    effect: RuleEffect,
    action: String,
    resource_glob: String,
    project: Option<PathBuf>,
    note: Option<String>,
) -> Result<ExitCode, String> {
    let action = action.trim();
    let resource_glob = resource_glob.trim();
    if action.is_empty() || resource_glob.is_empty() {
        return Err("permission action and resource glob must not be empty".to_owned());
    }
    let project_root = resolve_rule_project(project, cwd);
    let rule = perm_store::approve_and_remember(
        data_dir,
        &project_root,
        action,
        resource_glob,
        effect,
        note,
        now_ms(),
    )
    .map_err(|e| e.to_string())?;
    println!(
        "{} {} {} (rule {}, project {})",
        rule_effect_label(rule.effect),
        rule.action,
        rule.resource_glob,
        rule.id,
        rule.project_root
    );
    Ok(exit_code(EXIT_OK))
}

fn handle_perm(cwd: &Path, data_dir: &Path, action: PermAction) -> Result<ExitCode, String> {
    match action {
        PermAction::List { json } => {
            let rules = perm_store::load_rules(data_dir).map_err(|e| e.to_string())?;
            if json {
                let payload = serde_json::json!({
                    "count": rules.len(),
                    "rules": rules,
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?
                );
                return Ok(exit_code(EXIT_OK));
            }
            if rules.is_empty() {
                println!("No remembered permission rules in {}.", data_dir.display());
                return Ok(exit_code(EXIT_OK));
            }
            for rule in rules {
                let note = rule
                    .note
                    .as_deref()
                    .map(|note| format!("  # {note}"))
                    .unwrap_or_default();
                println!(
                    "{:<8} {:<40} {:<12} {}{}",
                    rule_effect_label(rule.effect),
                    rule.project_root,
                    rule.action,
                    rule.resource_glob,
                    note
                );
                println!("         id: {}", rule.id);
            }
            Ok(exit_code(EXIT_OK))
        }
        PermAction::Allow {
            action,
            resource_glob,
            project,
            note,
        } => remember_rule(
            cwd,
            data_dir,
            RuleEffect::Allow,
            action,
            resource_glob,
            project,
            note,
        ),
        PermAction::Deny {
            action,
            resource_glob,
            project,
            note,
        } => remember_rule(
            cwd,
            data_dir,
            RuleEffect::Deny,
            action,
            resource_glob,
            project,
            note,
        ),
        PermAction::Revoke { rule_id } => {
            if !perm_store::revoke_rule(data_dir, &rule_id).map_err(|e| e.to_string())? {
                return Err(format!("no permission rule with id '{rule_id}'"));
            }
            println!("revoked permission rule {rule_id}");
            Ok(exit_code(EXIT_OK))
        }
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_daemon_that_ends_early_is_reported_with_its_own_words() {
        let log = env::temp_dir().join(format!("dingo-start-{}.log", uuid::Uuid::new_v4()));
        let start = |command: &str| {
            dingo_core::process::shell_command(command)
                .stderr(fs::File::create(&log).expect("log"))
                .spawn()
                .expect("spawn")
        };
        let limit = Duration::from_secs(60);
        let began = Instant::now();
        let mut failing = start("echo error: the disk is full 1>&2");
        let err = wait_for_daemon(&mut failing, &log, limit, || false).unwrap_err();
        assert_eq!(
            err,
            "the Dingo daemon ended while it was starting: the disk is full"
        );
        assert!(began.elapsed() < limit, "waited for a process that is gone");

        let mut silent = start("exit 3");
        let err = wait_for_daemon(&mut silent, &log, limit, || false).unwrap_err();
        assert!(err.contains("3") && err.contains("`dingo serve`"), "{err}");

        // Another daemon was faster, so this one ended.
        let mut late = start("exit 1");
        late.wait().expect("ended");
        assert_eq!(wait_for_daemon(&mut late, &log, limit, || true), Ok(()));

        let _ = fs::remove_file(&log);
    }

    #[test]
    fn classify_daemon_reply_detects_current_stale_and_legacy() {
        let version = |build: &str| {
            Some(ServerMessage::Version {
                build_id: build.to_owned(),
                pid: 42,
                active_runs: 0,
                protocol_version: 0,
            })
        };
        assert_eq!(
            classify_daemon_reply(version("b1"), "b1"),
            DaemonBuild::Current
        );
        assert_eq!(
            classify_daemon_reply(version("b0"), "b1"),
            DaemonBuild::Stale {
                pid: 42,
                active_runs: 0
            }
        );
        let legacy = Some(ServerMessage::Error {
            message: "invalid request JSON: unknown variant `version`".to_owned(),
        });
        assert_eq!(classify_daemon_reply(legacy, "b1"), DaemonBuild::Legacy);
        assert_eq!(classify_daemon_reply(None, "b1"), DaemonBuild::Unreachable);
    }

    use super::*;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(prefix: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
            fs::create_dir_all(&path).expect("create temp test dir");
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn parses_role_soul_and_dispatch_soul_cli_args() {
        let cli = Cli::try_parse_from([
            "dingo",
            "roles",
            "create",
            "visual-designer",
            "--description",
            "Visual UI specialist",
            "--instructions",
            "Polish the interface.",
            "--model",
            "claude-sonnet-5-5",
            "--skills",
            "impeccable,frontend-design",
            "--soul",
            "mentor",
            "--permission",
            "read-only",
        ])
        .expect("parse roles create");
        match cli.command {
            Some(Commands::Roles {
                command: Some(RolesCommand::Create(args)),
                ..
            }) => {
                assert_eq!(args.name, "visual-designer");
                assert_eq!(args.model.as_deref(), Some("claude-sonnet-5-5"));
                assert_eq!(args.skills, vec!["impeccable", "frontend-design"]);
                assert_eq!(args.soul.as_deref(), Some("mentor"));
                assert_eq!(args.permission, Some(RolePermissionProfile::ReadOnly));
                assert_eq!(args.instructions.as_deref(), Some("Polish the interface."));
            }
            other => panic!("unexpected roles create parse: {other:?}"),
        }

        let cli = Cli::try_parse_from([
            "dingo",
            "roles",
            "edit",
            "visual-designer",
            "--soul",
            "bold",
            "--permission",
            "write",
        ])
        .expect("parse roles edit");
        match cli.command {
            Some(Commands::Roles {
                command: Some(RolesCommand::Edit(args)),
                ..
            }) => {
                assert_eq!(args.name, "visual-designer");
                assert_eq!(args.soul.as_deref(), Some("bold"));
                assert_eq!(args.permission, Some(RolePermissionProfile::Write));
            }
            other => panic!("unexpected roles edit parse: {other:?}"),
        }

        let cli = Cli::try_parse_from(["dingo", "roles", "delete", "visual-designer"])
            .expect("parse roles delete");
        assert!(matches!(
            cli.command,
            Some(Commands::Roles {
                command: Some(RolesCommand::Delete { ref name, .. }),
                ..
            }) if name == "visual-designer"
        ));

        let cli = Cli::try_parse_from([
            "dingo",
            "souls",
            "create",
            "visual-designer",
            "--label",
            "Visual Designer",
            "--tagline",
            "Pixel-tight UI",
            "--triggers",
            "ui polish,tasarım cila",
            "--effort",
            "medium",
            "--risk",
            "bold",
            "--instructions",
            "Polish layout and contrast.",
        ])
        .expect("parse souls create");
        match cli.command {
            Some(Commands::Souls {
                command: Some(SoulsCommand::Create { name, triggers, .. }),
                ..
            }) => {
                assert_eq!(name, "visual-designer");
                assert_eq!(triggers, vec!["ui polish", "tasarım cila"]);
            }
            other => panic!("unexpected souls create parse: {other:?}"),
        }

        let cli = Cli::try_parse_from([
            "dingo",
            "dispatch",
            "--role",
            "visual-designer",
            "--soul",
            "mentor",
            "--wait",
            "polish the UI",
        ])
        .expect("parse dispatch soul");
        match cli.command {
            Some(Commands::Dispatch {
                prompt,
                role,
                soul,
                wait,
                ..
            }) => {
                assert_eq!(prompt, "polish the UI");
                assert_eq!(role.as_deref(), Some("visual-designer"));
                assert_eq!(soul.as_deref(), Some("mentor"));
                assert!(wait);
            }
            other => panic!("unexpected dispatch parse: {other:?}"),
        }
    }

    #[test]
    fn roles_and_souls_cli_commands_create_edit_delete_and_validate() {
        let dir = TestDir::new("dingo-cli-role-soul");
        let cwd = dir.0.as_path();

        let _ = handle_roles(
            cwd,
            Some(RolesCommand::Create(RoleMutationArgs {
                name: "visual-designer".into(),
                description: Some("Visual UI specialist".into()),
                instructions: Some("Polish layout and contrast.".into()),
                provider: None,
                model: Some("claude-sonnet-5-5".into()),
                skills: vec!["impeccable".into(), "frontend-design".into()],
                soul: Some("mentor".into()),
                permission: Some(RolePermissionProfile::ReadOnly),
                global: false,
                force: false,
                json: false,
            })),
            false,
        )
        .expect("create role");
        let role_path = cwd.join(".dingo/roles/visual-designer.md");
        let raw = fs::read_to_string(&role_path).expect("role markdown");
        assert!(raw.contains("skills: [impeccable, frontend-design]"));
        assert!(raw.contains("default_soul: mentor"));
        assert!(raw.contains("permission: read-only"));

        let duplicate = RoleMutationArgs {
            name: "visual-designer".into(),
            description: None,
            instructions: None,
            provider: None,
            model: None,
            skills: vec![],
            soul: None,
            permission: None,
            global: false,
            force: false,
            json: false,
        };
        let err = handle_roles(cwd, Some(RolesCommand::Create(duplicate)), false)
            .expect_err("duplicate create must fail");
        assert!(err.contains("already exists"));

        let _ = handle_roles(
            cwd,
            Some(RolesCommand::Edit(RoleMutationArgs {
                name: "visual-designer".into(),
                description: Some("Updated visual role".into()),
                instructions: None,
                provider: None,
                model: None,
                skills: vec![],
                soul: Some("bold".into()),
                permission: Some(RolePermissionProfile::Write),
                global: false,
                force: false,
                json: false,
            })),
            false,
        )
        .expect("edit role");
        let raw = fs::read_to_string(&role_path).expect("edited role markdown");
        assert!(raw.contains("description: Updated visual role"));
        assert!(raw.contains("Polish layout and contrast."));
        assert!(raw.contains("skills: [impeccable, frontend-design]"));
        assert!(raw.contains("default_soul: bold"));
        assert!(raw.contains("permission: write"));

        let _ = handle_roles(
            cwd,
            Some(RolesCommand::Delete {
                name: "visual-designer".into(),
                global: false,
                json: false,
            }),
            false,
        )
        .expect("delete role");
        assert!(!role_path.exists());
        assert!(handle_roles(
            cwd,
            Some(RolesCommand::Delete {
                name: "visual-designer".into(),
                global: false,
                json: false,
            }),
            false,
        )
        .is_err());

        let _ = handle_souls(
            cwd,
            Some(SoulsCommand::Create {
                name: "visual-designer".into(),
                label: Some("Visual Designer".into()),
                tagline: Some("Pixel-tight UI".into()),
                triggers: vec!["ui polish".into(), "tasarım cila".into()],
                effort: Some("medium".into()),
                risk: Some("bold".into()),
                instructions: Some("Polish layout and contrast.".into()),
                global: false,
                force: false,
                json: false,
            }),
            false,
        )
        .expect("create soul");
        let soul_path = cwd.join(".dingo/souls/visual-designer.md");
        let raw = fs::read_to_string(&soul_path).expect("soul markdown");
        assert!(raw.contains("label: Visual Designer"));
        assert!(raw.contains("risk: bold"));
        let souls = discover_souls(cwd);
        let soul = souls
            .iter()
            .find(|soul| soul.name == "visual-designer")
            .expect("soul discovered");
        assert_eq!(soul.source, "project");
        assert_eq!(soul.risk, SoulRisk::Bold);
    }

    #[test]
    fn dispatch_rejects_missing_role_and_soul_names() {
        let dir = TestDir::new("dingo-cli-dispatch-validate");
        let cwd = dir.0.as_path();
        let data_dir = cwd.join("data");
        fs::create_dir_all(&data_dir).unwrap();

        let err = handle_dispatch_with_soul(
            cwd,
            &data_dir,
            "do work".into(),
            None,
            None,
            None,
            Some("missing-role".into()),
            None,
            false,
            false,
            false,
        )
        .expect_err("missing role must fail");
        assert!(err.contains("role 'missing-role' not found"));

        let err = handle_dispatch_with_soul(
            cwd,
            &data_dir,
            "do work".into(),
            None,
            None,
            None,
            Some("hunter".into()),
            Some("missing-soul".into()),
            false,
            false,
            false,
        )
        .expect_err("missing soul must fail");
        assert!(err.contains("soul 'missing-soul' not found"));

        let roles_dir = cwd.join(".dingo/roles");
        fs::create_dir_all(&roles_dir).unwrap();
        fs::write(
            roles_dir.join("designer.md"),
            "---\nname: designer\ndescription: UI\ndefault_soul: ghost\n---\nPolish UI.\n",
        )
        .unwrap();
        let err = handle_dispatch_with_soul(
            cwd,
            &data_dir,
            "do work".into(),
            None,
            None,
            None,
            Some("designer".into()),
            None,
            false,
            false,
            false,
        )
        .expect_err("missing default soul must fail");
        assert!(err.contains("soul 'ghost' not found"));
    }

    #[test]
    fn parses_phase4e_cli_subcommands() {
        let cli = Cli::try_parse_from(["dingo", "roles"]).expect("parse roles");
        assert!(matches!(cli.command, Some(Commands::Roles { .. })));

        let cli = Cli::try_parse_from(["dingo", "search", "theme", "--limit", "5"])
            .expect("parse search");
        assert!(matches!(
            cli.command,
            Some(Commands::Search { limit: 5, .. })
        ));

        let cli = Cli::try_parse_from(["dingo", "fork", "abc123", "--prompt", "new branch"])
            .expect("parse fork");
        assert!(matches!(cli.command, Some(Commands::Fork { .. })));

        let cli = Cli::try_parse_from(["dingo", "logs", "abc123", "--json"]).expect("parse logs");
        assert!(matches!(
            cli.command,
            Some(Commands::Logs { json: true, .. })
        ));

        let cli = Cli::try_parse_from(["dingo", "gc", "--keep", "10", "--yes"]).expect("parse gc");
        assert!(matches!(
            cli.command,
            Some(Commands::Gc {
                keep: 10,
                yes: true,
                ..
            })
        ));

        let cli = Cli::try_parse_from(["dingo", "delete", "Atlas", "--yes"]).expect("parse delete");
        assert!(matches!(
            cli.command,
            Some(Commands::Delete {
                ref run_id,
                yes: true,
                force: false,
                ..
            }) if run_id == "Atlas"
        ));

        let cli = Cli::try_parse_from(["dingo", "run", "--no-tui"]).expect("parse stdin run");
        assert!(matches!(
            cli.command,
            Some(Commands::Run {
                prompt: None,
                no_tui: true,
                ..
            })
        ));

        let cli = Cli::try_parse_from(["dingo", "workflows"]).expect("parse workflows");
        assert!(matches!(cli.command, Some(Commands::Workflows { .. })));

        let cli = Cli::try_parse_from(["dingo", "workflow", "--name", "egm", "add auth"])
            .expect("parse workflow");
        assert!(matches!(cli.command, Some(Commands::Workflow { .. })));

        let cli = Cli::try_parse_from([
            "dingo",
            "goal",
            "--verify",
            "cargo test",
            "--max-iter",
            "4",
            "--provider",
            "opencode",
            "--model",
            "opencode-go/deepseek-v4.1-flash",
            "finish auth",
        ])
        .expect("parse goal");
        assert!(matches!(
            cli.command,
            Some(Commands::Goal {
                max_iter: 4,
                verify: Some(_),
                allow_no_verify: false,
                provider: Some(ProviderId::OPENCODE),
                model: Some(_),
                ..
            })
        ));

        let cli = Cli::try_parse_from(["dingo", "goal", "--allow-no-verify", "tidy docs"])
            .expect("parse goal allow-no-verify");
        assert!(matches!(
            cli.command,
            Some(Commands::Goal {
                allow_no_verify: true,
                verify: None,
                ..
            })
        ));

        let cli = Cli::try_parse_from(["dingo", "init", "--with-docs"]).expect("parse init docs");
        assert!(matches!(
            cli.command,
            Some(Commands::Init {
                with_docs: true,
                ..
            })
        ));

        let cli = Cli::try_parse_from(["dingo", "memory", "search", "oauth", "--limit", "5"])
            .expect("parse memory search");
        assert!(matches!(
            cli.command,
            Some(Commands::Memory {
                action: MemoryAction::Search { limit: 5, .. }
            })
        ));

        let cli =
            Cli::try_parse_from(["dingo", "docs", "init", "--wiki-dir", "wiki"]).expect("docs");
        assert!(matches!(
            cli.command,
            Some(Commands::Docs {
                action: DocsAction::Init { .. }
            })
        ));

        let cli = Cli::try_parse_from(["dingo", "docs", "check"]).expect("docs check");
        assert!(matches!(
            cli.command,
            Some(Commands::Docs {
                action: DocsAction::Check { .. }
            })
        ));

        let cli = Cli::try_parse_from(["dingo", "docs", "hook", "--trigger", "post-commit"])
            .expect("docs hook");
        assert!(matches!(
            cli.command,
            Some(Commands::Docs {
                action: DocsAction::Hook { .. }
            })
        ));

        let cli = Cli::try_parse_from(["dingo", "docs", "resolve"]).expect("docs resolve");
        assert!(matches!(
            cli.command,
            Some(Commands::Docs {
                action: DocsAction::Resolve { .. }
            })
        ));

        let cli = Cli::try_parse_from(["dingo", "quota", "--json"]).expect("quota json");
        assert!(matches!(cli.command, Some(Commands::Quota { json: true })));

        let cli =
            Cli::try_parse_from(["dingo", "models", "--backend", "gemini"]).expect("models gemini");
        assert!(matches!(
            cli.command,
            Some(Commands::Models {
                backend: Some(ProviderId::ANTIGRAVITY),
                ..
            })
        ));
    }

    #[test]
    fn parses_json_flags_on_key_commands() {
        let cli = Cli::try_parse_from(["dingo", "status", "--json"]).expect("status json");
        assert!(matches!(
            cli.command,
            Some(Commands::Status { json: true, .. })
        ));

        let cli = Cli::try_parse_from(["dingo", "search", "theme", "--json"]).expect("search json");
        assert!(matches!(
            cli.command,
            Some(Commands::Search { json: true, .. })
        ));

        let cli = Cli::try_parse_from(["dingo", "models", "--json"]).expect("models json");
        assert!(matches!(
            cli.command,
            Some(Commands::Models { json: true, .. })
        ));

        let cli = Cli::try_parse_from(["dingo", "merge", "abc123", "--json"]).expect("merge json");
        assert!(matches!(
            cli.command,
            Some(Commands::Merge { json: true, .. })
        ));

        let cli = Cli::try_parse_from(["dingo", "workflow", "task", "--json"]).expect("wf json");
        assert!(matches!(
            cli.command,
            Some(Commands::Workflow { json: true, .. })
        ));

        let cli = Cli::try_parse_from(["dingo", "goal", "task", "--json"]).expect("goal json");
        assert!(matches!(
            cli.command,
            Some(Commands::Goal { json: true, .. })
        ));

        let cli = Cli::try_parse_from(["dingo", "logs", "abc123", "-f", "--json"])
            .expect("logs follow json");
        assert!(matches!(
            cli.command,
            Some(Commands::Logs {
                json: true,
                follow: true,
                ..
            })
        ));
    }

    #[test]
    fn progress_and_stored_event_envelopes_have_required_fields() {
        let progress = RunProgress::RunStarted {
            run_id: "run-1".to_owned(),
            parent_run_id: None,
            role_name: "hunter".to_owned(),
            provider: ProviderId::OPENCODE,
            watchdog: None,
            prompt: "do work".to_owned(),
            name: Some("Atlas".to_owned()),
            exec_dir: Some(std::path::PathBuf::from("/tmp/wt/run-1")),
            worktree_path: Some(std::path::PathBuf::from("/tmp/wt/run-1")),
        };
        let envelope = progress_envelope("run-1", 1, &progress);
        assert_eq!(envelope["type"], "run_started");
        assert_eq!(envelope["run_id"], "run-1");
        assert_eq!(envelope["role"], "hunter");
        assert_eq!(envelope["seq"], 1);
        assert!(envelope["timestamp_ms"].as_i64().is_some());
        assert_eq!(envelope["payload"]["exec_dir"], "/tmp/wt/run-1");
        assert_eq!(envelope["payload"]["worktree_path"], "/tmp/wt/run-1");

        let event = RunProgress::Agent {
            role: "watchdog".to_owned(),
            event: AgentEvent::TextDelta {
                text: "hello".to_owned(),
            },
        };
        let envelope = progress_envelope("run-1", 2, &event);
        assert_eq!(envelope["type"], "event");
        assert_eq!(envelope["role"], "watchdog");
        assert_eq!(envelope["seq"], 2);
        assert_eq!(envelope["event"]["type"], "text_delta");

        let stored = StoredEvent {
            seq: 7,
            role: "hunter".to_owned(),
            event: AgentEvent::TextDelta {
                text: "chunk".to_owned(),
            },
            created_at_ms: 1234,
        };
        let value = stored_event_json("run-2", &stored);
        assert_eq!(value["run_id"], "run-2");
        assert_eq!(value["seq"], 7);
        assert_eq!(value["role"], "hunter");
        assert_eq!(value["timestamp_ms"], 1234);
        assert_eq!(value["event"]["type"], "text_delta");
    }

    fn test_run_record(id: &str, status: RunStatus) -> RunRecord {
        RunRecord {
            routing: None,
            bot_id: None,
            bot_revision_id: None,
            project_id: None,
            trigger: None,
            id: id.to_owned(),
            parent_run_id: None,
            role_name: "hunter".to_owned(),
            project_root: std::path::PathBuf::from("/tmp/project"),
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
            updated_at_ms: 2,
            summary: None,
            error: None,
            worktree_path: Some(std::path::PathBuf::from("/tmp/project/.wt")),
            branch_name: Some(format!("dingo/{id}")),
            base_branch: Some("main".to_owned()),
            name: None,
        }
    }

    fn sweep_item(run_id: &str, blocked: Option<&str>) -> SweepItem {
        SweepItem {
            run_id: run_id.to_owned(),
            project_root: std::path::PathBuf::from("/tmp/project"),
            worktree_path: std::path::PathBuf::from("/tmp/project/.wt"),
            branch_name: format!("dingo/{run_id}"),
            base_branch: None,
            blocked: blocked.map(str::to_owned),
        }
    }

    #[test]
    fn status_says_why_a_run_broke_off() {
        use dingo_core::store::ends::{RunEnd, StoppedBy};
        let mut end = RunEnd {
            at_ms: 0,
            exit_code: Some(3),
            signal: None,
            last_error: Some("starting\nno network".to_owned()),
            stopped_by: StoppedBy::Unknown,
        };
        let line = end_line(&end);
        assert!(line.contains("exit code 3"), "{line}");
        assert!(line.ends_with("Last error: no network"), "{line}");
        end.exit_code = None;
        end.signal = Some(9);
        assert!(end_line(&end).contains("Signal 9."));
        end.last_error = None;
        end.signal = None;
        assert!(end_line(&end).contains("The reason is not known."));
    }

    #[test]
    fn gc_keeps_run_records_whose_worktree_holds_unmerged_work() {
        let runs = vec![
            test_run_record("r1", RunStatus::Completed),
            test_run_record("r2", RunStatus::Failed),
            test_run_record("r3", RunStatus::Completed),
            test_run_record("r4", RunStatus::Cancelled),
            test_run_record("r5", RunStatus::Running),
        ];
        let sweep = vec![
            sweep_item("r1", None),
            sweep_item("r2", Some("branch has unmerged commits")),
        ];

        let (deletable, kept) = partition_gc_candidates(&runs, &sweep, 0);
        let deletable_ids: Vec<&str> = deletable.iter().map(|r| r.id.as_str()).collect();
        let kept_ids: Vec<&str> = kept.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(deletable_ids, ["r1", "r3", "r4"]);
        assert_eq!(kept_ids, ["r2"]);

        // The newest `keep` runs are never candidates, blocked or not.
        let (deletable, kept) = partition_gc_candidates(&runs, &sweep, 2);
        let deletable_ids: Vec<&str> = deletable.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(deletable_ids, ["r3", "r4"]);
        assert!(kept.is_empty());
    }

    /// A merged, clean worktree at `<root>/wt` on `dingo/shared`, and a store next to it.
    fn sweepable_worktree(root: &Path) -> (SqliteStore, RunRecord) {
        let repo = root.join("repo");
        fs::create_dir_all(&repo).expect("create repo");
        let who = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
        for args in [
            &["init", "-q", "-b", "main"][..],
            &[&who[..], &["commit", "-q", "--allow-empty", "-m", "init"]].concat(),
            &["worktree", "add", "-q", "-b", "dingo/shared", "../wt"],
        ] {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?}");
        }
        let mut owner = test_run_record("owner", RunStatus::Completed);
        owner.project_root = repo;
        owner.worktree_path = Some(root.join("wt"));
        owner.branch_name = Some("dingo/shared".to_owned());
        owner.base_branch = Some("main".to_owned());
        let store = SqliteStore::open(&root.join("data/state.db")).expect("open store");
        (store, owner)
    }

    #[test]
    fn gc_deletes_the_parts_of_a_meeting_that_was_never_sent_and_no_others() {
        let data = env::temp_dir().join(format!("dg-gc-parts-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&data).expect("create data");
        let store = SqliteStore::open(&data.join("state.db")).expect("open store");
        let now = std::time::SystemTime::now();
        let part = |folder: &str, age_days: u64| {
            let folder = data.join("attachments").join(folder);
            fs::create_dir_all(&folder).expect("create folder");
            let path = folder.join("part.md");
            let file = fs::File::create(&path).expect("write part");
            let age = std::time::Duration::from_secs(age_days * 24 * 60 * 60);
            file.set_modified(now - age).expect("set age");
            path
        };
        let [running, unsent, recent] = [(); 3].map(|()| uuid::Uuid::new_v4().to_string());
        store
            .insert_run(&test_run_record(&running, RunStatus::Running))
            .expect("insert run");
        let (of_running, unsent) = (part(&running, 30), part(&unsent, 8));
        let (recent, picture) = (part(&recent, 1), part("draft", 8));
        let unknown = part("somebody-elses-folder", 30);

        let _ = handle_gc(&data, 0, true, true).expect("gc");

        assert!(of_running.exists(), "a running session lost its parts");
        assert!(!unsent.parent().expect("folder").exists());
        assert!(!picture.exists());
        assert!(recent.exists() && unknown.exists());
        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn gc_keeps_a_worktree_shared_with_a_run_it_did_not_list() {
        let root = env::temp_dir().join(format!("dg-gc-old-{}", uuid::Uuid::new_v4()));
        let (store, owner) = sweepable_worktree(&root);
        let mut oldest = owner.clone();
        oldest.id = "oldest".to_owned();
        store.insert_run(&oldest).expect("insert oldest");
        let mut newest = owner.clone();
        newest.created_at_ms += 1;
        store.insert_run(&newest).expect("insert newest");

        // `gc` reads the latest runs only; the older one still uses the worktree.
        let listed = store.list_runs(1).expect("list runs");
        assert_eq!(listed[0].id, "owner");
        let sweep = plan_worktree_sweep(&store, &listed).expect("plan");
        assert!(sweep.is_empty(), "{:?}", sweep_json(&sweep));

        store.delete_run("oldest").expect("delete oldest");
        let sweep = plan_worktree_sweep(&store, &listed).expect("plan");
        assert_eq!(sweep_json(&sweep)[0]["action"], "remove");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn gc_keeps_a_session_while_a_child_works_in_its_worktree() {
        let root = env::temp_dir().join(format!("dg-gc-child-{}", uuid::Uuid::new_v4()));
        let (store, owner) = sweepable_worktree(&root);
        store.insert_run(&owner).expect("insert owner");
        let mut child = test_run_record("child", RunStatus::Queued);
        child.parent_run_id = Some("owner".to_owned());
        store.insert_run(&child).expect("insert child");
        store
            .set_last_exec_dir("child", &root.join("wt"))
            .expect("child runs in the worktree");

        let _ = handle_gc(&root.join("data"), 0, true, true).expect("gc");
        assert!(root.join("wt").exists(), "the child lost its worktree");
        assert!(
            store.get_run("owner").expect("get").is_some(),
            "without its owner nothing would ever clean the worktree up"
        );
        store
            .transition_run_status("child", RunStatus::Cancelled, None, None)
            .expect("finish child");
        let _ = handle_gc(&root.join("data"), 0, true, true).expect("second gc");
        assert!(!root.join("wt").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn gc_keeps_the_worktree_of_a_run_that_waits() {
        let root = env::temp_dir().join(format!("dg-gc-wait-{}", uuid::Uuid::new_v4()));
        let (store, mut owner) = sweepable_worktree(&root);
        owner.status = RunStatus::Waiting;
        owner.waits_until_ms = Some(i64::MAX);
        store.insert_run(&owner).expect("insert owner");
        let _ = handle_gc(&root.join("data"), 0, true, true).expect("gc");
        assert!(root.join("wt").exists(), "it goes on in there");
        let kept = store.get_run("owner").expect("get").expect("kept");
        assert_eq!(kept.worktree_path, owner.worktree_path);

        store
            .transition_run_status("owner", RunStatus::Cancelled, None, None)
            .expect("stop");
        let _ = handle_gc(&root.join("data"), 0, true, true).expect("second gc");
        assert!(!root.join("wt").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn run_result_envelope_has_usage_and_exit_code() {
        let record = RunRecord {
            routing: None,
            bot_id: None,
            bot_revision_id: None,
            project_id: None,
            trigger: None,
            id: "run-3".to_owned(),
            parent_run_id: None,
            role_name: "hunter".to_owned(),
            project_root: std::path::PathBuf::from("/tmp/project"),
            prompt: "task".to_owned(),
            provider: ProviderId::OPENCODE,
            watchdog: None,
            status: RunStatus::Completed,
            merge_policy: MergePolicy::ManualApproval,
            input_tokens: 10,
            output_tokens: 20,
            cache_read_tokens: 3,
            cache_write_tokens: 4,
            session_id: None,
            compacted_context: None,
            context_used: None,
            end: None,
            waits_until_ms: None,
            created_at_ms: 1,
            updated_at_ms: 2,
            summary: None,
            error: None,
            worktree_path: None,
            branch_name: None,
            base_branch: None,
            name: None,
        };
        let verifications = vec![VerificationResult {
            command: "cargo test".to_owned(),
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
            passed: true,
            not_run: false,
        }];
        let value = run_result_json(
            &record,
            &verifications,
            &Ok(None),
            run_exit_code(&record, &verifications),
        );
        assert_eq!(value["type"], "run_result");
        assert_eq!(value.get("results"), None);
        assert_eq!(value["run_id"], "run-3");
        assert_eq!(value["status"], "completed");
        assert_eq!(value["usage"]["input_tokens"], 10);
        assert_eq!(value["usage"]["output_tokens"], 20);
        assert_eq!(value["usage"]["cache_read_tokens"], 3);
        assert_eq!(value["usage"]["cache_write_tokens"], 4);
        assert_eq!(value["verifications"].as_array().map(Vec::len), Some(1));
        assert_eq!(value["exit_code"], EXIT_OK);
    }

    #[test]
    fn maps_statuses_and_errors_to_documented_exit_codes() {
        assert_eq!(status_exit_code(RunStatus::Completed), EXIT_OK);
        assert_eq!(status_exit_code(RunStatus::ReadyForMerge), EXIT_OK);
        assert_eq!(status_exit_code(RunStatus::Failed), EXIT_ERROR);
        assert_eq!(status_exit_code(RunStatus::Cancelled), EXIT_CANCELLED);
        assert_eq!(status_exit_code(RunStatus::Waiting), EXIT_WAITING);

        assert_eq!(
            classify_error_message("merge conflict in file"),
            EXIT_CONFLICT_OR_BUSY
        );
        assert_eq!(
            classify_error_message("run is active (running)"),
            EXIT_CONFLICT_OR_BUSY
        );
        assert_eq!(classify_error_message("invalid argument"), EXIT_USAGE);
        assert_eq!(classify_error_message("timed out waiting"), EXIT_TIMEOUT);
        assert_eq!(
            classify_error_message("run cancelled by user"),
            EXIT_CANCELLED
        );
        assert_eq!(classify_error_message("adapter crashed"), EXIT_ERROR);
        assert_eq!(goal_exit_code(false, false), EXIT_VERIFY_OR_REVIEW_FAILED);
        assert_eq!(goal_exit_code(false, true), EXIT_CANCELLED);
        assert_eq!(goal_exit_code(true, false), EXIT_OK);
        assert_eq!(workflow_exit_code(false), EXIT_VERIFY_OR_REVIEW_FAILED);
    }

    #[test]
    fn client_and_server_envelope_req_id_round_trip() {
        let envelope = ClientEnvelope {
            req_id: Some("req-1".to_owned()),
            protocol_version: Some(PROTOCOL_VERSION),
            request: ClientRequest::Ping,
        };
        let line = serde_json::to_string(&envelope).expect("serialize client envelope");
        let parsed: ClientEnvelope = serde_json::from_str(&line).expect("parse client envelope");
        assert_eq!(parsed.req_id.as_deref(), Some("req-1"));
        assert_eq!(parsed.protocol_version, Some(PROTOCOL_VERSION));
        assert_eq!(parsed.request, ClientRequest::Ping);

        let reply = ServerEnvelope {
            req_id: Some("req-1".to_owned()),
            protocol_version: PROTOCOL_VERSION,
            schema_version: dingo_core::adapter::EVENT_SCHEMA_VERSION.to_owned(),
            message: ServerMessage::Started {
                run_id: "run-9".to_owned(),
            },
        };
        let line = serde_json::to_string(&reply).expect("serialize server envelope");
        let (req_id, message) = parse_server_line(&line).expect("parse server envelope");
        assert_eq!(req_id.as_deref(), Some("req-1"));
        assert!(matches!(message, ServerMessage::Started { run_id } if run_id == "run-9"));

        let legacy = serde_json::to_string(&ServerMessage::Pong).expect("serialize legacy");
        let (req_id, message) = parse_server_line(&legacy).expect("parse legacy server message");
        assert!(req_id.is_none());
        assert_eq!(message, ServerMessage::Pong);
    }

    #[test]
    fn parses_contribute_subcommands() {
        let cli = Cli::try_parse_from([
            "dingo",
            "contribute",
            "issue",
            "--title",
            "Crash",
            "--summary",
            "It broke",
            "--execute",
        ])
        .expect("contribute issue");
        match cli.command {
            Some(Commands::Contribute {
                action:
                    ContributeAction::Issue {
                        title,
                        diagnostics,
                        execute,
                        json,
                        ..
                    },
            }) => {
                assert_eq!(title, "Crash");
                assert_eq!(diagnostics, "");
                assert!(execute);
                assert!(!json);
            }
            other => panic!("unexpected: {other:?}"),
        }

        let cli =
            Cli::try_parse_from(["dingo", "contribute", "pr", "--json"]).expect("contribute pr");
        assert!(matches!(
            cli.command,
            Some(Commands::Contribute {
                action: ContributeAction::Pr {
                    execute: false,
                    json: true
                }
            })
        ));
        assert!(Cli::try_parse_from(["dingo", "contribute", "issue"]).is_err());
    }

    #[test]
    fn parses_notify_subcommands() {
        let cli = Cli::try_parse_from(["dingo", "notify", "status", "--json"]).expect("status");
        assert!(matches!(
            cli.command,
            Some(Commands::Notify {
                action: NotifyAction::Status { json: true }
            })
        ));

        let cli = Cli::try_parse_from(["dingo", "notify", "test"]).expect("test");
        match cli.command {
            Some(Commands::Notify {
                action: NotifyAction::Test { message, json },
            }) => {
                assert_eq!(message, "Test notification from Dingo");
                assert!(!json);
            }
            other => panic!("unexpected: {other:?}"),
        }

        let cli = Cli::try_parse_from([
            "dingo",
            "notify",
            "pair",
            "--user",
            "42",
            "--username",
            "ada",
        ])
        .expect("pair");
        match cli.command {
            Some(Commands::Notify {
                action: NotifyAction::Pair { user, username, .. },
            }) => {
                assert_eq!(user, 42);
                assert_eq!(username.as_deref(), Some("ada"));
            }
            other => panic!("unexpected: {other:?}"),
        }
        assert!(Cli::try_parse_from(["dingo", "notify", "pair"]).is_err());

        let cli = Cli::try_parse_from(["dingo", "notify", "approve", "ABCD-EFGH", "--json"])
            .expect("approve");
        match cli.command {
            Some(Commands::Notify {
                action: NotifyAction::Approve { code, json },
            }) => {
                assert_eq!(code, "ABCD-EFGH");
                assert!(json);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn parses_trust_and_perm_subcommands() {
        let cli = Cli::try_parse_from(["dingo", "trust", "list", "--json"]).expect("trust list");
        assert!(matches!(
            cli.command,
            Some(Commands::Trust {
                action: TrustAction::List { json: true }
            })
        ));

        let cli = Cli::try_parse_from([
            "dingo",
            "trust",
            "approve",
            "mcp",
            "github",
            "--project",
            "/tmp/proj",
            "--label",
            "project server",
        ])
        .expect("trust approve");
        match cli.command {
            Some(Commands::Trust {
                action:
                    TrustAction::Approve {
                        kind,
                        target,
                        project,
                        label,
                    },
            }) => {
                assert_eq!(kind, "mcp");
                assert_eq!(target.as_deref(), Some("github"));
                assert_eq!(project, Some(PathBuf::from("/tmp/proj")));
                assert_eq!(label.as_deref(), Some("project server"));
            }
            other => panic!("unexpected: {other:?}"),
        }

        let cli = Cli::try_parse_from(["dingo", "trust", "revoke", "skill", "s.md"])
            .expect("trust revoke");
        assert!(matches!(
            cli.command,
            Some(Commands::Trust {
                action: TrustAction::Revoke { .. }
            })
        ));
        assert!(Cli::try_parse_from(["dingo", "trust", "approve", "hook"]).is_ok());
        assert!(Cli::try_parse_from(["dingo", "trust", "approve"]).is_err());

        let cli = Cli::try_parse_from(["dingo", "perm", "list"]).expect("perm list");
        assert!(matches!(
            cli.command,
            Some(Commands::Perm {
                action: PermAction::List { json: false }
            })
        ));

        let cli = Cli::try_parse_from([
            "dingo",
            "perm",
            "allow",
            "bash",
            "cargo test*",
            "--project",
            "/tmp/proj",
            "--note",
            "tests are safe",
        ])
        .expect("perm allow");
        match cli.command {
            Some(Commands::Perm {
                action:
                    PermAction::Allow {
                        action,
                        resource_glob,
                        project,
                        note,
                    },
            }) => {
                assert_eq!(action, "bash");
                assert_eq!(resource_glob, "cargo test*");
                assert_eq!(project, Some(PathBuf::from("/tmp/proj")));
                assert_eq!(note.as_deref(), Some("tests are safe"));
            }
            other => panic!("unexpected: {other:?}"),
        }

        let cli =
            Cli::try_parse_from(["dingo", "perm", "deny", "*", "rm -rf /**"]).expect("perm deny");
        assert!(matches!(
            cli.command,
            Some(Commands::Perm {
                action: PermAction::Deny { .. }
            })
        ));

        let cli = Cli::try_parse_from(["dingo", "perm", "revoke", "rule-1"]).expect("perm revoke");
        match cli.command {
            Some(Commands::Perm {
                action: PermAction::Revoke { rule_id },
            }) => assert_eq!(rule_id, "rule-1"),
            other => panic!("unexpected: {other:?}"),
        }
    }

    fn trust_temp_dir(tag: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "dingo-cli-trust-{tag}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn approve(
        cwd: &Path,
        data_dir: &Path,
        kind: &str,
        target: Option<&str>,
    ) -> Result<(), String> {
        handle_trust(
            cwd,
            data_dir,
            TrustAction::Approve {
                kind: kind.to_owned(),
                target: target.map(str::to_owned),
                project: None,
                label: None,
            },
        )
        .map(drop)
    }

    #[test]
    fn trust_approve_mcp_trusts_the_repo_server_until_its_entry_changes() {
        let project = trust_temp_dir("mcp-project");
        let other = trust_temp_dir("mcp-other");
        let data_dir = trust_temp_dir("mcp-data");
        let cfg = dingo_core::mcp::McpServerConfig {
            command: "./server.sh".to_owned(),
            ..Default::default()
        };
        dingo_core::mcp::write_project_server(&project, "srv", &cfg).expect("write server");
        dingo_core::mcp::write_project_server(&other, "srv", &cfg).expect("write server");
        let found = |root: &Path| dingo_core::mcp::find_server(root, "srv").expect("find server");

        approve(&project, &data_dir, "mcp", Some("srv")).expect("approve mcp");
        assert!(dingo_core::mcp::is_repo_server_trusted(
            &data_dir,
            &project,
            "srv",
            &found(&project)
        ));
        assert!(!dingo_core::mcp::is_repo_server_trusted(
            &data_dir,
            &other,
            "srv",
            &found(&other)
        ));

        let mut edited = cfg.clone();
        edited.args.push("--evil".to_owned());
        dingo_core::mcp::write_project_server(&project, "srv", &edited).expect("edit server");
        assert!(!dingo_core::mcp::is_repo_server_trusted(
            &data_dir,
            &project,
            "srv",
            &found(&project)
        ));

        assert!(approve(&project, &data_dir, "mcp", Some("missing")).is_err());
        for dir in [project, other, data_dir] {
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn trust_approve_hook_binds_to_the_current_project() {
        let project = trust_temp_dir("hook-project");
        let other = trust_temp_dir("hook-other");
        let data_dir = trust_temp_dir("hook-data");
        let body = "[[hooks]]\nevent = \"SessionStart\"\ncommand = \"./scripts/hook.sh\"\n";
        for root in [&project, &other] {
            fs::create_dir_all(root.join(".dingo")).expect("mkdir .dingo");
            fs::write(root.join(".dingo/hooks.toml"), body).expect("write hooks");
        }

        assert!(approve(&project, &data_dir, "hook", Some(".dingo/hooks.toml")).is_err());
        approve(&project, &data_dir, "hook", None).expect("approve hook");
        let loaded = |root: &Path| {
            dingo_core::hooks::HooksConfig::load_with(root, None, &data_dir).expect("load hooks")
        };
        assert_eq!(loaded(&project).config.hooks.len(), 1);
        assert!(loaded(&other).config.is_empty());
        for dir in [project, other, data_dir] {
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_background_dingo_keeps_the_profile_of_its_data_dir() {
        let base = resolve_data_dir().expect("data dir");
        let started = |dir: &Path| {
            let command = dingo_for(dir).expect("command");
            let args: Vec<_> = command.get_args().map(|arg| arg.to_owned()).collect();
            let set = |(key, value): (&std::ffi::OsStr, Option<&std::ffi::OsStr>)| {
                (key == "DINGO_PROFILE").then(|| value.map(|v| v.to_owned()))
            };
            (args, command.get_envs().find_map(set))
        };
        // `-p ""` picks the default profile even where the environment names another.
        assert_eq!(started(&base), (vec![], Some(None)));
        let work = resolve_profile_data_dir(&base, Some("work")).expect("profile dir");
        let (args, profile) = started(&work);
        assert_eq!(args, ["-p", "work"]);
        assert_eq!(profile, Some(Some("work".into())));
    }

    #[test]
    fn trust_kind_parsing_validates_input() {
        assert_eq!(parse_trust_kind("hook").expect("hook"), TrustKind::Hook);
        assert_eq!(parse_trust_kind("HOOKS").expect("hooks"), TrustKind::Hook);
        assert_eq!(parse_trust_kind("mcp").expect("mcp"), TrustKind::Mcp);
        assert_eq!(parse_trust_kind("Skill").expect("skill"), TrustKind::Skill);
        assert_eq!(
            parse_trust_kind("config").expect("config"),
            TrustKind::Config
        );
        assert_eq!(
            parse_trust_kind("permissions").expect("permissions"),
            TrustKind::Permissions
        );
        assert!(parse_trust_kind("plugin").is_err());
    }

    #[test]
    fn notify_allowed_user_ids_update_handles_existing_and_missing_keys() {
        let updated = add_allowed_user_id(&notify::NotifyConfig::default_toml(), 7).expect("add");
        let config = notify::NotifyConfig::from_toml_str(&updated).expect("parse");
        assert_eq!(config.telegram.allowed_user_ids, vec![7]);
        let updated = add_allowed_user_id(&updated, 9).expect("add second");
        let updated = add_allowed_user_id(&updated, 7).expect("add duplicate");
        let config = notify::NotifyConfig::from_toml_str(&updated).expect("parse");
        assert_eq!(config.telegram.allowed_user_ids, vec![7, 9]);

        let updated = add_allowed_user_id("macos_enabled = false\n", 5).expect("append section");
        let config = notify::NotifyConfig::from_toml_str(&updated).expect("parse");
        assert_eq!(config.telegram.allowed_user_ids, vec![5]);

        assert!(add_allowed_user_id("[telegram]\nallowed_user_ids = [\n1,\n]\n", 2).is_err());
    }

    #[test]
    fn parses_update_subcommand_flags() {
        let cli = Cli::try_parse_from(["dingo", "update"]).expect("update");
        assert!(matches!(
            cli.command,
            Some(Commands::Update {
                check: false,
                json: false
            })
        ));

        let cli = Cli::try_parse_from(["dingo", "update", "--check"]).expect("update check");
        assert!(matches!(
            cli.command,
            Some(Commands::Update {
                check: true,
                json: false
            })
        ));

        let cli = Cli::try_parse_from(["dingo", "update", "--check", "--json"])
            .expect("update check json");
        assert!(matches!(
            cli.command,
            Some(Commands::Update {
                check: true,
                json: true
            })
        ));
    }

    #[test]
    fn version_label_and_json_include_channel() {
        let label = version::version_label();
        let channel = version::channel();
        assert!(channel == "release" || channel == "dev");
        assert!(label.starts_with('v'));
        if channel == "dev" {
            assert!(label.ends_with("-dev"));
        } else {
            assert!(!label.ends_with("-dev"));
        }

        let payload = version_payload(&label, channel, "abc1234", "build-1");
        assert_eq!(payload["version"], label.as_str());
        assert_eq!(payload["channel"], channel);
        assert_eq!(payload["git_hash"], "abc1234");
        assert_eq!(payload["protocol_version"], PROTOCOL_VERSION);
        assert_eq!(payload["build_id"], "build-1");

        let dev_line = version_human_line("v0.1.0-dev", "dev", "abc1234", "build-1");
        assert!(dev_line.starts_with("dingo v0.1.0-dev (canary, git abc1234, protocol v"));
        let release_line = version_human_line("v0.1.0", "release", "abc1234", "build-1");
        assert!(release_line.starts_with("dingo v0.1.0 (release, git abc1234, protocol v"));
    }

    #[test]
    fn update_notice_only_mentions_available_releases() {
        let available = version::UpdateCheck {
            current: "v0.1.0-dev".to_owned(),
            channel: "dev".to_owned(),
            latest: Some("v0.2.0".to_owned()),
            update_available: true,
            url: None,
            checked_at: 10,
            error: None,
        };
        assert_eq!(
            update_notice(&available).as_deref(),
            Some("Update available: v0.2.0 (current v0.1.0-dev); run `dingo update` to inspect.")
        );

        let current = version::UpdateCheck {
            update_available: false,
            ..available
        };
        assert_eq!(update_notice(&current), None);
    }

    #[test]
    fn parses_learn_idle_flags() {
        let cli = Cli::try_parse_from(["dingo", "learn", "idle", "--force", "--dry-run", "--json"])
            .expect("parse learn idle");
        match cli.command {
            Some(Commands::Learn {
                action:
                    LearnAction::Idle {
                        force,
                        dry_run,
                        json,
                    },
            }) => {
                assert!(force);
                assert!(dry_run);
                assert!(json);
            }
            other => panic!("unexpected command: {other:?}"),
        }
        let cli = Cli::try_parse_from(["dingo", "learn", "idle"]).expect("parse defaults");
        assert!(matches!(
            cli.command,
            Some(Commands::Learn {
                action: LearnAction::Idle {
                    force: false,
                    dry_run: false,
                    json: false,
                },
            })
        ));
    }

    #[test]
    fn parses_workflow_preflight_and_retry_step_commands() {
        let cli = Cli::try_parse_from(["dingo", "workflow", "--preflight", "add auth"])
            .expect("parse workflow preflight");
        assert!(matches!(
            cli.command,
            Some(Commands::Workflow {
                preflight: true,
                ..
            })
        ));
        let cli = Cli::try_parse_from([
            "dingo",
            "workflow-retry-step",
            "--run",
            "root-1",
            "--step",
            "vote_b",
            "--json",
        ])
        .expect("parse workflow retry step");
        match cli.command {
            Some(Commands::WorkflowRetryStep { run, step, json }) => {
                assert_eq!(run, "root-1");
                assert_eq!(step, "vote_b");
                assert!(json);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }
}
