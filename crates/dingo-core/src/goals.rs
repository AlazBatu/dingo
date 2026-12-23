//! Autonomous Ralph-Wiggum goal loop with fresh-context iterations, persistent checklist, and stop hooks.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::adapter::{adapter_for_with_model_effort, CliKind};
use crate::config::{
    effort_for_role, load_role_instructions, load_role_summary, ProjectConfig, RoleModelConfig,
    VerifyConfig,
};
use crate::engine::{execute_run, RunOptions, RunStatus};
use crate::permissions::load_permission_policy;
use crate::process::{run_command_capture, RunCommandOptions};
use crate::store::{RunRecord, SqliteStore, TodoItem, TodoStatus};
use crate::workspace::{run_verification_commands, MergePolicy};

/// Configuration for running an autonomous multi-iteration goal loop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalOptions {
    pub goal: String,
    pub verify_command: Option<String>,
    #[serde(default)]
    pub allow_no_verify: bool,
    pub max_iterations: u32,
    pub max_no_progress: u32,
    pub role: String,
    pub worker: Option<CliKind>,
    #[serde(default)]
    pub model: Option<String>,
}

impl Default for GoalOptions {
    fn default() -> Self {
        Self {
            goal: String::new(),
            verify_command: None,
            allow_no_verify: false,
            max_iterations: 8,
            max_no_progress: 2,
            role: "hunter".to_owned(),
            worker: None,
            model: None,
        }
    }
}

/// Summary of a single fresh-context iteration inside [`execute_goal_with_runner`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalIterationOutcome {
    pub iteration: u32,
    pub run_id: String,
    pub callsign: String,
    pub status: RunStatus,
    pub verify_passed: bool,
    pub remaining_todos: usize,
    pub made_progress: bool,
    pub summary: Option<String>,
    #[serde(default)]
    pub verify_error: Option<String>,
}

/// Aggregate result produced when the autonomous goal loop stops.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalResult {
    pub goal: String,
    pub succeeded: bool,
    #[serde(default)]
    pub cancelled: bool,
    pub stop_reason: String,
    pub iterations: Vec<GoalIterationOutcome>,
}

/// Resolves effective verification commands from an explicit `--verify` override or project config.
pub fn resolve_goal_verify_commands(
    explicit_verify: Option<&str>,
    fallback_commands: &[String],
) -> Vec<String> {
    match explicit_verify.map(str::trim).filter(|s| !s.is_empty()) {
        Some(cmd) => vec![cmd.to_owned()],
        None => fallback_commands
            .iter()
            .map(|c| c.trim())
            .filter(|c| !c.is_empty())
            .map(ToOwned::to_owned)
            .collect(),
    }
}

/// Checks, before a goal starts, that it has a verification command it may run: `explicit`
/// from the user, or the project's own once the user approved them. Skipped commands would
/// otherwise count as passed, so `allow_no_verify` does not waive the approval.
pub fn validate_goal_start(
    explicit: Option<&str>,
    project: &VerifyConfig,
    allow_no_verify: bool,
) -> Result<(), String> {
    if explicit.map_or("", str::trim).is_empty() {
        project
            .require_approved()
            .map_err(|err| format!("{err}, or pass --verify \"<cmd>\""))?;
    }
    validate_goal_verify_config(explicit, &project.commands, allow_no_verify).map(|_| ())
}

/// Ensures at least one verification command is configured unless `allow_no_verify` is explicitly enabled.
pub fn validate_goal_verify_config(
    explicit_verify: Option<&str>,
    fallback_commands: &[String],
    allow_no_verify: bool,
) -> Result<Vec<String>, String> {
    let commands = resolve_goal_verify_commands(explicit_verify, fallback_commands);
    if commands.is_empty() && !allow_no_verify {
        return Err(
            "goal requires a verification command (pass --verify \"<cmd>\", configure [verify] commands in .dingo/config.toml, or pass --allow-no-verify)".to_owned(),
        );
    }
    Ok(commands)
}

fn resolve_role_with_override(
    config: &ProjectConfig,
    ov: &RoleModelConfig,
    role_name: &str,
) -> (CliKind, Option<String>) {
    let (mut active_worker, mut active_model) = config.resolve_role(role_name);
    if let Some(w) = ov.worker {
        if w != active_worker && ov.model.is_none() {
            active_model = None;
        }
        active_worker = w;
    }
    if let Some(ref m) = ov.model {
        let trimmed = m.trim();
        active_model = if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        };
    }
    (active_worker, active_model)
}

/// Resolves the worker/model for a `/goal` loop, inheriting from the active parent session when present.
pub fn resolve_goal_backend(
    config: &ProjectConfig,
    role_overrides: &HashMap<String, RoleModelConfig>,
    parent_run: Option<&RunRecord>,
    goal_role: &str,
    explicit_worker: Option<CliKind>,
    explicit_model: Option<&str>,
) -> (CliKind, Option<String>) {
    let (mut active_worker, mut active_model) = if let Some(parent) = parent_run {
        let (cfg_worker, cfg_model) = config.resolve_role(&parent.role_name);
        let mut w = parent.worker;
        let mut m = if cfg_worker == parent.worker {
            cfg_model
        } else {
            None
        };
        let parent_canonical = crate::role_id_for_name(&parent.role_name).to_ascii_lowercase();
        if let Some(ov) = role_overrides.get(&parent_canonical).or_else(|| {
            crate::legacy_role_alias(&parent_canonical).and_then(|alias| role_overrides.get(alias))
        }) {
            if let Some(ov_w) = ov.worker {
                if ov_w != w && ov.model.is_none() {
                    m = None;
                }
                w = ov_w;
            }
            if let Some(ref ov_m) = ov.model {
                let trimmed = ov_m.trim();
                m = if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_owned())
                };
            }
        }
        (w, m)
    } else if let Some(ov) = role_overrides
        .get(&crate::role_id_for_name(goal_role).to_ascii_lowercase())
        .or_else(|| {
            let c = crate::role_id_for_name(goal_role).to_ascii_lowercase();
            crate::legacy_role_alias(&c).and_then(|alias| role_overrides.get(alias))
        })
    {
        resolve_role_with_override(config, ov, goal_role)
    } else if let Some(ov) = role_overrides
        .get("alpha")
        .or_else(|| role_overrides.get("orchestrator"))
    {
        resolve_role_with_override(config, ov, "alpha")
    } else {
        config.resolve_role(goal_role)
    };

    let explicit_model_clean = explicit_model.map(str::trim).filter(|m| !m.is_empty());
    if let Some(w) = explicit_worker {
        if w != active_worker && explicit_model_clean.is_none() {
            active_model = None;
        }
        active_worker = w;
    }
    if let Some(m) = explicit_model_clean {
        active_model = Some(m.to_owned());
    }
    (active_worker, active_model)
}

fn clip_summary(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let clipped: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{clipped}...")
    } else {
        clipped
    }
}

/// Formats a concise multi-line summary for a completed goal iteration, suitable for main chat & CLI logs.
pub fn format_goal_iteration_summary(
    outcome: &GoalIterationOutcome,
    max_iterations: u32,
) -> String {
    let verify_label = if outcome.verify_passed { "ok" } else { "fail" };
    let progress_label = if outcome.made_progress { "yes" } else { "no" };
    let mut out = format!(
        "[goal iter {}/{}] {} ({}) · verify={} · todos_left={} · progress={}",
        outcome.iteration,
        max_iterations.max(1),
        outcome.callsign,
        outcome.status.as_str(),
        verify_label,
        outcome.remaining_todos,
        progress_label,
    );
    if let Some(summary) = outcome
        .summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let _ = write!(out, "\n{}", clip_summary(summary, 500));
    }
    if !outcome.verify_passed {
        if let Some(err) = outcome
            .verify_error
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let _ = write!(out, "\nverify error: {}", clip_summary(err, 240));
        }
    }
    out
}

/// Builds a fresh-context iteration prompt anchored in the goal, checklist, and last failure.
pub fn build_goal_iteration_prompt(
    goal: &str,
    iteration: u32,
    max_iterations: u32,
    todos: &[TodoItem],
    last_verify_failure: Option<&str>,
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Autonomous Goal Loop — Iteration {iteration}/{max_iterations}\n"
    );
    let _ = writeln!(out, "Goal:\n{goal}\n");
    let _ = writeln!(
        out,
        "Instructions for this fresh iteration:\n\
         - Inspect workspace files and `git status` / `git log -n 5` to see what prior iterations already completed.\n\
         - Maintain the session checklist with `todo_read` / `todo_write` (`pending`, `in_progress`, `completed`).\n\
         - Complete the next concrete slice cleanly and leave all verification checks passing.\n\
         - The loop only succeeds once verification passes and concrete progress is evidenced (workspace/git changes or completed checklist items with no pending/in_progress items).\n"
    );

    if todos.is_empty() {
        out.push_str(
            "Current checklist: (empty — create items via `todo_write` if multiple steps remain, and mark completed items when done)\n",
        );
    } else {
        out.push_str("Current checklist:\n");
        for item in todos {
            let mark = match item.status {
                TodoStatus::Completed => "[x]",
                TodoStatus::InProgress => "[~]",
                TodoStatus::Cancelled => "[-]",
                TodoStatus::Pending => "[ ]",
            };
            let _ = writeln!(out, "- {mark} ({}) {}", item.id, item.content);
        }
    }

    if let Some(err) = last_verify_failure.map(str::trim).filter(|s| !s.is_empty()) {
        let _ = writeln!(
            out,
            "\nPrevious verification failed (fix this first):\n{err}"
        );
    }

    out
}

fn fnv1a_update(mut hash: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn git_rev_parse(dir: &Path, rev: &str) -> Option<String> {
    let out = Command::new("git")
        .args(["rev-parse", "--verify", rev])
        .current_dir(dir)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if sha.is_empty() {
        None
    } else {
        Some(sha)
    }
}

fn git_workspace_fingerprint(dir: &Path) -> Option<String> {
    if !dir.exists() {
        return None;
    }
    let head = match git_rev_parse(dir, "HEAD") {
        Some(sha) => sha,
        None => {
            let is_git = Command::new("git")
                .args(["rev-parse", "--git-dir"])
                .current_dir(dir)
                .output()
                .ok()
                .is_some_and(|o| o.status.success());
            if !is_git {
                return None;
            }
            "UNBORN".to_owned()
        }
    };

    let status_out = Command::new("git")
        .args(["status", "--porcelain=v1", "--untracked-files=all"])
        .current_dir(dir)
        .output()
        .ok()?;
    if !status_out.status.success() {
        return None;
    }

    let mut hash: u64 = 0xcbf29ce484222325;
    hash = fnv1a_update(hash, head.as_bytes());
    hash = fnv1a_update(hash, b"\0status\0");
    hash = fnv1a_update(hash, &status_out.stdout);

    if let Ok(diff_out) = Command::new("git").args(["diff"]).current_dir(dir).output() {
        hash = fnv1a_update(hash, b"\0diff\0");
        hash = fnv1a_update(hash, &diff_out.stdout);
    }
    if let Ok(cached_out) = Command::new("git")
        .args(["diff", "--cached"])
        .current_dir(dir)
        .output()
    {
        hash = fnv1a_update(hash, b"\0cached\0");
        hash = fnv1a_update(hash, &cached_out.stdout);
    }

    let status_text = String::from_utf8_lossy(&status_out.stdout);
    for line in status_text.lines() {
        if let Some(rel) = line.strip_prefix("?? ") {
            let path = dir.join(rel.trim());
            hash = fnv1a_update(hash, b"\0untracked\0");
            hash = fnv1a_update(hash, rel.as_bytes());
            if let Ok(bytes) = fs::read(&path) {
                hash = fnv1a_update(hash, &(bytes.len() as u64).to_le_bytes());
                let sample = if bytes.len() > 65_536 {
                    &bytes[..65_536]
                } else {
                    &bytes
                };
                hash = fnv1a_update(hash, sample);
            }
        }
    }

    Some(format!("{head}:{hash:016x}"))
}

fn git_has_changes_from_base(dir: &Path, base_branch: Option<&str>) -> bool {
    if !dir.exists() {
        return false;
    }
    if let Ok(status_out) = Command::new("git")
        .args(["status", "--porcelain=v1", "--untracked-files=all"])
        .current_dir(dir)
        .output()
    {
        if status_out.status.success()
            && !String::from_utf8_lossy(&status_out.stdout)
                .trim()
                .is_empty()
        {
            return true;
        }
    }
    if let Some(base) = base_branch.map(str::trim).filter(|b| !b.is_empty()) {
        if let (Some(head_sha), Some(base_sha)) =
            (git_rev_parse(dir, "HEAD"), git_rev_parse(dir, base))
        {
            if head_sha != base_sha {
                return true;
            }
        }
    }
    false
}

fn resolve_git_dir_for_session(store: &SqliteStore, session_id: Option<&str>) -> Option<PathBuf> {
    let sid = session_id?;
    let run = store.get_run(sid).ok().flatten()?;
    if let Some(wt) = run.worktree_path.filter(|p| p.exists()) {
        return Some(wt);
    }
    Some(run.project_root)
}

fn count_done_and_remaining(todos: &[TodoItem]) -> (usize, usize) {
    let done = todos
        .iter()
        .filter(|t| t.status == TodoStatus::Completed)
        .count();
    let remaining = todos
        .iter()
        .filter(|t| matches!(t.status, TodoStatus::Pending | TodoStatus::InProgress))
        .count();
    (done, remaining)
}

/// Runs the autonomous goal loop until the stop hook succeeds, hits `max_iterations`, or trips `max_no_progress`.
pub fn execute_goal_with_runner<F, V>(
    store_path: &Path,
    root_parent_run_id: Option<String>,
    options: &GoalOptions,
    cancel_flag: Option<&Arc<AtomicBool>>,
    runner: &F,
    verifier: &V,
) -> Result<GoalResult, String>
where
    F: Fn(u32, String, Option<String>) -> Result<RunRecord, String>,
    V: Fn(&RunRecord) -> Result<(), String>,
{
    execute_goal_with_observer(
        store_path,
        root_parent_run_id,
        options,
        cancel_flag,
        runner,
        verifier,
        &|_| {},
    )
}

/// Runs the autonomous goal loop, invoking `observer` after each completed iteration.
pub fn execute_goal_with_observer<F, V, O>(
    store_path: &Path,
    root_parent_run_id: Option<String>,
    options: &GoalOptions,
    cancel_flag: Option<&Arc<AtomicBool>>,
    runner: &F,
    verifier: &V,
    observer: &O,
) -> Result<GoalResult, String>
where
    F: Fn(u32, String, Option<String>) -> Result<RunRecord, String>,
    V: Fn(&RunRecord) -> Result<(), String>,
    O: Fn(&GoalIterationOutcome),
{
    let max_iters = options.max_iterations.max(1);
    let max_no_progress = options.max_no_progress.max(1);
    let mut active_parent = root_parent_run_id;
    let mut last_verify_failure: Option<String> = None;
    let mut no_progress_streak = 0u32;
    let mut has_completion_evidence = false;
    let mut outcomes = Vec::new();

    for iteration in 1..=max_iters {
        if cancel_flag.is_some_and(|f| f.load(Ordering::Relaxed)) {
            return Ok(GoalResult {
                goal: options.goal.clone(),
                succeeded: false,
                cancelled: true,
                stop_reason: "cancelled by user".to_owned(),
                iterations: outcomes,
            });
        }

        let store = SqliteStore::open(store_path).map_err(|e| e.to_string())?;
        let todos_before = match active_parent.as_deref() {
            Some(pid) => {
                let root = store
                    .resolve_root_run_id(pid)
                    .map_err(|e| e.to_string())?
                    .unwrap_or_else(|| pid.to_owned());
                store.get_todos(&root).map_err(|e| e.to_string())?
            }
            None => Vec::new(),
        };
        let (before_done, _) = count_done_and_remaining(&todos_before);
        let before_git_dir = resolve_git_dir_for_session(&store, active_parent.as_deref());
        let before_git_fp = before_git_dir
            .as_deref()
            .and_then(git_workspace_fingerprint);

        let prompt = build_goal_iteration_prompt(
            &options.goal,
            iteration,
            max_iters,
            &todos_before,
            last_verify_failure.as_deref(),
        );

        let record = match runner(iteration, prompt, active_parent.clone()) {
            Ok(rec) => rec,
            Err(err) => {
                if cancel_flag.is_some_and(|f| f.load(Ordering::Relaxed)) {
                    return Ok(GoalResult {
                        goal: options.goal.clone(),
                        succeeded: false,
                        cancelled: true,
                        stop_reason: "cancelled by user".to_owned(),
                        iterations: outcomes,
                    });
                }
                return Err(err);
            }
        };
        let active_parent_id = active_parent
            .get_or_insert_with(|| record.id.clone())
            .clone();

        if record.status == RunStatus::Cancelled
            || cancel_flag.is_some_and(|f| f.load(Ordering::Relaxed))
        {
            let store_after = SqliteStore::open(store_path).map_err(|e| e.to_string())?;
            let todo_target = store_after
                .resolve_root_run_id(&active_parent_id)
                .map_err(|e| e.to_string())?
                .unwrap_or_else(|| active_parent_id.clone());
            let todos_after = store_after
                .get_todos(&todo_target)
                .map_err(|e| e.to_string())?;
            let (_, remaining_todos) = count_done_and_remaining(&todos_after);
            let outcome = GoalIterationOutcome {
                iteration,
                callsign: record.display_name(),
                run_id: record.id.clone(),
                status: RunStatus::Cancelled,
                verify_passed: false,
                remaining_todos,
                made_progress: false,
                summary: record.summary.clone(),
                verify_error: Some("cancelled by user".to_owned()),
            };
            observer(&outcome);
            outcomes.push(outcome);
            return Ok(GoalResult {
                goal: options.goal.clone(),
                succeeded: false,
                cancelled: true,
                stop_reason: "cancelled by user".to_owned(),
                iterations: outcomes,
            });
        }

        let verify_res = verifier(&record);
        let verify_passed = verify_res.is_ok();
        let verify_error = verify_res.err();

        let store_after = SqliteStore::open(store_path).map_err(|e| e.to_string())?;
        let todo_target = store_after
            .resolve_root_run_id(&active_parent_id)
            .map_err(|e| e.to_string())?
            .unwrap_or_else(|| active_parent_id.clone());
        let todos_after = store_after
            .get_todos(&todo_target)
            .map_err(|e| e.to_string())?;
        let (after_done, remaining_todos) = count_done_and_remaining(&todos_after);

        let after_git_dir = record
            .worktree_path
            .clone()
            .filter(|p| p.exists())
            .or_else(|| resolve_git_dir_for_session(&store_after, Some(&active_parent_id)));
        let after_git_fp = after_git_dir.as_deref().and_then(git_workspace_fingerprint);

        let git_progress = match (before_git_dir.as_deref(), after_git_dir.as_deref()) {
            (Some(before), Some(after)) if before == after => {
                after_git_fp.is_some() && after_git_fp != before_git_fp
            }
            (_, Some(after)) => git_has_changes_from_base(after, record.base_branch.as_deref()),
            _ => false,
        };

        let completed_todo_progress = after_done > before_done;
        let added_checklist = todos_before.is_empty() && !todos_after.is_empty();
        let evidenced_work = completed_todo_progress || git_progress;
        if evidenced_work {
            has_completion_evidence = true;
        }
        let made_progress = evidenced_work || added_checklist;

        let outcome = GoalIterationOutcome {
            iteration,
            callsign: record.display_name(),
            run_id: record.id.clone(),
            status: record.status,
            verify_passed,
            remaining_todos,
            made_progress,
            summary: record.summary.clone(),
            verify_error: verify_error.clone(),
        };
        observer(&outcome);
        outcomes.push(outcome);

        if cancel_flag.is_some_and(|f| f.load(Ordering::Relaxed)) {
            return Ok(GoalResult {
                goal: options.goal.clone(),
                succeeded: false,
                cancelled: true,
                stop_reason: "cancelled by user".to_owned(),
                iterations: outcomes,
            });
        }

        let status_ok = matches!(
            record.status,
            RunStatus::Completed | RunStatus::ReadyForMerge
        );
        if verify_passed && remaining_todos == 0 && status_ok && has_completion_evidence {
            return Ok(GoalResult {
                goal: options.goal.clone(),
                succeeded: true,
                cancelled: false,
                stop_reason: "verified with concrete progress and all checklist items completed"
                    .to_owned(),
                iterations: outcomes,
            });
        }

        last_verify_failure = if let Some(err) = verify_error {
            Some(err)
        } else if remaining_todos == 0 && status_ok && !has_completion_evidence {
            Some(
                "No concrete progress or completion evidence detected yet (no workspace/git changes and no completed checklist items). Make the required changes and/or record completed checklist items via `todo_write`.".to_owned(),
            )
        } else {
            None
        };

        if made_progress {
            no_progress_streak = 0;
        } else {
            no_progress_streak = no_progress_streak.saturating_add(1);
            if no_progress_streak >= max_no_progress {
                return Ok(GoalResult {
                    goal: options.goal.clone(),
                    succeeded: false,
                    cancelled: false,
                    stop_reason: format!(
                        "stopped: no git or checklist progress for {no_progress_streak} consecutive iteration(s)"
                    ),
                    iterations: outcomes,
                });
            }
        }
    }

    Ok(GoalResult {
        goal: options.goal.clone(),
        succeeded: false,
        cancelled: false,
        stop_reason: format!("reached max_iterations ({max_iters})"),
        iterations: outcomes,
    })
}

/// Runs the autonomous goal loop with an owned optional cancellation flag and per-iteration observer.
pub fn execute_goal_with_observer_cancellable<F, V, O>(
    store_path: &Path,
    root_parent_run_id: Option<String>,
    options: &GoalOptions,
    cancel_flag: Option<Arc<AtomicBool>>,
    runner: &F,
    verifier: &V,
    observer: &O,
) -> Result<GoalResult, String>
where
    F: Fn(u32, String, Option<String>) -> Result<RunRecord, String>,
    V: Fn(&RunRecord) -> Result<(), String>,
    O: Fn(&GoalIterationOutcome),
{
    execute_goal_with_observer(
        store_path,
        root_parent_run_id,
        options,
        cancel_flag.as_ref(),
        runner,
        verifier,
        observer,
    )
}

/// Verifies a run record against explicit `verify_command` or project `.dingo/config.toml` verify commands.
pub fn verify_goal_record(
    store_path: &Path,
    project_root: &Path,
    record: &RunRecord,
    explicit_verify: Option<&str>,
    fallback_commands: &[String],
    allow_no_verify: bool,
) -> Result<(), String> {
    verify_goal_record_cancellable(
        store_path,
        project_root,
        record,
        explicit_verify,
        fallback_commands,
        allow_no_verify,
        None,
    )
}

/// Verifies a run record against explicit `verify_command` or project `.dingo/config.toml` verify commands,
/// terminating running verification subprocesses early if `cancel_flag` is set.
pub fn verify_goal_record_cancellable(
    store_path: &Path,
    project_root: &Path,
    record: &RunRecord,
    explicit_verify: Option<&str>,
    fallback_commands: &[String],
    allow_no_verify: bool,
    cancel_flag: Option<&Arc<AtomicBool>>,
) -> Result<(), String> {
    if cancel_flag.is_some_and(|f| f.load(Ordering::Relaxed)) {
        return Err("verification cancelled by user".to_owned());
    }
    if record.status == RunStatus::Failed {
        return Err(record
            .error
            .clone()
            .unwrap_or_else(|| "run ended with failed status".to_owned()));
    }
    if record.status == RunStatus::Cancelled {
        return Err("run was cancelled".to_owned());
    }

    let commands =
        validate_goal_verify_config(explicit_verify, fallback_commands, allow_no_verify)?;
    if commands.is_empty() {
        return Ok(());
    }

    let exec_dir = if let Some(ref wt) = record.worktree_path {
        wt.clone()
    } else if let Some(ref pid) = record.parent_run_id {
        SqliteStore::open(store_path)
            .ok()
            .and_then(|s| {
                let rid = s.resolve_root_run_id(pid).ok().flatten()?;
                s.get_run(&rid).ok().flatten()
            })
            .and_then(|r| r.worktree_path)
            .filter(|p| p.exists())
            .unwrap_or_else(|| project_root.to_path_buf())
    } else {
        project_root.to_path_buf()
    };

    let mut failures = Vec::new();
    if let Some(flag) = cancel_flag {
        let cmd_opts = RunCommandOptions {
            wall_timeout: None,
            ..RunCommandOptions::default()
        };
        for command in &commands {
            if flag.load(Ordering::Relaxed) {
                return Err("verification cancelled by user".to_owned());
            }
            let mut cmd = crate::process::shell_command(command);
            cmd.current_dir(&exec_dir);
            let output =
                run_command_capture(cmd, &cmd_opts, Some(flag)).map_err(|e| e.to_string())?;
            if output.cancelled {
                return Err("verification cancelled by user".to_owned());
            }
            if !output.success() {
                failures.push(format!(
                    "`{command}` failed (exit {}):\n{}\n{}",
                    output.exit_code.unwrap_or(-1),
                    output.stdout.trim(),
                    output.stderr.trim()
                ));
            }
        }
    } else {
        let results = run_verification_commands(&exec_dir, &commands).map_err(|e| e.to_string())?;
        for res in results {
            if !res.passed {
                failures.push(format!(
                    "`{}` failed (exit {}):\n{}\n{}",
                    res.command,
                    res.exit_code,
                    res.stdout.trim(),
                    res.stderr.trim()
                ));
            }
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("\n\n"))
    }
}

/// Executes an autonomous goal loop directly in-process (non-daemon CLI fallback).
pub fn execute_goal_direct(
    project_root: &Path,
    data_dir: &Path,
    options: &GoalOptions,
    parent_run_id: Option<String>,
) -> Result<GoalResult, String> {
    execute_goal_direct_cancellable(project_root, data_dir, options, parent_run_id, None)
}

/// Executes an autonomous goal loop directly in-process with optional cancellation support.
pub fn execute_goal_direct_cancellable(
    project_root: &Path,
    data_dir: &Path,
    options: &GoalOptions,
    parent_run_id: Option<String>,
    cancel_flag: Option<Arc<AtomicBool>>,
) -> Result<GoalResult, String> {
    let config =
        ProjectConfig::load_for_new_run(project_root, data_dir).map_err(|e| e.to_string())?;
    validate_goal_start(
        options.verify_command.as_deref(),
        &config.verify,
        options.allow_no_verify,
    )?;

    let policy = load_permission_policy(project_root, data_dir);
    let store_path = data_dir.join("state.db");
    let store = SqliteStore::open(&store_path).map_err(|e| e.to_string())?;
    let parent_run = match parent_run_id.as_deref() {
        Some(pid) => store.get_run(pid).map_err(|e| e.to_string())?,
        None => None,
    };

    let empty_overrides = HashMap::new();
    let (mut active_worker, mut active_model) = resolve_goal_backend(
        &config,
        &empty_overrides,
        parent_run.as_ref(),
        &options.role,
        options.worker,
        options.model.as_deref(),
    );
    if parent_run.is_none()
        && options.worker.is_none()
        && options.model.is_none()
        && !config.roles.contains_key(&options.role)
    {
        if let Some(ref md) = load_role_summary(project_root, &options.role) {
            if let Some(w) = md.worker {
                active_worker = w;
            }
            if md.model.is_some() {
                active_model = md.model.clone();
            }
        }
    }

    let runner_cancel = cancel_flag.clone();
    let verifier_cancel = cancel_flag.clone();
    execute_goal_with_runner(
        &store_path,
        parent_run_id,
        options,
        cancel_flag.as_ref(),
        &|_iter, prompt, iter_parent| {
            let store = SqliteStore::open(&store_path).map_err(|e| e.to_string())?;
            let run_opts = RunOptions {
                actor: crate::actor::ActorContext::user(),
                project_root: project_root.to_path_buf(),
                data_dir: data_dir.to_path_buf(),
                parent_run_id: iter_parent,
                role_name: options.role.clone(),
                prompt,
                worker: active_worker,
                reviewer: None,
                merge_policy: MergePolicy::ManualApproval,
                isolated_worktree: false,
                max_retries: config.defaults.max_retries,
                max_tool_calls: config.defaults.max_tool_calls,
                verify: Default::default(),
                role_instructions: load_role_instructions(project_root, &options.role),
                reviewer_instructions: None,
                cancel_flag: runner_cancel.clone(),
                permission_policy: policy.clone(),
                approval_handler: None,
            };
            let adapter = adapter_for_with_model_effort(
                run_opts.worker,
                active_model.as_deref(),
                effort_for_role(&run_opts.project_root, &run_opts.role_name),
            );
            execute_run(&store, adapter.as_ref(), None, &run_opts, &mut |_| {})
                .map_err(|e| e.to_string())
        },
        &|record| {
            verify_goal_record_cancellable(
                &store_path,
                project_root,
                record,
                options.verify_command.as_deref(),
                &config.verify.commands,
                options.allow_no_verify,
                verifier_cancel.as_ref(),
            )
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::env;
    use std::fs;
    use std::path::PathBuf;
    use uuid::Uuid;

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

    fn insert_dummy_run(store: &SqliteStore, id: &str, parent: Option<&str>) -> RunRecord {
        let r = RunRecord {
            routing: None,
            bot_id: None,
            bot_revision_id: None,
            project_id: None,
            trigger: None,
            id: id.to_owned(),
            parent_run_id: parent.map(str::to_owned),
            role_name: "worker".to_owned(),
            project_root: PathBuf::from("/tmp/repo"),
            prompt: "iter".to_owned(),
            worker: CliKind::Claude,
            reviewer: None,
            status: RunStatus::Completed,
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
            summary: Some(format!("done {id}")),
            error: None,
            worktree_path: None,
            branch_name: None,
            base_branch: None,
            name: Some(format!("Call-{id}")),
        };
        store.insert_run(&r).expect("insert dummy run");
        r
    }

    #[test]
    fn goal_loop_stops_when_verified_and_todos_complete() {
        let dir = TempDirGuard::new("dingo-goal-ok");
        let db_path = dir.0.join("state.db");
        let store = SqliteStore::open(&db_path).expect("open db");
        let root = insert_dummy_run(&store, "root-1", None);
        store
            .set_todos(
                &root.id,
                &[
                    TodoItem {
                        id: "1".to_owned(),
                        content: "step 1".to_owned(),
                        status: TodoStatus::Pending,
                    },
                    TodoItem {
                        id: "2".to_owned(),
                        content: "step 2".to_owned(),
                        status: TodoStatus::InProgress,
                    },
                ],
            )
            .expect("seed todos");

        let opts = GoalOptions {
            goal: "Complete checklist".to_owned(),
            verify_command: None,
            max_iterations: 5,
            max_no_progress: 2,
            role: "hunter".to_owned(),
            worker: None,
            ..GoalOptions::default()
        };

        let result = execute_goal_with_runner(
            &db_path,
            Some(root.id.clone()),
            &opts,
            None,
            &|iter, _prompt, parent| {
                let s = SqliteStore::open(&db_path).unwrap();
                let rec = insert_dummy_run(&s, &format!("iter-{iter}"), parent.as_deref());
                if iter == 1 {
                    s.set_todos(
                        &root.id,
                        &[
                            TodoItem {
                                id: "1".to_owned(),
                                content: "step 1".to_owned(),
                                status: TodoStatus::Completed,
                            },
                            TodoItem {
                                id: "2".to_owned(),
                                content: "step 2".to_owned(),
                                status: TodoStatus::Pending,
                            },
                        ],
                    )
                    .unwrap();
                } else {
                    s.set_todos(
                        &root.id,
                        &[
                            TodoItem {
                                id: "1".to_owned(),
                                content: "step 1".to_owned(),
                                status: TodoStatus::Completed,
                            },
                            TodoItem {
                                id: "2".to_owned(),
                                content: "step 2".to_owned(),
                                status: TodoStatus::Completed,
                            },
                        ],
                    )
                    .unwrap();
                }
                Ok(rec)
            },
            &|_rec| Ok(()),
        )
        .expect("goal run");

        assert!(result.succeeded);
        assert_eq!(result.iterations.len(), 2);
        assert_eq!(result.iterations[1].remaining_todos, 0);
    }

    #[test]
    fn goal_loop_retries_with_verify_feedback_until_green() {
        let dir = TempDirGuard::new("dingo-goal-retry");
        let db_path = dir.0.join("state.db");
        let store = SqliteStore::open(&db_path).expect("open db");
        let root = insert_dummy_run(&store, "root-2", None);
        let seen_prompts: RefCell<Vec<String>> = RefCell::new(Vec::new());

        let opts = GoalOptions {
            goal: "Fix compile error".to_owned(),
            max_iterations: 4,
            ..GoalOptions::default()
        };

        let res = execute_goal_with_runner(
            &db_path,
            Some(root.id.clone()),
            &opts,
            None,
            &|iter, prompt, parent| {
                seen_prompts.borrow_mut().push(prompt);
                let s = SqliteStore::open(&db_path).unwrap();
                let rec = insert_dummy_run(&s, &format!("it-{iter}"), parent.as_deref());
                if iter == 2 {
                    s.set_todos(
                        &root.id,
                        &[TodoItem {
                            id: "1".to_owned(),
                            content: "fix error".to_owned(),
                            status: TodoStatus::Completed,
                        }],
                    )
                    .unwrap();
                }
                Ok(rec)
            },
            &|rec| {
                if rec.id == "it-1" {
                    Err("cargo test failed: expected 2".to_owned())
                } else {
                    Ok(())
                }
            },
        )
        .expect("goal retry");

        assert!(res.succeeded);
        assert_eq!(res.iterations.len(), 2);
        let prompts = seen_prompts.borrow();
        assert!(prompts[1].contains("cargo test failed: expected 2"));
    }

    #[test]
    fn goal_loop_stops_early_on_no_progress_guardrail() {
        let dir = TempDirGuard::new("dingo-goal-stall");
        let db_path = dir.0.join("state.db");
        let store = SqliteStore::open(&db_path).expect("open db");
        let root = insert_dummy_run(&store, "root-3", None);
        store
            .set_todos(
                &root.id,
                &[TodoItem {
                    id: "1".to_owned(),
                    content: "stuck item".to_owned(),
                    status: TodoStatus::Pending,
                }],
            )
            .expect("seed todo");

        let opts = GoalOptions {
            goal: "Stuck loop".to_owned(),
            max_iterations: 10,
            max_no_progress: 2,
            ..GoalOptions::default()
        };

        let res = execute_goal_with_runner(
            &db_path,
            Some(root.id),
            &opts,
            None,
            &|iter, _prompt, parent| {
                let s = SqliteStore::open(&db_path).unwrap();
                Ok(insert_dummy_run(
                    &s,
                    &format!("stall-{iter}"),
                    parent.as_deref(),
                ))
            },
            &|_| Err("still failing".to_owned()),
        )
        .expect("stalled goal");

        assert!(!res.succeeded);
        assert_eq!(res.iterations.len(), 2);
        assert!(res.stop_reason.contains("no git or checklist progress"));
    }

    #[test]
    fn verify_goal_record_rejects_empty_verify_commands_without_explicit_flag() {
        let dir = TempDirGuard::new("dingo-goal-empty-verify");
        let db_path = dir.0.join("state.db");
        let store = SqliteStore::open(&db_path).expect("open db");
        let rec = insert_dummy_run(&store, "run-1", None);

        let err = verify_goal_record(&db_path, &dir.0, &rec, None, &[], false)
            .expect_err("empty verify commands must fail unless allow_no_verify is set");
        assert!(err.contains("--verify"));
        assert!(err.contains("--allow-no-verify"));

        verify_goal_record(&db_path, &dir.0, &rec, None, &[], true)
            .expect("explicit allow_no_verify bypasses missing verify command");
    }

    #[test]
    fn goal_loop_does_not_finish_on_iter1_with_empty_todos_and_no_changes() {
        let dir = TempDirGuard::new("dingo-goal-no-premature-done");
        let db_path = dir.0.join("state.db");
        let store = SqliteStore::open(&db_path).expect("open db");
        let root = insert_dummy_run(&store, "root-empty", None);
        let seen_prompts: RefCell<Vec<String>> = RefCell::new(Vec::new());
        let observed: RefCell<Vec<u32>> = RefCell::new(Vec::new());

        let opts = GoalOptions {
            goal: "Finish backlog".to_owned(),
            max_iterations: 5,
            max_no_progress: 2,
            ..GoalOptions::default()
        };

        let res = execute_goal_with_observer(
            &db_path,
            Some(root.id),
            &opts,
            None,
            &|iter, prompt, parent| {
                seen_prompts.borrow_mut().push(prompt);
                let s = SqliteStore::open(&db_path).unwrap();
                Ok(insert_dummy_run(
                    &s,
                    &format!("noop-{iter}"),
                    parent.as_deref(),
                ))
            },
            &|_| Ok(()),
            &|outcome| observed.borrow_mut().push(outcome.iteration),
        )
        .expect("goal run");

        assert!(!res.succeeded);
        assert_eq!(res.iterations.len(), 2);
        assert!(!res.iterations[0].made_progress);
        assert_eq!(*observed.borrow(), vec![1, 2]);
        let prompts = seen_prompts.borrow();
        assert!(prompts[1].contains("No concrete progress or completion evidence"));
    }

    #[test]
    fn goal_loop_ignores_stale_completed_todos_when_no_new_progress() {
        let dir = TempDirGuard::new("dingo-goal-stale-todos");
        let db_path = dir.0.join("state.db");
        let store = SqliteStore::open(&db_path).expect("open db");
        let root = insert_dummy_run(&store, "root-stale", None);
        store
            .set_todos(
                &root.id,
                &[TodoItem {
                    id: "old".to_owned(),
                    content: "finished earlier".to_owned(),
                    status: TodoStatus::Completed,
                }],
            )
            .expect("seed old completed todo");

        let opts = GoalOptions {
            goal: "New task".to_owned(),
            max_iterations: 4,
            max_no_progress: 2,
            ..GoalOptions::default()
        };

        let res = execute_goal_with_runner(
            &db_path,
            Some(root.id),
            &opts,
            None,
            &|iter, _prompt, parent| {
                let s = SqliteStore::open(&db_path).unwrap();
                Ok(insert_dummy_run(
                    &s,
                    &format!("stale-{iter}"),
                    parent.as_deref(),
                ))
            },
            &|_| Ok(()),
        )
        .expect("goal run");

        assert!(!res.succeeded);
        assert_eq!(res.iterations.len(), 2);
    }

    #[test]
    fn goal_loop_succeeds_with_real_git_change_and_passing_verify() {
        let dir = TempDirGuard::new("dingo-goal-git-progress");
        let repo = dir.0.join("repo");
        fs::create_dir_all(&repo).expect("mkdir repo");
        for args in [
            vec!["init"],
            vec!["config", "user.email", "test@example.com"],
            vec!["config", "user.name", "Test User"],
        ] {
            let status = Command::new("git")
                .args(&args)
                .current_dir(&repo)
                .status()
                .expect("git init");
            assert!(status.success());
        }
        fs::write(repo.join("README.md"), "hello\n").expect("write readme");
        assert!(Command::new("git")
            .args(["add", "README.md"])
            .current_dir(&repo)
            .status()
            .expect("git add")
            .success());
        assert!(Command::new("git")
            .args(["commit", "-m", "init"])
            .current_dir(&repo)
            .status()
            .expect("git commit")
            .success());

        let db_path = dir.0.join("state.db");
        let store = SqliteStore::open(&db_path).expect("open db");
        let mut root = insert_dummy_run(&store, "root-git", None);
        root.project_root = repo.clone();
        root.worktree_path = Some(repo.clone());
        let store2 = SqliteStore::open(&db_path).expect("open db");
        let mut root2 = root.clone();
        root2.id = "root-git-real".to_owned();
        store2.insert_run(&root2).expect("insert git root");

        let verify_ok = if cfg!(windows) { "exit 0" } else { "true" };
        let opts = GoalOptions {
            goal: "Edit README".to_owned(),
            verify_command: Some(verify_ok.to_owned()),
            max_iterations: 3,
            max_no_progress: 2,
            ..GoalOptions::default()
        };

        let res = execute_goal_with_runner(
            &db_path,
            Some(root2.id.clone()),
            &opts,
            None,
            &|iter, _prompt, parent| {
                fs::write(repo.join("README.md"), format!("updated iter {iter}\n"))
                    .expect("modify readme");
                let s = SqliteStore::open(&db_path).unwrap();
                let mut rec = insert_dummy_run(&s, &format!("git-it-{iter}"), parent.as_deref());
                rec.project_root = repo.clone();
                rec.worktree_path = Some(repo.clone());
                Ok(rec)
            },
            &|rec| verify_goal_record(&db_path, &repo, rec, Some(verify_ok), &[], false),
        )
        .expect("goal run");

        assert!(res.succeeded);
        assert_eq!(res.iterations.len(), 1);
        assert!(res.iterations[0].made_progress);
        assert!(res.iterations[0].verify_passed);
    }

    #[test]
    fn resolve_goal_backend_inherits_active_session_worker_and_model() {
        let dir = TempDirGuard::new("dingo-goal-backend");
        let db_path = dir.0.join("state.db");
        let store = SqliteStore::open(&db_path).expect("open db");
        let mut parent = insert_dummy_run(&store, "parent-orch", None);
        parent.role_name = "orchestrator".to_owned();
        parent.worker = CliKind::OpenCode;

        let mut config = ProjectConfig::default();
        config.roles.insert(
            "worker".to_owned(),
            RoleModelConfig {
                worker: Some(CliKind::Claude),
                model: Some("sonnet".to_owned()),
                effort: None,
            },
        );
        config.roles.insert(
            "orchestrator".to_owned(),
            RoleModelConfig {
                worker: Some(CliKind::OpenCode),
                model: Some("opencode-go/deepseek-v4.1-flash".to_owned()),
                effort: None,
            },
        );

        let overrides = HashMap::new();
        assert_eq!(
            resolve_goal_backend(&config, &overrides, Some(&parent), "worker", None, None),
            (
                CliKind::OpenCode,
                Some("opencode-go/deepseek-v4.1-flash".to_owned())
            )
        );

        let mut live_overrides = HashMap::new();
        live_overrides.insert(
            "orchestrator".to_owned(),
            RoleModelConfig {
                worker: Some(CliKind::Agy),
                model: Some("gemini-4-neon-high".to_owned()),
                effort: None,
            },
        );
        assert_eq!(
            resolve_goal_backend(
                &config,
                &live_overrides,
                Some(&parent),
                "worker",
                None,
                None
            ),
            (CliKind::Agy, Some("gemini-4-neon-high".to_owned()))
        );

        assert_eq!(
            resolve_goal_backend(
                &config,
                &live_overrides,
                Some(&parent),
                "worker",
                Some(CliKind::Claude),
                None
            ),
            (CliKind::Claude, None)
        );

        assert_eq!(
            resolve_goal_backend(&config, &live_overrides, None, "worker", None, None),
            (CliKind::Agy, Some("gemini-4-neon-high".to_owned()))
        );
    }

    #[test]
    fn execute_goal_direct_fails_fast_without_verify_command() {
        let dir = TempDirGuard::new("dingo-goal-direct-fail");
        let opts = GoalOptions {
            goal: "Do work".to_owned(),
            ..GoalOptions::default()
        };
        let err = execute_goal_direct(&dir.0, &dir.0, &opts, None)
            .expect_err("direct goal without verify must fail fast");
        assert!(err.contains("--verify"));
    }

    #[test]
    fn goal_cancellation_stops_loop_before_next_iteration() {
        let dir = TempDirGuard::new("dingo-goal-cancel");
        let db_path = dir.0.join("state.db");
        let store = SqliteStore::open(&db_path).expect("open db");
        let root = insert_dummy_run(&store, "root-cancel", None);
        store
            .set_todos(
                &root.id,
                &[TodoItem {
                    id: "1".to_owned(),
                    content: "pending step".to_owned(),
                    status: TodoStatus::Pending,
                }],
            )
            .expect("seed todo");

        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_in_verifier = Arc::clone(&cancel_flag);
        let ran_iterations: RefCell<Vec<u32>> = RefCell::new(Vec::new());
        let observed: RefCell<Vec<u32>> = RefCell::new(Vec::new());

        let opts = GoalOptions {
            goal: "Long task".to_owned(),
            max_iterations: 5,
            max_no_progress: 3,
            ..GoalOptions::default()
        };

        let res = execute_goal_with_observer_cancellable(
            &db_path,
            Some(root.id),
            &opts,
            Some(cancel_flag),
            &|iter, _prompt, parent| {
                ran_iterations.borrow_mut().push(iter);
                let s = SqliteStore::open(&db_path).unwrap();
                Ok(insert_dummy_run(
                    &s,
                    &format!("cancel-it-{iter}"),
                    parent.as_deref(),
                ))
            },
            &|_rec| {
                // Trigger cancellation during iteration 1 verification; iteration 2 must not start.
                cancel_in_verifier.store(true, Ordering::Relaxed);
                Ok(())
            },
            &|outcome| observed.borrow_mut().push(outcome.iteration),
        )
        .expect("goal cancel");

        assert!(!res.succeeded);
        assert!(res.cancelled);
        assert!(res.stop_reason.contains("cancelled"));
        assert_eq!(*ran_iterations.borrow(), vec![1]);
        assert_eq!(*observed.borrow(), vec![1]);
    }

    #[test]
    fn goal_cancellation_before_first_iteration_runs_zero_iterations() {
        let dir = TempDirGuard::new("dingo-goal-precancel");
        let db_path = dir.0.join("state.db");
        let _store = SqliteStore::open(&db_path).expect("open db");

        let cancel_flag = Arc::new(AtomicBool::new(true));
        let opts = GoalOptions {
            goal: "Never starts".to_owned(),
            max_iterations: 3,
            ..GoalOptions::default()
        };

        let res = execute_goal_with_observer_cancellable(
            &db_path,
            None,
            &opts,
            Some(cancel_flag),
            &|_iter, _prompt, _parent| panic!("runner must not execute when pre-cancelled"),
            &|_rec| panic!("verifier must not execute when pre-cancelled"),
            &|_outcome| panic!("observer must not fire when pre-cancelled"),
        )
        .expect("pre-cancelled goal");

        assert!(!res.succeeded);
        assert!(res.cancelled);
        assert!(res.iterations.is_empty());
        assert!(res.stop_reason.contains("cancelled"));
    }

    #[test]
    fn verify_goal_record_cancellable_terminates_running_command() {
        let dir = TempDirGuard::new("dingo-goal-verify-cancel");
        let db_path = dir.0.join("state.db");
        let store = SqliteStore::open(&db_path).expect("open db");
        let rec = insert_dummy_run(&store, "run-v-cancel", None);

        let cancel_flag = Arc::new(AtomicBool::new(false));
        let trigger = Arc::clone(&cancel_flag);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(80));
            trigger.store(true, Ordering::Relaxed);
        });

        let slow_command = if cfg!(windows) {
            "ping -n 11 127.0.0.1 > nul"
        } else {
            "sleep 10"
        };
        let err = verify_goal_record_cancellable(
            &db_path,
            &dir.0,
            &rec,
            Some(slow_command),
            &[],
            false,
            Some(&cancel_flag),
        )
        .expect_err("verification must fail when cancelled");
        handle.join().expect("join cancel thread");
        assert!(err.contains("cancelled"), "unexpected error: {err}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn cancellable_goal_verification_stays_inside_the_sandbox() {
        // Temporary directories stay writable in the sandbox, so work next to the build output.
        let exe = env::current_exe().expect("test binary path");
        let dir =
            TempDirGuard(exe.with_file_name(format!("dingo-goal-sandbox-{}", std::process::id())));
        fs::create_dir_all(&dir.0).expect("create work dir");
        let db_path = dir.0.join("state.db");
        let store = SqliteStore::open(&db_path).expect("open db");
        let rec = insert_dummy_run(&store, "run-v-sandbox", None);
        let marker = dir.0.join("written");
        let command = format!("touch '{}'", marker.display());
        let verify = || {
            let flag = Arc::new(AtomicBool::new(false));
            verify_goal_record_cancellable(
                &db_path,
                &dir.0,
                &rec,
                Some(&command),
                &[],
                false,
                Some(&flag),
            )
        };

        {
            let _sandbox = crate::sandbox::enter_sandbox(
                crate::sandbox::SandboxMode::ReadOnly,
                Vec::new(),
                Default::default(),
            );
            verify().expect_err("a read-only sandbox must stop the write");
        }
        assert!(!marker.exists(), "verification ran outside the sandbox");
        verify().expect("the command itself works");
        assert!(marker.exists());
    }
}
