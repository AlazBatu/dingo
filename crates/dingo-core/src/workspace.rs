//! Git worktree isolation, merge policy contracts, and deterministic verification.

use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::process::{run_command_capture, RunCommandOptions};

/// Determines whether a verified run requires explicit merge approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergePolicy {
    #[default]
    ManualApproval,
    AutoMerge,
}

impl MergePolicy {
    /// Returns the canonical snake_case representation for persistence.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ManualApproval => "manual_approval",
            Self::AutoMerge => "auto_merge",
        }
    }
}

/// Error returned when parsing an unknown merge policy value.
#[derive(Debug, Error, PartialEq, Eq)]
#[error("invalid merge policy '{0}'")]
pub struct ParseMergePolicyError(String);

impl FromStr for MergePolicy {
    type Err = ParseMergePolicyError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "manual_approval" => Ok(Self::ManualApproval),
            "auto_merge" => Ok(Self::AutoMerge),
            other => Err(ParseMergePolicyError(other.to_owned())),
        }
    }
}

/// Captured outcome of running a single deterministic verification command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationResult {
    pub command: String,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub passed: bool,
    /// The command was skipped, so it neither passed nor failed; `stderr` says why.
    #[serde(default)]
    pub not_run: bool,
}

/// Why a repo's verification command was skipped. Agents read this in run results, so it does
/// not say how to approve; `VerifyConfig::require_approved` tells the user.
pub const VERIFY_NOT_APPROVED: &str =
    "the user has not approved the [verify] commands in .dingo/config.toml";

impl VerificationResult {
    /// Exit code stored for a command that never ran. No process can report it on Unix.
    pub(crate) const NOT_RUN_EXIT_CODE: i32 = i32::MIN;

    /// Records that `command` was skipped because its config is not approved.
    pub fn not_approved(command: &str) -> Self {
        Self {
            command: command.to_owned(),
            exit_code: Self::NOT_RUN_EXIT_CODE,
            stdout: String::new(),
            stderr: VERIFY_NOT_APPROVED.to_owned(),
            passed: false,
            not_run: true,
        }
    }

    /// Whether the command ran and did not succeed.
    pub fn failed(&self) -> bool {
        !self.passed && !self.not_run
    }

    /// `PASS`, `FAIL`, or `NOT RUN`.
    pub fn label(&self) -> &'static str {
        match (self.passed, self.not_run) {
            (true, _) => "PASS",
            (false, true) => "NOT RUN",
            (false, false) => "FAIL",
        }
    }

    /// The exit code, or why the command did not run.
    pub fn detail(&self) -> String {
        if self.not_run {
            self.stderr.clone()
        } else {
            format!("exit {}", self.exit_code)
        }
    }
}

/// Detected git repository metadata for creating isolated worktrees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitRepoInfo {
    pub repo_root: PathBuf,
    pub base_branch: String,
    pub base_commit: String,
}

/// Handle to an active isolated git worktree created for a single run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeHandle {
    pub repo_root: PathBuf,
    pub worktree_path: PathBuf,
    pub branch_name: String,
    pub base_branch: String,
    pub base_commit: String,
}

/// Errors returned while running verification commands or managing workspaces.
#[derive(Debug, Error)]
pub enum WorkspaceError {
    #[error("failed to execute workspace command: {0}")]
    Io(#[from] std::io::Error),

    #[error("git {action} failed: {stderr}")]
    GitFailed { action: String, stderr: String },

    #[error("{0} is not inside a git repository")]
    NotAGitRepo(PathBuf),

    /// Restoring a checkpoint's files would discard work the checkpoint does not cover.
    #[error("cannot restore files: {0}. No files were changed. To rewind only the conversation, use `dingo rewind <run> --keep-files` or clear \"Revert file changes\" in the Undo dialog")]
    RewindRefused(String),
}

fn run_git_raw(dir: &Path, args: &[&str]) -> Result<String, WorkspaceError> {
    let output = Command::new("git").args(args).current_dir(dir).output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let detail = if stderr.is_empty() { stdout } else { stderr };
        return Err(WorkspaceError::GitFailed {
            action: args.join(" "),
            stderr: detail,
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .trim_end_matches(['\r', '\n'])
        .to_owned())
}

fn run_git(dir: &Path, args: &[&str]) -> Result<String, WorkspaceError> {
    Ok(run_git_raw(dir, args)?.trim().to_owned())
}

/// Detects whether `dir` belongs to a git repository with at least one commit (`HEAD`).
pub fn detect_git_repo(dir: &Path) -> Option<GitRepoInfo> {
    let repo_root = run_git(dir, &["rev-parse", "--show-toplevel"]).ok()?;
    let base_commit = run_git(dir, &["rev-parse", "--verify", "HEAD"]).ok()?;
    let branch = run_git(dir, &["rev-parse", "--abbrev-ref", "HEAD"]).ok()?;
    let base_branch = if branch == "HEAD" {
        base_commit.clone()
    } else {
        branch
    };

    Some(GitRepoInfo {
        repo_root: PathBuf::from(repo_root),
        base_branch,
        base_commit,
    })
}

/// Creates an isolated git worktree `<data_dir>/worktrees/<short_id>` on branch `dingo/<short_id>`.
pub fn create_worktree(
    repo: &GitRepoInfo,
    data_dir: &Path,
    run_id: &str,
) -> Result<WorktreeHandle, WorkspaceError> {
    let short_id: String = run_id.chars().take(8).collect();
    let worktrees_dir = data_dir.join("worktrees");
    fs::create_dir_all(&worktrees_dir)?;

    let worktree_path = worktrees_dir.join(&short_id);
    let branch_name = format!("dingo/{short_id}");

    let worktree_str = worktree_path.to_string_lossy().into_owned();
    run_git(
        &repo.repo_root,
        &[
            "worktree",
            "add",
            "-b",
            &branch_name,
            &worktree_str,
            &repo.base_commit,
        ],
    )?;

    Ok(WorktreeHandle {
        repo_root: repo.repo_root.clone(),
        worktree_path,
        branch_name,
        base_branch: repo.base_branch.clone(),
        base_commit: repo.base_commit.clone(),
    })
}

/// Reconstructs a [`WorktreeHandle`] from persisted run metadata for follow-up runs.
pub fn reconstruct_worktree_handle(
    project_root: &Path,
    worktree_path: &Path,
    branch_name: &str,
    base_branch: &str,
) -> Option<WorktreeHandle> {
    if !worktree_path.exists() {
        return None;
    }
    let repo_root_str = run_git(project_root, &["rev-parse", "--show-toplevel"]).ok()?;
    let repo_root = PathBuf::from(repo_root_str);
    let base_commit = run_git(&repo_root, &["merge-base", base_branch, branch_name])
        .or_else(|_| run_git(&repo_root, &["rev-parse", "--verify", base_branch]))
        .ok()?;
    Some(WorktreeHandle {
        repo_root,
        worktree_path: worktree_path.to_path_buf(),
        branch_name: branch_name.to_owned(),
        base_branch: base_branch.to_owned(),
        base_commit,
    })
}

/// Stages and commits any uncommitted changes in the worktree, returning `true` if commits exist ahead of `base_commit`.
pub fn commit_worktree_changes(
    handle: &WorktreeHandle,
    message: &str,
) -> Result<bool, WorkspaceError> {
    let status = run_git(&handle.worktree_path, &["status", "--porcelain"])?;
    if !status.is_empty() {
        run_git(&handle.worktree_path, &["add", "-A"])?;
        run_git(
            &handle.worktree_path,
            &[
                "-c",
                "user.name=dingo",
                "-c",
                "user.email=dingo@local",
                "commit",
                "-m",
                message,
            ],
        )?;
    }

    let range = format!("{}..HEAD", handle.base_commit);
    let count_str = run_git(&handle.worktree_path, &["rev-list", "--count", &range])?;
    let count: u64 = count_str.trim().parse().unwrap_or(0);
    Ok(count > 0)
}

/// Lists repo-relative paths changed in the worktree.
///
/// Combines uncommitted `git status --porcelain` entries (rename `old -> new` maps to `new`) with
/// `git diff --name-only <base_commit>..HEAD`, deduplicated in first-seen order.
pub fn worktree_changed_paths(handle: &WorktreeHandle) -> Result<Vec<String>, WorkspaceError> {
    let mut paths: Vec<String> = Vec::new();
    let mut push_unique = |path: &str| {
        let trimmed = path.trim();
        if !trimmed.is_empty() && !paths.iter().any(|seen| seen == trimmed) {
            paths.push(trimmed.to_owned());
        }
    };

    let status = run_git_raw(
        &handle.worktree_path,
        &["-c", "core.quotepath=false", "status", "--porcelain"],
    )?;
    for line in status.lines() {
        // Porcelain v1: "XY <path>" or "XY <old> -> <new>".
        let entry = line.get(3..).unwrap_or("").trim();
        if entry.is_empty() {
            continue;
        }
        let path = entry.rsplit(" -> ").next().unwrap_or(entry);
        push_unique(path);
    }

    let range = format!("{}..HEAD", handle.base_commit);
    let diff = run_git_raw(
        &handle.worktree_path,
        &["-c", "core.quotepath=false", "diff", "--name-only", &range],
    )?;
    for line in diff.lines() {
        push_unique(line);
    }

    Ok(paths)
}

/// The base a run's branch is compared with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffBase {
    pub name: String,
    /// The recorded base branch, when it no longer exists and `name` stands in for it.
    pub missing: Option<String>,
}

/// Why a run's changes cannot be shown.
#[derive(Debug, Error)]
pub enum DiffBaseError {
    #[error("The branch '{0}' no longer exists, so its changes cannot be shown.")]
    BranchMissing(String),
    #[error("The base branch '{0}' no longer exists, and this repository has no default branch to compare with.")]
    BaseMissing(String),
    #[error(transparent)]
    Workspace(#[from] WorkspaceError),
}

/// Picks the base to diff `branch` against. Base branches are often merged and deleted while
/// the run stays, so a missing one falls back to the repository's default branch.
pub fn resolve_diff_base(
    repo_root: &Path,
    recorded: &str,
    branch: &str,
) -> Result<DiffBase, DiffBaseError> {
    let resolves = |name: &str| {
        let commit = format!("{name}^{{commit}}");
        run_git(
            repo_root,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                "--end-of-options",
                &commit,
            ],
        )
        .is_ok()
    };
    if !resolves(branch) {
        // A deleted project folder must not be reported as a deleted branch.
        run_git(repo_root, &["rev-parse", "--git-dir"])?;
        return Err(DiffBaseError::BranchMissing(branch.to_owned()));
    }
    if resolves(recorded) {
        return Ok(DiffBase {
            name: recorded.to_owned(),
            missing: None,
        });
    }
    // Runs merge into local branches, which may be far ahead of `origin`, so the local copy of
    // the default branch gives the smaller, true diff.
    let remote_default = run_git(
        repo_root,
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
    )
    .unwrap_or_else(|_| "main".to_owned());
    let local_default = remote_default.strip_prefix("origin/").unwrap_or("main");
    let stand_in = [local_default, &remote_default, "main", "master"]
        .into_iter()
        .find(|name| resolves(name));
    match stand_in {
        Some(name) => Ok(DiffBase {
            name: name.to_owned(),
            missing: Some(recorded.to_owned()),
        }),
        None => Err(DiffBaseError::BaseMissing(recorded.to_owned())),
    }
}

/// Returns the `git diff` (or `--stat`) between `base_ref` and `branch_name`.
pub fn diff_worktree_branch(
    repo_root: &Path,
    base_ref: &str,
    branch_name: &str,
    stat_only: bool,
) -> Result<String, WorkspaceError> {
    let range = format!("{base_ref}...{branch_name}");
    // Pin every output-affecting option so the same commits always produce byte-identical text,
    // regardless of user/global git config (color, prefixes, renames, abbrev, external diff).
    let mut args = vec!["diff"];
    args.extend_from_slice(DETERMINISTIC_DIFF_FLAGS);
    if stat_only {
        args.push("--stat");
    }
    args.push(&range);
    run_git(repo_root, &args)
}

/// Per-file counts for the inspector. Git uses "-" for binary files.
#[derive(Debug, Serialize)]
pub struct FileStat {
    pub name: String,
    pub add: Option<u64>,
    pub del: Option<u64>,
}

/// Use the same branch range as the review pane without generating a patch.
pub fn branch_file_stats(
    repo_root: &Path,
    base_ref: &str,
    branch_name: &str,
) -> Result<Vec<FileStat>, WorkspaceError> {
    let range = format!("{base_ref}...{branch_name}");
    let mut args = vec!["diff"];
    args.extend_from_slice(DETERMINISTIC_DIFF_FLAGS);
    args.extend(["--numstat", "-z", &range]);
    let output = run_git(repo_root, &args)?;
    Ok(output
        .split_terminator('\0')
        .filter_map(|record| {
            let mut fields = record.splitn(3, '\t');
            Some(FileStat {
                add: fields.next()?.parse().ok(),
                del: fields.next()?.parse().ok(),
                name: fields.next()?.to_owned(),
            })
        })
        .collect())
}

/// Flags that make `git diff` output independent of user configuration.
const DETERMINISTIC_DIFF_FLAGS: &[&str] = &[
    "--no-color",
    "--no-ext-diff",
    "--no-textconv",
    "--no-renames",
    "--full-index",
    "--diff-algorithm=myers",
    "--src-prefix=a/",
    "--dst-prefix=b/",
];

/// Merges `branch_name` into `base_branch` in `repo_root`, then cleans up the worktree and branch.
pub fn merge_worktree_branch(
    repo_root: &Path,
    worktree_path: Option<&Path>,
    branch_name: &str,
    base_branch: &str,
) -> Result<(), WorkspaceError> {
    merge_worktree_branch_with_options(repo_root, worktree_path, branch_name, base_branch, false)
}

/// Summarizes `git status --porcelain` output for an error message: the number of paths plus the
/// first few, so a blocked merge names what to commit or stash instead of only saying "dirty".
fn summarize_porcelain(porcelain: &str) -> String {
    const MAX_LISTED: usize = 5;
    let paths: Vec<&str> = porcelain
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.get(3..).unwrap_or(line).trim())
        .filter(|path| !path.is_empty())
        .collect();
    if paths.is_empty() {
        return "no paths reported".to_owned();
    }
    let listed: Vec<&str> = paths.iter().take(MAX_LISTED).copied().collect();
    let extra = paths.len().saturating_sub(listed.len());
    let mut out = format!("{} path(s): {}", paths.len(), listed.join(", "));
    if extra > 0 {
        out.push_str(&format!(" (+{extra} more)"));
    }
    out
}

// Keep locks outside tracked files. Linked worktrees have distinct git dirs and
// share one common dir. Closing the file releases the OS lock even after a crash.
fn git_lock(dir: &Path, flag: &str, name: &str) -> Result<fs::File, WorkspaceError> {
    let git_dir = run_git(dir, &["rev-parse", flag])?;
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join(git_dir).join(name))?;
    crate::process::lock_file_exclusive(&file)?;
    Ok(file)
}

pub(crate) fn lock_writer(path: &Path) -> Result<fs::File, WorkspaceError> {
    git_lock(path, "--absolute-git-dir", "dingo-writer.lock")
}

fn merge_locks(
    repo: &Path,
    wt: Option<&Path>,
) -> Result<(Option<fs::File>, fs::File), WorkspaceError> {
    let writer = wt.filter(|p| p.exists()).map(lock_writer).transpose()?;
    Ok((
        writer,
        git_lock(repo, "--git-common-dir", "dingo-merge.lock")?,
    ))
}

/// Merges `branch_name` into `base_branch` (optionally squashing commits), then cleans up worktree and branch.
pub fn merge_worktree_branch_with_options(
    repo_root: &Path,
    worktree_path: Option<&Path>,
    branch_name: &str,
    base_branch: &str,
    squash: bool,
) -> Result<(), WorkspaceError> {
    let _locks = merge_locks(repo_root, worktree_path)?;
    merge_locked(repo_root, worktree_path, branch_name, base_branch, squash)
}

fn merge_locked(
    repo_root: &Path,
    worktree_path: Option<&Path>,
    branch_name: &str,
    base_branch: &str,
    squash: bool,
) -> Result<(), WorkspaceError> {
    let dirty = run_git_raw(
        repo_root,
        &["-c", "core.quotepath=false", "status", "--porcelain"],
    )?;
    if !dirty.trim().is_empty() {
        return Err(WorkspaceError::GitFailed {
            action: "merge preflight".to_owned(),
            stderr: format!(
                "repository working tree is dirty; commit or stash changes before merging ({})",
                summarize_porcelain(&dirty)
            ),
        });
    }

    if let Some(wt_path) = worktree_path {
        if worktree_has_uncommitted_changes(wt_path) {
            return Err(WorkspaceError::GitFailed {
                action: "merge preflight".to_owned(),
                stderr: "worktree has uncommitted changes; commit or discard them before merging"
                    .to_owned(),
            });
        }
    }

    let current_branch = run_git(repo_root, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    if current_branch != base_branch {
        return Err(WorkspaceError::GitFailed {
            action: "merge preflight".to_owned(),
            stderr: format!(
                "checked-out branch is '{current_branch}', expected '{base_branch}'; checkout '{base_branch}' before merging"
            ),
        });
    }

    if squash {
        if let Err(err) = run_git(repo_root, &["merge", "--squash", branch_name]) {
            let _ = run_git(repo_root, &["reset", "--merge"]);
            return Err(err);
        }
        let has_staged = !Command::new("git")
            .args(["diff", "--cached", "--quiet"])
            .current_dir(repo_root)
            .status()?
            .success();
        if has_staged {
            let msg = format!("Squash merge {branch_name} via Dingo");
            if let Err(err) = run_git(
                repo_root,
                &[
                    "-c",
                    "user.name=dingo",
                    "-c",
                    "user.email=dingo@local",
                    "commit",
                    "-m",
                    &msg,
                ],
            ) {
                let _ = run_git(repo_root, &["reset", "--merge"]);
                return Err(err);
            }
        }
    } else {
        let merge_msg = format!("Merge {branch_name} via Dingo");
        if let Err(err) = run_git(
            repo_root,
            &[
                "-c",
                "user.name=dingo",
                "-c",
                "user.email=dingo@local",
                "merge",
                "--no-ff",
                branch_name,
                "-m",
                &merge_msg,
            ],
        ) {
            if run_git(repo_root, &["merge", "--abort"]).is_err() {
                let _ = run_git(repo_root, &["reset", "--merge"]);
            }
            return Err(err);
        }
    }

    let _ = backup_branch_to_trash(repo_root, branch_name);

    if let Some(wt_path) = worktree_path {
        if wt_path.exists() {
            let wt_str = wt_path.to_string_lossy().into_owned();
            run_git(repo_root, &["worktree", "remove", "--force", &wt_str])?;
        }
    }

    let ref_name = format!("refs/heads/{branch_name}");
    if run_git(repo_root, &["show-ref", "--verify", "--quiet", &ref_name]).is_ok() {
        let delete_flag = if squash { "-D" } else { "-d" };
        run_git(repo_root, &["branch", delete_flag, branch_name])?;
    }

    Ok(())
}

/// Snapshot metadata produced by [`create_checkpoint`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointInfo {
    pub ref_name: String,
    pub commit_sha: String,
    /// Top level of the work tree the snapshot covers.
    pub work_tree: PathBuf,
}

/// Message line of a snapshot commit naming what `HEAD` pointed at: a branch ref, or `HEAD`
/// itself when it was detached.
const CHECKPOINT_HEAD_KEY: &str = "Checkpoint-Head: ";

fn run_git_with_index(
    dir: &Path,
    index_file: &Path,
    args: &[&str],
) -> Result<String, WorkspaceError> {
    let output = Command::new("git")
        .args(args)
        .env("GIT_INDEX_FILE", index_file)
        .current_dir(dir)
        .output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let detail = if stderr.is_empty() { stdout } else { stderr };
        return Err(WorkspaceError::GitFailed {
            action: args.join(" "),
            stderr: detail,
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// The branch ref `HEAD` points at, or `HEAD` when it is detached.
fn head_ref(dir: &Path) -> String {
    run_git(dir, &["symbolic-ref", "--quiet", "HEAD"]).unwrap_or_else(|_| "HEAD".to_owned())
}

/// The commit `HEAD` points at.
pub(crate) fn head_commit(dir: &Path) -> Result<String, WorkspaceError> {
    run_git(dir, &["rev-parse", "--verify", "HEAD"])
}

/// Snapshots the whole work tree that contains `work_dir` (including untracked files) as a
/// commit whose only parent is the current `HEAD`, without touching `HEAD`, the index, or the
/// working tree.
pub fn create_checkpoint(
    work_dir: &Path,
    run_id: &str,
    turn_seq: u32,
) -> Result<CheckpointInfo, WorkspaceError> {
    let Some(repo) = detect_git_repo(work_dir) else {
        return Err(WorkspaceError::NotAGitRepo(work_dir.to_path_buf()));
    };
    let (work_tree, head_sha) = (repo.repo_root, repo.base_commit);

    let short_id = &run_id[..run_id.len().min(8)];
    let ref_name = format!("refs/dingo/checkpoints/{short_id}/{turn_seq}");
    let msg = format!(
        "dingo checkpoint {short_id}#{turn_seq}\n\n{CHECKPOINT_HEAD_KEY}{}",
        head_ref(&work_tree)
    );
    let commit_sha = snapshot_commit(&work_tree, &head_sha, &msg)?;
    run_git(&work_tree, &["update-ref", &ref_name, &commit_sha])?;
    Ok(CheckpointInfo {
        ref_name,
        commit_sha,
        work_tree,
    })
}

/// Commits the current files of `work_tree` on top of `parent` without moving any branch.
fn snapshot_commit(
    work_tree: &Path,
    parent: &str,
    message: &str,
) -> Result<String, WorkspaceError> {
    let tree = snapshot_tree(work_tree)?;
    run_git(
        work_tree,
        &[
            "-c",
            "user.name=dingo",
            "-c",
            "user.email=dingo@local",
            "commit-tree",
            &tree,
            "-p",
            parent,
            "-m",
            message,
        ],
    )
}

/// Writes the files of `work_tree`, including untracked ones, as a tree object.
fn snapshot_tree(work_tree: &Path) -> Result<String, WorkspaceError> {
    // The flags override user config that hides changes. A clean tree needs no re-hashing.
    let status = run_git(
        work_tree,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain",
            "--untracked-files=normal",
            "--ignore-submodules=dirty",
        ],
    )?;
    if status.is_empty() {
        return run_git(work_tree, &["rev-parse", "HEAD^{tree}"]);
    }
    let idx_path = env::temp_dir().join(format!("dingo-idx-{}", Uuid::new_v4()));
    let tree = run_git_with_index(work_tree, &idx_path, &["read-tree", "HEAD"])
        .and_then(|_| run_git_with_index(work_tree, &idx_path, &["add", "-A"]))
        .and_then(|_| run_git_with_index(work_tree, &idx_path, &["write-tree"]));
    let _ = fs::remove_file(&idx_path);
    tree
}

/// Deletes a checkpoint's ref in `repo`, unless a newer snapshot has taken the name over.
pub(crate) fn delete_checkpoint_ref(repo: &Path, ref_name: &str, commit_sha: &str) {
    let _ = run_git(repo, &["update-ref", "-d", ref_name, commit_sha]);
}

/// The commits one turn made: everything reachable from `head_after` but not from the commit
/// `checkpoint_sha` was taken on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnCommits {
    pub checkpoint_sha: String,
    pub head_after: String,
}

/// Restores the files of `work_dir` to a [`create_checkpoint`] snapshot, removes untracked
/// files created after it, and puts `HEAD` back on the commit the snapshot was taken from.
/// The branch never points at the snapshot commit itself. The state it discards, commits
/// included, is first saved under `refs/dingo/trash/rewind-*`.
///
/// A snapshot belongs to one work tree, one branch, and the history it was taken on, so this
/// changes nothing and fails when:
/// - `work_dir` is not the top level of a git work tree (a stale directory must never resolve
///   to an enclosing repository);
/// - another branch is checked out;
/// - the snapshot's base commit is no longer in the branch's history;
/// - the branch has a newer commit that no turn in `own_turns` made.
pub fn rewind_to_checkpoint(
    work_dir: &Path,
    commit_sha: &str,
    own_turns: &[TurnCommits],
) -> Result<(), WorkspaceError> {
    let base = format!("{commit_sha}^");
    ensure_rewind_is_safe(work_dir, commit_sha, &base, own_turns)?;
    let discarded = snapshot_commit(work_dir, "HEAD", "dingo: state discarded by a rewind")?;
    let trash_ref = format!("refs/dingo/trash/rewind-{}", Uuid::new_v4());
    run_git(work_dir, &["update-ref", &trash_ref, &discarded])?;
    run_git(work_dir, &["read-tree", "-u", "--reset", commit_sha])?;
    // One undeletable file must not leave `HEAD` and the index on the later commits.
    let cleaned = run_git(work_dir, &["clean", "-fd"]);
    run_git(work_dir, &["reset", "-q", "--mixed", &base])?;
    cleaned.map(drop)
}

fn ensure_rewind_is_safe(
    work_dir: &Path,
    commit_sha: &str,
    base: &str,
    own_turns: &[TurnCommits],
) -> Result<(), WorkspaceError> {
    let refuse = |why: String| Err(WorkspaceError::RewindRefused(why));
    let toplevel = run_git(work_dir, &["rev-parse", "--show-toplevel"])?;
    if fs::canonicalize(&toplevel)? != fs::canonicalize(work_dir)? {
        return refuse(format!(
            "{} is not the root of a git work tree",
            work_dir.display()
        ));
    }

    let message = run_git(work_dir, &["show", "-s", "--format=%B", commit_sha])?;
    let Some(taken_on) = message
        .lines()
        .find_map(|line| line.strip_prefix(CHECKPOINT_HEAD_KEY))
    else {
        return refuse("the checkpoint does not record its branch".to_owned());
    };
    let current = head_ref(work_dir);
    if current != taken_on {
        let name = |head: &str| match head.strip_prefix("refs/heads/") {
            Some(branch) => format!("branch '{branch}'"),
            None => "a detached HEAD".to_owned(),
        };
        return refuse(format!(
            "the checkpoint was taken on {}, but {} is checked out",
            name(taken_on),
            name(&current)
        ));
    }

    if run_git(work_dir, &["merge-base", "--is-ancestor", base, "HEAD"]).is_err() {
        return refuse("the branch history was rewritten after the checkpoint".to_owned());
    }
    let commits_since = |from: &str, to: &str| {
        run_git(work_dir, &["rev-list", to, &format!("^{from}")])
            .map(|out| out.lines().map(str::to_owned).collect::<Vec<_>>())
    };
    let own: HashSet<String> = own_turns
        .iter()
        .filter_map(|turn| {
            commits_since(&format!("{}^", turn.checkpoint_sha), &turn.head_after).ok()
        })
        .flatten()
        .collect();
    let mut foreign = commits_since(base, "HEAD")?;
    foreign.retain(|sha| !own.contains(sha));
    if let Some(newest) = foreign.first() {
        let subject = run_git(work_dir, &["show", "-s", "--format=%h %s", newest])?;
        return refuse(format!(
            "{} commit(s) made after the checkpoint would be lost, the newest being \"{subject}\"",
            foreign.len()
        ));
    }
    Ok(())
}

/// Input entry for [`process_merge_queue`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeQueueItem {
    pub run_id: String,
    pub worktree_path: PathBuf,
    pub branch_name: String,
    pub base_branch: String,
}

/// Per-item status returned by [`process_merge_queue`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeQueueStatus {
    Merged,
    Conflict(String),
    VerificationFailed(String),
    /// Left unmerged because its checks could not run; says why.
    NotVerified(String),
    Error(String),
}

/// Result of attempting to rebase, verify, and merge one branch in [`process_merge_queue`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeQueueOutcome {
    pub run_id: String,
    pub branch_name: String,
    pub status: MergeQueueStatus,
}

/// Why the merge queue cannot verify a branch whose worktree directory is gone.
pub(crate) fn missing_worktree(worktree_path: &Path, branch_name: &str) -> Option<String> {
    (!worktree_path.exists()).then(|| {
        format!(
            "its worktree is missing, so its checks cannot run; restore it with `git worktree add --force '{}' {branch_name}`",
            worktree_path.display()
        )
    })
}

/// Sequentially rebases each worktree onto `base_branch`, runs verification commands, and merges
/// cleanly. A branch whose worktree is gone can be neither rebased nor verified, so it is not merged.
pub fn process_merge_queue(
    repo_root: &Path,
    items: &[MergeQueueItem],
    verify_commands: &[String],
    squash: bool,
) -> Vec<MergeQueueOutcome> {
    let mut outcomes = Vec::with_capacity(items.len());
    for item in items {
        let _locks = match merge_locks(repo_root, Some(&item.worktree_path)) {
            Ok(locks) => locks,
            Err(err) => {
                outcomes.push(MergeQueueOutcome {
                    run_id: item.run_id.clone(),
                    branch_name: item.branch_name.clone(),
                    status: MergeQueueStatus::Error(err.to_string()),
                });
                continue;
            }
        };
        if let Some(reason) = missing_worktree(&item.worktree_path, &item.branch_name) {
            outcomes.push(MergeQueueOutcome {
                run_id: item.run_id.clone(),
                branch_name: item.branch_name.clone(),
                status: MergeQueueStatus::NotVerified(reason),
            });
            continue;
        }
        if let Err(err) = run_git(
            &item.worktree_path,
            &[
                "-c",
                "user.name=dingo",
                "-c",
                "user.email=dingo@local",
                "rebase",
                &item.base_branch,
            ],
        ) {
            let _ = run_git(&item.worktree_path, &["rebase", "--abort"]);
            outcomes.push(MergeQueueOutcome {
                run_id: item.run_id.clone(),
                branch_name: item.branch_name.clone(),
                status: MergeQueueStatus::Conflict(err.to_string()),
            });
            continue;
        }
        if !verify_commands.is_empty() {
            let results = run_verification_commands_with_options_in_project(
                &item.worktree_path,
                repo_root,
                verify_commands,
                DEFAULT_VERIFY_TIMEOUT,
                None,
            );
            if let Some(failed) = results.into_iter().find(|r| !r.passed) {
                outcomes.push(MergeQueueOutcome {
                    run_id: item.run_id.clone(),
                    branch_name: item.branch_name.clone(),
                    status: MergeQueueStatus::VerificationFailed(failed.command),
                });
                continue;
            }
        }

        match merge_locked(
            repo_root,
            Some(&item.worktree_path),
            &item.branch_name,
            &item.base_branch,
            squash,
        ) {
            Ok(()) => outcomes.push(MergeQueueOutcome {
                run_id: item.run_id.clone(),
                branch_name: item.branch_name.clone(),
                status: MergeQueueStatus::Merged,
            }),
            Err(err) => outcomes.push(MergeQueueOutcome {
                run_id: item.run_id.clone(),
                branch_name: item.branch_name.clone(),
                status: MergeQueueStatus::Error(err.to_string()),
            }),
        }
    }
    outcomes
}

/// Ensures `entry` is listed in `<repo>/.git/info/exclude` (no-op outside a git repo).
pub fn ensure_git_info_exclude(project_root: &Path, entry: &str) {
    let trimmed = entry.trim();
    if trimmed.is_empty() {
        return;
    }
    let Ok(exclude_rel) = run_git(project_root, &["rev-parse", "--git-path", "info/exclude"])
    else {
        return;
    };
    let exclude_path = {
        let p = PathBuf::from(exclude_rel.trim());
        if p.is_absolute() {
            p
        } else {
            project_root.join(p)
        }
    };
    if let Some(parent) = exclude_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let existing = fs::read_to_string(&exclude_path).unwrap_or_default();
    if existing.lines().any(|line| line.trim() == trimmed) {
        return;
    }
    let mut updated = existing;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push_str(trimmed);
    updated.push('\n');
    let _ = fs::write(&exclude_path, updated);
}

/// Returns `true` when `wt_path` exists and has staged, unstaged, or untracked files.
pub fn worktree_has_uncommitted_changes(wt_path: &Path) -> bool {
    if !wt_path.exists() {
        return false;
    }
    match run_git(wt_path, &["status", "--porcelain"]) {
        Ok(out) => !out.trim().is_empty(),
        Err(_) => false,
    }
}

/// Returns `true` when `branch_name` has commits not reachable from `base_branch`.
pub fn branch_has_unmerged_commits(repo_root: &Path, branch_name: &str, base_branch: &str) -> bool {
    let ref_name = format!("refs/heads/{branch_name}");
    if run_git(repo_root, &["show-ref", "--verify", "--quiet", &ref_name]).is_err() {
        return false;
    }
    let range = format!("{base_branch}..{branch_name}");
    match run_git(repo_root, &["rev-list", "--count", &range]) {
        Ok(count) => count.trim().parse::<u64>().unwrap_or(0) > 0,
        Err(_) => false,
    }
}

/// Saves a backup ref under `refs/dingo/trash/<branch>-<ts>` before a branch is deleted.
pub fn backup_branch_to_trash(repo_root: &Path, branch_name: &str) -> Option<String> {
    let ref_name = format!("refs/heads/{branch_name}");
    let sha = run_git(repo_root, &["rev-parse", "--verify", &ref_name]).ok()?;
    let sha = sha.trim();
    if sha.is_empty() {
        return None;
    }
    let sanitized: String = branch_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let trash_ref = format!("refs/dingo/trash/{sanitized}-{ts}");
    run_git(repo_root, &["update-ref", &trash_ref, sha]).ok()?;
    Some(trash_ref)
}

/// Checked cleanup of a run's isolated dingo worktree and `dingo/*` branch.
///
/// Unless `force` is `true`, refuses to remove worktrees with uncommitted changes or branches
/// with unmerged commits. Always backs up the deleted branch under `refs/dingo/trash/`.
pub fn cleanup_unshared_worktree_checked(
    project_root: &Path,
    worktree_path: Option<&Path>,
    branch_name: Option<&str>,
    is_shared: bool,
    force: bool,
) -> Result<bool, String> {
    if is_shared {
        return Ok(false);
    }
    let (Some(wt_path), Some(branch)) = (worktree_path, branch_name) else {
        return Ok(false);
    };
    if !branch.starts_with("dingo/") {
        return Ok(false);
    }
    let Some(repo_info) = detect_git_repo(project_root) else {
        return Ok(false);
    };
    if branch == repo_info.base_branch {
        return Ok(false);
    }
    if !force {
        if worktree_has_uncommitted_changes(wt_path) {
            return Err(format!(
                "worktree '{}' has uncommitted changes; pass --force to delete anyway",
                wt_path.display()
            ));
        }
        if branch_has_unmerged_commits(&repo_info.repo_root, branch, &repo_info.base_branch) {
            return Err(format!(
                "branch '{branch}' has unmerged commits relative to '{}'; merge it first or pass --force to delete anyway",
                repo_info.base_branch
            ));
        }
    }
    let _ = backup_branch_to_trash(&repo_info.repo_root, branch);
    remove_worktree(&repo_info.repo_root, wt_path, branch)
        .map(|()| true)
        .map_err(|err| err.to_string())
}

/// Best-effort cleanup of a run's isolated dingo worktree and `dingo/*` branch
/// when no other run shares the worktree path. Returns `true` if cleanup ran and succeeded.
pub fn cleanup_unshared_worktree(
    project_root: &Path,
    worktree_path: Option<&Path>,
    branch_name: Option<&str>,
    is_shared: bool,
) -> bool {
    cleanup_unshared_worktree_checked(project_root, worktree_path, branch_name, is_shared, true)
        .unwrap_or(false)
}

/// Result of evaluating a finished run's worktree for [`sweep_decision`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SweepDecision {
    /// Nothing to clean (shared, not a dingo branch, or already gone).
    Nothing,
    /// Worktree and branch are fully merged and clean; safe to delete.
    Removable,
    /// Must be kept; the reason explains why (uncommitted or unmerged work).
    Blocked(String),
}

/// Decides, without touching anything, whether a finished run's isolated worktree and
/// `dingo/*` branch can be deleted without losing work (clean worktree, branch merged
/// into the base branch). Callers must skip active runs themselves.
pub fn sweep_decision(
    project_root: &Path,
    worktree_path: Option<&Path>,
    branch_name: Option<&str>,
    is_shared: bool,
) -> SweepDecision {
    if is_shared {
        return SweepDecision::Nothing;
    }
    let (Some(wt_path), Some(branch)) = (worktree_path, branch_name) else {
        return SweepDecision::Nothing;
    };
    if !branch.starts_with("dingo/") {
        return SweepDecision::Nothing;
    }
    let Some(repo_info) = detect_git_repo(project_root) else {
        return SweepDecision::Nothing;
    };
    if branch == repo_info.base_branch {
        return SweepDecision::Nothing;
    }
    let ref_name = format!("refs/heads/{branch}");
    let branch_exists = run_git(
        &repo_info.repo_root,
        &["show-ref", "--verify", "--quiet", &ref_name],
    )
    .is_ok();
    if !wt_path.exists() && !branch_exists {
        return SweepDecision::Nothing;
    }
    if worktree_has_uncommitted_changes(wt_path) {
        return SweepDecision::Blocked("uncommitted changes".to_owned());
    }
    if branch_has_unmerged_commits(&repo_info.repo_root, branch, &repo_info.base_branch) {
        return SweepDecision::Blocked(format!("unmerged commits vs '{}'", repo_info.base_branch));
    }
    SweepDecision::Removable
}

/// Removes a worktree and force-deletes its temporary branch if present.
pub fn remove_worktree(
    repo_root: &Path,
    worktree_path: &Path,
    branch_name: &str,
) -> Result<(), WorkspaceError> {
    if worktree_path.exists() {
        let wt_str = worktree_path.to_string_lossy().into_owned();
        run_git(repo_root, &["worktree", "remove", "--force", &wt_str])?;
    }

    let ref_name = format!("refs/heads/{branch_name}");
    if run_git(repo_root, &["show-ref", "--verify", "--quiet", &ref_name]).is_ok() {
        run_git(repo_root, &["branch", "-D", branch_name])?;
    }

    Ok(())
}

/// Returns the shared Cargo target directory for a worktree checkout of a Rust project.
///
/// Worktrees otherwise create a separate multi-gigabyte `target/` directory each. Returning
/// `Some(project_root/target)` lets every worktree reuse the main checkout's build cache.
/// Returns `None` when:
/// - the user already set `CARGO_TARGET_DIR` (respecting their override),
/// - `exec_dir` is the project root itself (not a worktree),
/// - `project_root` has no `Cargo.toml` (not a Rust project).
pub fn shared_cargo_target_dir(project_root: &Path, exec_dir: &Path) -> Option<PathBuf> {
    if std::env::var_os("CARGO_TARGET_DIR").is_some_and(|value| !value.is_empty()) {
        return None;
    }
    if exec_dir == project_root {
        return None;
    }
    if !project_root.join("Cargo.toml").is_file() {
        return None;
    }
    Some(project_root.join("target"))
}

/// Default wall-clock timeout for deterministic verification commands.
pub const DEFAULT_VERIFY_TIMEOUT: Duration = Duration::from_secs(300);

/// Runs each shell verification command sequentially inside `dir` in its own process group
/// with stdin nulled, bounded output capture, wall-clock `timeout`, and optional `cancel_flag`.
pub fn run_verification_commands_with_options(
    dir: &Path,
    commands: &[String],
    timeout: Duration,
    cancel_flag: Option<&Arc<AtomicBool>>,
) -> Vec<VerificationResult> {
    run_verification_commands_with_options_in_project(dir, dir, commands, timeout, cancel_flag)
}

/// Like [`run_verification_commands_with_options`], but resolves the shared Cargo target dir
/// from `project_root` while running commands inside `dir` (typically a worktree).
pub fn run_verification_commands_with_options_in_project(
    dir: &Path,
    project_root: &Path,
    commands: &[String],
    timeout: Duration,
    cancel_flag: Option<&Arc<AtomicBool>>,
) -> Vec<VerificationResult> {
    let shared_target = shared_cargo_target_dir(project_root, dir);
    let mut results = Vec::with_capacity(commands.len());
    let opts = RunCommandOptions {
        wall_timeout: Some(timeout),
        idle_timeout: None,
        ..RunCommandOptions::default()
    };

    for command in commands {
        if cancel_flag.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            results.push(VerificationResult {
                command: command.clone(),
                exit_code: -1,
                stdout: String::new(),
                stderr: "verification command cancelled by user".to_owned(),
                passed: false,
                not_run: false,
            });
            break;
        }

        let sandbox_cfg = crate::sandbox::global_sandbox();
        let mut extra_writable = sandbox_cfg.extra_writable.clone();
        if let Some(target) = &shared_target {
            if !extra_writable.contains(target) {
                extra_writable.push(target.clone());
            }
        }
        let (shell_program, shell_command_args) = crate::process::shell_program_and_args(command);
        let (shell, shell_args) = match crate::sandbox::wrap_shell_command(
            sandbox_cfg.mode,
            sandbox_cfg.network,
            dir,
            &extra_writable,
            &shell_program,
            &shell_command_args,
        ) {
            Ok(wrapped) => wrapped,
            Err(err) => {
                results.push(VerificationResult {
                    command: command.clone(),
                    exit_code: -1,
                    stdout: String::new(),
                    stderr: format!("cannot run sandboxed verification command: {err}"),
                    passed: false,
                    not_run: false,
                });
                break;
            }
        };

        let mut cmd = crate::process::command_from_shell_parts(&shell, &shell_args);
        cmd.current_dir(dir);
        if let Some(target) = &shared_target {
            cmd.env("CARGO_TARGET_DIR", target);
        }
        crate::sandbox::apply_process_sandbox(&mut cmd, sandbox_cfg.mode, dir, &extra_writable);

        match run_command_capture(cmd, &opts, cancel_flag) {
            Ok(out) => {
                let passed = out.success();
                let exit_code = out.exit_code.unwrap_or(-1);
                let mut stderr = out.stderr;

                if out.cancelled {
                    if !stderr.is_empty() {
                        stderr.push('\n');
                    }
                    stderr.push_str("verification command cancelled by user");
                } else if out.timed_out {
                    if !stderr.is_empty() {
                        stderr.push('\n');
                    }
                    let dur_label = if timeout.as_secs() > 0 && timeout.subsec_millis() == 0 {
                        format!("{}s", timeout.as_secs())
                    } else {
                        format!("{}ms", timeout.as_millis())
                    };
                    stderr.push_str(&format!("verification command timed out after {dur_label}"));
                } else if !passed {
                    let hint = crate::sandbox::denial_hint(sandbox_cfg.mode, &stderr)
                        .or_else(|| crate::sandbox::denial_hint(sandbox_cfg.mode, &out.stdout));
                    if let Some(hint) = hint {
                        stderr.push('\n');
                        stderr.push_str(hint);
                    }
                }

                results.push(VerificationResult {
                    command: command.clone(),
                    exit_code,
                    stdout: out.stdout,
                    stderr,
                    passed,
                    not_run: false,
                });

                if out.cancelled {
                    break;
                }
            }
            Err(err) => {
                results.push(VerificationResult {
                    command: command.clone(),
                    exit_code: -1,
                    stdout: String::new(),
                    stderr: format!("failed to spawn verification command: {err}"),
                    passed: false,
                    not_run: false,
                });
            }
        }
    }

    results
}

/// Runs each shell verification command sequentially inside `working_dir`.
pub fn run_verification_commands(
    working_dir: &Path,
    commands: &[String],
) -> Result<Vec<VerificationResult>, WorkspaceError> {
    Ok(run_verification_commands_with_options(
        working_dir,
        commands,
        DEFAULT_VERIFY_TIMEOUT,
        None,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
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

    struct CargoTargetEnvGuard {
        previous: Option<std::ffi::OsString>,
    }

    impl CargoTargetEnvGuard {
        fn set(value: Option<&str>) -> Self {
            let previous = env::var_os("CARGO_TARGET_DIR");
            match value {
                Some(val) => env::set_var("CARGO_TARGET_DIR", val),
                None => env::remove_var("CARGO_TARGET_DIR"),
            }
            Self { previous }
        }
    }

    impl Drop for CargoTargetEnvGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(val) => env::set_var("CARGO_TARGET_DIR", val),
                None => env::remove_var("CARGO_TARGET_DIR"),
            }
        }
    }

    #[test]
    fn shared_cargo_target_dir_uses_project_target_for_rust_worktree() {
        let _lock = crate::CARGO_TARGET_ENV_LOCK
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let _env = CargoTargetEnvGuard::set(None);
        let project = TempDirGuard::new("dingo-shared-target-project");
        fs::write(project.0.join("Cargo.toml"), "[package]\nname = \"demo\"\n")
            .expect("write Cargo.toml");
        let worktree = project.0.join("worktree");
        fs::create_dir_all(&worktree).expect("create worktree");

        assert_eq!(
            shared_cargo_target_dir(&project.0, &worktree),
            Some(project.0.join("target"))
        );
    }

    #[test]
    fn shared_cargo_target_dir_none_for_project_root() {
        let _lock = crate::CARGO_TARGET_ENV_LOCK
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let _env = CargoTargetEnvGuard::set(None);
        let project = TempDirGuard::new("dingo-shared-target-root");
        fs::write(project.0.join("Cargo.toml"), "[package]\nname = \"demo\"\n")
            .expect("write Cargo.toml");

        assert_eq!(shared_cargo_target_dir(&project.0, &project.0), None);
    }

    #[test]
    fn shared_cargo_target_dir_none_for_non_rust_project() {
        let _lock = crate::CARGO_TARGET_ENV_LOCK
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let _env = CargoTargetEnvGuard::set(None);
        let project = TempDirGuard::new("dingo-shared-target-nonrust");
        let worktree = TempDirGuard::new("dingo-shared-target-nonrust-wt");

        assert_eq!(shared_cargo_target_dir(&project.0, &worktree.0), None);
    }

    #[test]
    fn shared_cargo_target_dir_respects_existing_env_override() {
        let _lock = crate::CARGO_TARGET_ENV_LOCK
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let _env = CargoTargetEnvGuard::set(Some("/custom/cargo-target"));
        let project = TempDirGuard::new("dingo-shared-target-env");
        fs::write(project.0.join("Cargo.toml"), "[package]\nname = \"demo\"\n")
            .expect("write Cargo.toml");
        let worktree = project.0.join("worktree");
        fs::create_dir_all(&worktree).expect("create worktree");

        assert_eq!(shared_cargo_target_dir(&project.0, &worktree), None);
        assert_eq!(
            env::var("CARGO_TARGET_DIR").as_deref(),
            Ok("/custom/cargo-target")
        );
    }

    #[test]
    fn merge_policy_defaults_to_manual_approval() {
        assert_eq!(MergePolicy::default(), MergePolicy::ManualApproval);
    }

    #[cfg(unix)]
    #[test]
    fn runs_passing_and_failing_verification_commands() {
        let dir = env::temp_dir();
        let commands = vec!["echo hello".to_owned(), "echo oops >&2; exit 1".to_owned()];

        let results = run_verification_commands(&dir, &commands).expect("run verification");
        assert_eq!(results.len(), 2);

        assert!(results[0].passed);
        assert_eq!(results[0].exit_code, 0);
        assert_eq!(results[0].stdout.trim(), "hello");

        assert!(!results[1].passed);
        assert_eq!(results[1].exit_code, 1);
        assert_eq!(results[1].stderr.trim(), "oops");
    }

    #[test]
    fn second_writer_waits_until_first_releases_the_worktree() {
        let repo = TempDirGuard::new("dingo-writer");
        run_git(&repo.0, &["init", "-b", "main"]).unwrap();
        let first = lock_writer(&repo.0).unwrap();
        let dir = repo.0.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let second = std::thread::spawn(move || {
            tx.send(false).unwrap();
            let _guard = lock_writer(&dir).unwrap();
            tx.send(true).unwrap();
        });
        assert!(!rx.recv().unwrap());
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
        drop(first);
        assert!(rx.recv_timeout(Duration::from_secs(5)).unwrap());
        second.join().unwrap();
    }

    #[test]
    fn worktree_lifecycle_commit_diff_and_merge() {
        let repo_dir = TempDirGuard::new("dingo-wt-repo");
        let data_dir = TempDirGuard::new("dingo-wt-data");

        run_git(&repo_dir.0, &["init", "-b", "main"]).expect("git init");
        fs::write(repo_dir.0.join("README.md"), "# test\n").expect("write readme");
        run_git(&repo_dir.0, &["add", "."]).expect("git add");
        run_git(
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
        )
        .expect("initial commit");

        let info = detect_git_repo(&repo_dir.0).expect("detect git repo");
        assert_eq!(info.base_branch, "main");

        let handle = create_worktree(&info, &data_dir.0, "12345678-abcd").expect("create worktree");
        assert!(handle.worktree_path.exists());
        assert_eq!(handle.branch_name, "dingo/12345678");

        fs::write(handle.worktree_path.join("feature.txt"), "hello dingo\n")
            .expect("write feature file");
        assert!(!repo_dir.0.join("feature.txt").exists());

        let committed =
            commit_worktree_changes(&handle, "dingo task").expect("commit worktree changes");
        assert!(committed);

        let stat = diff_worktree_branch(
            &info.repo_root,
            &info.base_branch,
            &handle.branch_name,
            true,
        )
        .expect("diff stat");
        assert!(stat.contains("feature.txt"));

        merge_worktree_branch(
            &handle.repo_root,
            Some(&handle.worktree_path),
            &handle.branch_name,
            &handle.base_branch,
        )
        .expect("merge worktree branch");

        assert!(repo_dir.0.join("feature.txt").exists());
        assert!(!handle.worktree_path.exists());
    }

    #[test]
    fn worktree_changed_paths_merges_status_and_committed_diff() {
        let repo_dir = TempDirGuard::new("dingo-wt-paths-repo");
        let data_dir = TempDirGuard::new("dingo-wt-paths-data");

        run_git(&repo_dir.0, &["init", "-b", "main"]).expect("git init");
        fs::write(repo_dir.0.join("README.md"), "# test\n").expect("write readme");
        run_git(&repo_dir.0, &["add", "."]).expect("git add");
        run_git(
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
        )
        .expect("initial commit");

        let info = detect_git_repo(&repo_dir.0).expect("detect git repo");
        let handle = create_worktree(&info, &data_dir.0, "98765432-abcd").expect("create worktree");

        // Committed change: appears only in `git diff base..HEAD`.
        fs::write(handle.worktree_path.join("committed.txt"), "one\n").expect("write committed");
        commit_worktree_changes(&handle, "committed change").expect("commit");

        // Uncommitted changes: rename, modification, and an untracked file.
        run_git(&handle.worktree_path, &["mv", "README.md", "RENAMED.md"]).expect("git mv");
        fs::write(handle.worktree_path.join("untracked.txt"), "two\n").expect("write untracked");

        let paths = worktree_changed_paths(&handle).expect("changed paths");
        assert!(paths.contains(&"committed.txt".to_owned()), "{paths:?}");
        assert!(paths.contains(&"RENAMED.md".to_owned()), "{paths:?}");
        assert!(!paths.contains(&"README.md".to_owned()), "{paths:?}");
        assert!(paths.contains(&"untracked.txt".to_owned()), "{paths:?}");
        let mut deduped = paths.clone();
        deduped.sort();
        deduped.dedup();
        assert_eq!(deduped.len(), paths.len(), "duplicate paths: {paths:?}");
    }

    #[test]
    fn worktree_changed_paths_preserves_leading_space_on_first_unstaged_file() {
        let repo_dir = TempDirGuard::new("dingo-wt-unstaged-repo");
        let data_dir = TempDirGuard::new("dingo-wt-unstaged-data");

        run_git(&repo_dir.0, &["init", "-b", "main"]).expect("git init");
        fs::create_dir_all(repo_dir.0.join("src")).expect("mkdir src");
        fs::write(repo_dir.0.join("src/lib.rs"), "pub fn a() {}\n").expect("write lib");
        run_git(&repo_dir.0, &["add", "."]).expect("git add");
        run_git(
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
        )
        .expect("initial commit");

        let info = detect_git_repo(&repo_dir.0).expect("detect git repo");
        let handle = create_worktree(&info, &data_dir.0, "11223344-abcd").expect("create worktree");

        // Unstaged modification produces " M src/lib.rs" with a leading space.
        fs::write(handle.worktree_path.join("src/lib.rs"), "pub fn b() {}\n").expect("modify lib");
        let paths = worktree_changed_paths(&handle).expect("changed paths");
        assert_eq!(paths, vec!["src/lib.rs".to_owned()]);

        // Verify merge preflight dirty message also keeps the leading character intact.
        fs::write(repo_dir.0.join("src/lib.rs"), "pub fn dirty() {}\n").expect("dirty main");
        let err = merge_worktree_branch_with_options(
            &repo_dir.0,
            Some(&handle.worktree_path),
            &handle.branch_name,
            "main",
            false,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("src/lib.rs"), "unexpected error: {err}");
        assert!(!err.contains("rc/lib.rs") || err.contains("src/lib.rs"));
    }

    #[test]
    fn branch_stats_preserve_paths_and_binary_changes() {
        let repo = TempDirGuard::new("dingo-branch-stats");
        let git = |args: &[&str]| {
            let mut full = vec!["-c", "user.name=t", "-c", "user.email=t@local"];
            full.extend_from_slice(args);
            run_git(&repo.0, &full).expect("git")
        };
        git(&["init", "-b", "main"]);
        git(&["commit", "--allow-empty", "-m", "init"]);
        git(&["checkout", "-b", "feat"]);
        let path = "line\nwith\ttabs and spaces.txt";
        fs::write(repo.0.join(path), "a\nb\n").unwrap();
        fs::write(repo.0.join("binary"), [0, 1, 2]).unwrap();
        git(&["add", "."]);
        git(&["commit", "-m", "change"]);
        let stats = branch_file_stats(&repo.0, "main", "feat").unwrap();
        assert_eq!(stats.len(), 2);
        let text = stats.iter().find(|s| s.name == path).unwrap();
        assert_eq!((text.add, text.del), (Some(2), Some(0)));
        let binary = stats.iter().find(|s| s.name == "binary").unwrap();
        assert_eq!((binary.add, binary.del), (None, None));
    }

    #[test]
    fn review_diff_is_identical_under_hostile_git_config() {
        let repo = TempDirGuard::new("dingo-det-diff");
        let git = |args: &[&str]| {
            let mut full = vec!["-c", "user.name=t", "-c", "user.email=t@local"];
            full.extend_from_slice(args);
            run_git(&repo.0, &full).expect("git")
        };
        git(&["init", "-b", "main"]);
        fs::write(repo.0.join("old.txt"), "one\ntwo\nthree\n").expect("write");
        git(&["add", "."]);
        git(&["commit", "-m", "init"]);
        git(&["checkout", "-b", "feat"]);
        git(&["mv", "old.txt", "new.txt"]);
        fs::write(repo.0.join("new.txt"), "one\nTWO\nthree\n").expect("write");
        git(&["add", "."]);
        git(&["commit", "-m", "change"]);

        let plain = diff_worktree_branch(&repo.0, "main", "feat", false).expect("diff");
        for (key, value) in [
            ("color.ui", "always"),
            ("diff.noprefix", "true"),
            ("diff.mnemonicPrefix", "true"),
            ("diff.renames", "copies"),
            ("core.abbrev", "4"),
        ] {
            git(&["config", key, value]);
        }
        let hostile = diff_worktree_branch(&repo.0, "main", "feat", false).expect("diff");
        assert_eq!(plain, hostile);
        assert!(!plain.contains('\u{1b}'));
        assert!(plain.contains("--- a/old.txt") && plain.contains("+++ b/new.txt"));
    }

    #[test]
    fn checkpoint_and_rewind_restores_modified_and_removes_untracked_files() {
        let repo_dir = TempDirGuard::new("dingo-cp-repo");
        run_git(&repo_dir.0, &["init", "-b", "main"]).expect("git init");
        fs::write(repo_dir.0.join("a.txt"), "v1\n").expect("write a.txt");
        run_git(&repo_dir.0, &["add", "."]).expect("git add");
        run_git(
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
        )
        .expect("init commit");

        fs::write(repo_dir.0.join("a.txt"), "v2\n").expect("modify a.txt");
        fs::write(repo_dir.0.join("keep.txt"), "kept\n").expect("write keep.txt");

        let cp = create_checkpoint(&repo_dir.0, "run-cp-1234", 1).expect("create checkpoint");
        assert!(cp.ref_name.contains("refs/dingo/checkpoints/run-cp-1/1"));

        fs::write(repo_dir.0.join("a.txt"), "bad-edit\n").expect("corrupt a.txt");
        fs::write(repo_dir.0.join("junk.txt"), "remove me\n").expect("write junk");

        rewind_to_checkpoint(&repo_dir.0, &cp.commit_sha, &[]).expect("rewind");
        assert_eq!(
            fs::read_to_string(repo_dir.0.join("a.txt")).unwrap(),
            "v2\n"
        );
        assert_eq!(
            fs::read_to_string(repo_dir.0.join("keep.txt")).unwrap(),
            "kept\n"
        );
        assert!(!repo_dir.0.join("junk.txt").exists());
    }

    #[test]
    fn checkpoint_keeps_untracked_files_that_user_config_hides_from_status() {
        let repo = TempDirGuard::new("dingo-cp-hidden");
        let git = |args: &[&str]| run_git(&repo.0, args).expect("git");
        git(&["init", "-b", "main"]);
        git(&["config", "status.showUntrackedFiles", "no"]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@local",
            "commit",
            "--allow-empty",
            "-m",
            "init",
        ]);
        fs::write(repo.0.join("notes.txt"), "mine\n").expect("write notes");

        let cp = create_checkpoint(&repo.0, "run-hidden-1", 1).expect("checkpoint");
        rewind_to_checkpoint(&repo.0, &cp.commit_sha, &[]).expect("rewind");
        assert_eq!(
            fs::read_to_string(repo.0.join("notes.txt")).expect("notes survive"),
            "mine\n"
        );
    }

    #[test]
    fn rewind_restores_dirty_checkpoint_files_without_moving_the_branch_onto_it() {
        let repo = TempDirGuard::new("dingo-cp-head");
        let git = |args: &[&str]| {
            let mut full = vec!["-c", "user.name=t", "-c", "user.email=t@local"];
            full.extend_from_slice(args);
            run_git(&repo.0, &full).expect("git")
        };
        git(&["init", "-b", "main"]);
        fs::write(repo.0.join("a.txt"), "v1\n").expect("write");
        git(&["add", "."]);
        git(&["commit", "-m", "init"]);
        let base = git(&["rev-parse", "HEAD"]);

        fs::write(repo.0.join("a.txt"), "v2\n").expect("modify");
        fs::write(repo.0.join("new.txt"), "untracked\n").expect("untracked");
        let cp = create_checkpoint(&repo.0, "run-head-1", 1).expect("checkpoint");

        fs::write(repo.0.join("a.txt"), "agent\n").expect("agent edit");
        fs::write(repo.0.join("junk.txt"), "junk\n").expect("agent file");
        git(&["add", "-A"]);
        git(&["commit", "-m", "agent turn"]);

        assert!(rewind_to_checkpoint(&repo.0, &cp.commit_sha, &[]).is_err());
        assert_eq!(fs::read_to_string(repo.0.join("a.txt")).unwrap(), "agent\n");
        let own_turn = TurnCommits {
            checkpoint_sha: cp.commit_sha.clone(),
            head_after: git(&["rev-parse", "HEAD"]),
        };
        rewind_to_checkpoint(&repo.0, &cp.commit_sha, &[own_turn]).expect("rewind");

        assert_eq!(fs::read_to_string(repo.0.join("a.txt")).unwrap(), "v2\n");
        assert_eq!(
            fs::read_to_string(repo.0.join("new.txt")).unwrap(),
            "untracked\n"
        );
        assert!(!repo.0.join("junk.txt").exists());
        assert_eq!(git(&["rev-parse", "HEAD"]), base);
        assert!(!git(&["log", "--format=%s", "main"]).contains("dingo checkpoint"));
        assert_eq!(
            git(&["status", "--porcelain"]),
            "M a.txt\n?? new.txt".to_owned()
        );
    }

    #[test]
    fn rewind_refuses_a_directory_that_is_not_the_worktree_root() {
        let repo = TempDirGuard::new("dingo-cp-subdir");
        let git = |args: &[&str]| {
            let mut full = vec!["-c", "user.name=t", "-c", "user.email=t@local"];
            full.extend_from_slice(args);
            run_git(&repo.0, &full).expect("git")
        };
        git(&["init", "-b", "main"]);
        fs::write(repo.0.join("a.txt"), "v1\n").expect("write");
        git(&["add", "."]);
        git(&["commit", "-m", "init"]);
        let cp = create_checkpoint(&repo.0, "run-sub-1", 1).expect("checkpoint");
        fs::write(repo.0.join("a.txt"), "user work\n").expect("user edit");
        fs::write(repo.0.join("mine.txt"), "mine\n").expect("user file");
        let stale = repo.0.join("stale-worktree");
        fs::create_dir(&stale).expect("stale dir");

        assert!(rewind_to_checkpoint(&stale, &cp.commit_sha, &[]).is_err());
        assert_eq!(
            fs::read_to_string(repo.0.join("a.txt")).unwrap(),
            "user work\n"
        );
        assert!(repo.0.join("mine.txt").exists());
    }

    #[test]
    fn squash_merge_and_merge_queue_rebase_two_worktrees_cleanly() {
        let repo_dir = TempDirGuard::new("dingo-mq-repo");
        let data_dir = TempDirGuard::new("dingo-mq-data");

        run_git(&repo_dir.0, &["init", "-b", "main"]).expect("git init");
        fs::write(repo_dir.0.join("README.md"), "# mq\n").expect("write readme");
        run_git(&repo_dir.0, &["add", "."]).expect("git add");
        run_git(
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
        )
        .expect("init commit");

        let info = detect_git_repo(&repo_dir.0).expect("detect");
        let wt1 = create_worktree(&info, &data_dir.0, "aaaa1111").expect("wt1");
        let wt2 = create_worktree(&info, &data_dir.0, "bbbb2222").expect("wt2");

        fs::write(wt1.worktree_path.join("one.txt"), "1\n").expect("write one");
        commit_worktree_changes(&wt1, "add one").expect("commit one");

        fs::write(wt2.worktree_path.join("two.txt"), "2\n").expect("write two");
        commit_worktree_changes(&wt2, "add two").expect("commit two");

        let outcomes = process_merge_queue(
            &repo_dir.0,
            &[
                MergeQueueItem {
                    run_id: "aaaa1111".to_owned(),
                    worktree_path: wt1.worktree_path.clone(),
                    branch_name: wt1.branch_name.clone(),
                    base_branch: "main".to_owned(),
                },
                MergeQueueItem {
                    run_id: "bbbb2222".to_owned(),
                    worktree_path: wt2.worktree_path.clone(),
                    branch_name: wt2.branch_name.clone(),
                    base_branch: "main".to_owned(),
                },
            ],
            &[],
            true,
        );
        assert_eq!(outcomes.len(), 2);
        assert_eq!(outcomes[0].status, MergeQueueStatus::Merged);
        assert_eq!(outcomes[1].status, MergeQueueStatus::Merged);
        assert!(repo_dir.0.join("one.txt").exists());
        assert!(repo_dir.0.join("two.txt").exists());
    }

    #[test]
    fn merge_conflict_aborts_cleanly_leaving_main_ready() {
        let repo_dir = TempDirGuard::new("dingo-conflict-repo");
        let data_dir = TempDirGuard::new("dingo-conflict-data");

        run_git(&repo_dir.0, &["init", "-b", "main"]).unwrap();
        fs::write(repo_dir.0.join("shared.txt"), "base\n").unwrap();
        run_git(&repo_dir.0, &["add", "."]).unwrap();
        run_git(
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
        )
        .unwrap();

        let info = detect_git_repo(&repo_dir.0).unwrap();
        let wt = create_worktree(&info, &data_dir.0, "conf1111").unwrap();
        fs::write(wt.worktree_path.join("shared.txt"), "branch-version\n").unwrap();
        commit_worktree_changes(&wt, "branch edit").unwrap();

        fs::write(repo_dir.0.join("shared.txt"), "main-version\n").unwrap();
        run_git(&repo_dir.0, &["add", "."]).unwrap();
        run_git(
            &repo_dir.0,
            &[
                "-c",
                "user.name=tester",
                "-c",
                "user.email=tester@local",
                "commit",
                "-m",
                "main edit",
            ],
        )
        .unwrap();

        let err = merge_worktree_branch_with_options(
            &repo_dir.0,
            Some(&wt.worktree_path),
            &wt.branch_name,
            "main",
            false,
        );
        assert!(err.is_err(), "conflicting merge must fail");
        let status = run_git(&repo_dir.0, &["status", "--porcelain"]).unwrap();
        assert!(
            status.trim().is_empty(),
            "main checkout must be clean after conflict abort, got: {status}"
        );
        assert!(
            !repo_dir.0.join(".git/MERGE_HEAD").exists(),
            "MERGE_HEAD must be cleared after conflict abort"
        );
    }

    #[test]
    fn cleanup_unshared_worktree_blocks_unmerged_without_force_and_backs_up_to_trash() {
        let repo_dir = TempDirGuard::new("dingo-trash-repo");
        let data_dir = TempDirGuard::new("dingo-trash-data");

        run_git(&repo_dir.0, &["init", "-b", "main"]).unwrap();
        fs::write(repo_dir.0.join("README.md"), "# trash\n").unwrap();
        run_git(&repo_dir.0, &["add", "."]).unwrap();
        run_git(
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
        )
        .unwrap();

        let info = detect_git_repo(&repo_dir.0).unwrap();
        let wt = create_worktree(&info, &data_dir.0, "trsh1111").unwrap();
        fs::write(wt.worktree_path.join("work.txt"), "important\n").unwrap();
        commit_worktree_changes(&wt, "work").unwrap();

        let blocked = cleanup_unshared_worktree_checked(
            &repo_dir.0,
            Some(&wt.worktree_path),
            Some(&wt.branch_name),
            false,
            false,
        );
        assert!(blocked.is_err(), "unmerged branch must require force");
        assert!(wt.worktree_path.exists());

        let forced = cleanup_unshared_worktree_checked(
            &repo_dir.0,
            Some(&wt.worktree_path),
            Some(&wt.branch_name),
            false,
            true,
        );
        assert_eq!(forced, Ok(true));
        let trash_refs = run_git(&repo_dir.0, &["for-each-ref", "refs/dingo/trash/"]).unwrap();
        assert!(
            !trash_refs.trim().is_empty(),
            "deleted branch must be backed up under refs/dingo/trash/"
        );
    }

    #[test]
    fn sweep_decision_removes_only_merged_clean_worktrees() {
        let repo_dir = TempDirGuard::new("dingo-sweep-repo");
        let data_dir = TempDirGuard::new("dingo-sweep-data");

        run_git(&repo_dir.0, &["init", "-b", "main"]).unwrap();
        fs::write(repo_dir.0.join("README.md"), "# sweep\n").unwrap();
        run_git(&repo_dir.0, &["add", "."]).unwrap();
        run_git(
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
        )
        .unwrap();

        let info = detect_git_repo(&repo_dir.0).unwrap();
        let wt = create_worktree(&info, &data_dir.0, "swp11111").unwrap();
        let decide = |shared: bool| {
            sweep_decision(
                &repo_dir.0,
                Some(&wt.worktree_path),
                Some(&wt.branch_name),
                shared,
            )
        };

        // Branch with no commits ahead of main and a clean tree is removable.
        assert_eq!(decide(false), SweepDecision::Removable);
        // Shared worktrees are never touched.
        assert_eq!(decide(true), SweepDecision::Nothing);

        // Uncommitted work blocks removal.
        fs::write(wt.worktree_path.join("wip.txt"), "wip\n").unwrap();
        assert!(matches!(decide(false), SweepDecision::Blocked(r) if r.contains("uncommitted")));

        // Committed but unmerged work blocks removal.
        commit_worktree_changes(&wt, "work").unwrap();
        assert!(matches!(decide(false), SweepDecision::Blocked(r) if r.contains("unmerged")));

        // After merging into main, the branch becomes removable again.
        run_git(
            &repo_dir.0,
            &[
                "-c",
                "user.name=tester",
                "-c",
                "user.email=tester@local",
                "merge",
                "--no-ff",
                &wt.branch_name,
                "-m",
                "m",
            ],
        )
        .unwrap();
        assert_eq!(decide(false), SweepDecision::Removable);

        // Non-dingo branches and missing paths are ignored.
        assert_eq!(
            sweep_decision(
                &repo_dir.0,
                Some(&wt.worktree_path),
                Some("feature/x"),
                false
            ),
            SweepDecision::Nothing
        );
        assert_eq!(
            sweep_decision(&repo_dir.0, None, Some(&wt.branch_name), false),
            SweepDecision::Nothing
        );
    }

    #[cfg(unix)]
    #[test]
    fn verification_with_options_times_out_and_kills_process_group() {
        let dir = env::temp_dir();
        let commands = vec!["sleep 30 & sleep 30".to_owned()];
        let start = std::time::Instant::now();
        let results = run_verification_commands_with_options(
            &dir,
            &commands,
            Duration::from_millis(200),
            None,
        );
        let elapsed = start.elapsed();

        assert_eq!(results.len(), 1);
        assert!(!results[0].passed);
        assert!(
            results[0].stderr.contains("timed out"),
            "expected timeout message in stderr, got: {}",
            results[0].stderr
        );
        assert!(
            elapsed < Duration::from_secs(4),
            "process group should terminate promptly on timeout, elapsed: {elapsed:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn verification_with_options_cancels_and_kills_process_group() {
        let dir = env::temp_dir();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_clone = Arc::clone(&cancel_flag);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            cancel_clone.store(true, Ordering::Relaxed);
        });

        let commands = vec![
            "sleep 30 & sleep 30".to_owned(),
            "echo never-run".to_owned(),
        ];
        let start = std::time::Instant::now();
        let results = run_verification_commands_with_options(
            &dir,
            &commands,
            Duration::from_secs(10),
            Some(&cancel_flag),
        );
        let elapsed = start.elapsed();

        assert_eq!(
            results.len(),
            1,
            "subsequent commands should not run after cancel"
        );
        assert!(!results[0].passed);
        assert!(
            results[0].stderr.contains("cancelled"),
            "expected cancel message in stderr, got: {}",
            results[0].stderr
        );
        assert!(
            elapsed < Duration::from_secs(4),
            "process group should terminate promptly on cancel, elapsed: {elapsed:?}"
        );
    }

    #[test]
    fn summarize_porcelain_names_paths_and_counts_the_rest() {
        let porcelain = " M crates/a.rs\n?? notes.md\nA  docs/b.md\n";
        assert_eq!(
            summarize_porcelain(porcelain),
            "3 path(s): crates/a.rs, notes.md, docs/b.md"
        );

        let many = " M a\n M b\n M c\n M d\n M e\n M f\n M g\n";
        assert_eq!(
            summarize_porcelain(many),
            "7 path(s): a, b, c, d, e (+2 more)"
        );

        assert_eq!(summarize_porcelain("\n"), "no paths reported");
    }

    #[test]
    fn diff_base_falls_back_when_the_recorded_branch_was_deleted() {
        let repo = TempDirGuard::new("dingo-diff-base");
        let git = |args: &[&str]| run_git(&repo.0, args).expect("git");
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Dingo Test"]);
        git(&["commit", "--allow-empty", "-m", "initial"]);
        git(&["branch", "phase-3"]);
        git(&["branch", "dingo/run"]);
        let base = |name: &str, missing: Option<&str>| DiffBase {
            name: name.to_owned(),
            missing: missing.map(str::to_owned),
        };
        let resolve = |recorded: &str| resolve_diff_base(&repo.0, recorded, "dingo/run");

        assert_eq!(resolve("phase-3").unwrap(), base("phase-3", None));
        git(&["branch", "-D", "phase-3"]);
        let refs = git(&["for-each-ref"]);
        assert_eq!(resolve("phase-3").unwrap(), base("main", Some("phase-3")));

        git(&["update-ref", "refs/remotes/origin/trunk", "main"]);
        git(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/trunk",
        ]);
        assert_eq!(
            resolve("phase-3").unwrap(),
            base("origin/trunk", Some("phase-3"))
        );
        git(&["branch", "trunk", "main"]);
        assert_eq!(resolve("phase-3").unwrap(), base("trunk", Some("phase-3")));
        git(&["branch", "-D", "trunk"]);
        // A default that points nowhere is skipped, not reported.
        git(&["update-ref", "-d", "refs/remotes/origin/trunk"]);
        assert_eq!(resolve("phase-3").unwrap(), base("main", Some("phase-3")));
        git(&["symbolic-ref", "-d", "refs/remotes/origin/HEAD"]);
        assert_eq!(git(&["for-each-ref"]), refs, "refs must stay untouched");

        git(&["branch", "-m", "main", "trunk"]);
        assert!(matches!(
            resolve("phase-3"),
            Err(DiffBaseError::BaseMissing(name)) if name == "phase-3"
        ));
        assert!(matches!(
            resolve_diff_base(&repo.0, "trunk", "dingo/gone"),
            Err(DiffBaseError::BranchMissing(name)) if name == "dingo/gone"
        ));
        assert!(matches!(
            resolve_diff_base(&repo.0.join("missing"), "trunk", "dingo/run"),
            Err(DiffBaseError::Workspace(_))
        ));
    }
}
