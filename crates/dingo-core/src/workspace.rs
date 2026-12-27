//! Git worktree isolation, merge policy contracts, and deterministic verification.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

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

    /// Undoing a turn's files could lose work that is not the turn's.
    #[error("cannot restore files: {0}. No files were changed. To rewind only the conversation, use `dingo rewind <run> --keep-files` or clear \"Revert file changes\" in the Undo dialog")]
    RewindRefused(String),
}

/// Why a folder has no Git commit that a worktree could start from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoRepo {
    GitMissing,
    /// `/usr/bin/git` is there, but only to ask for Apple's command line developer tools.
    AppleToolsMissing,
    NotARepo,
    /// Not a repository either, and `git init` would be bad advice.
    HomeFolder,
    NoCommit,
    /// Git refused the folder for another reason, in its own words.
    Refused(String),
}

impl NoRepo {
    /// What is missing, and what to do about it.
    pub fn explain(&self) -> String {
        match self {
            Self::GitMissing => "Git is not installed. Install Git".to_owned(),
            Self::AppleToolsMissing => "Git is part of Apple's command line developer tools, \
                 which are not installed. Run `xcode-select --install`"
                .to_owned(),
            Self::NotARepo => {
                "this folder is not a Git repository. Run `git init` and make a commit".to_owned()
            }
            Self::HomeFolder => {
                "this is your home folder, not a Git repository. Open a project folder".to_owned()
            }
            Self::NoCommit => {
                "this Git repository has no commit yet. Make a first commit".to_owned()
            }
            Self::Refused(why) => format!("Git cannot use this folder: {why}. Fix this"),
        }
    }
}

/// Whether `git` would only open Apple's dialog that offers to install the developer tools.
/// Any call opens it, so nothing may call git to find out.
#[cfg(target_os = "macos")]
pub fn git_is_apple_stub() -> bool {
    use std::sync::Mutex;
    use std::time::Instant;
    // The tools can be installed while Dingo runs, and are hardly ever removed.
    static STUB_SEEN: Mutex<Option<(Instant, bool)>> = Mutex::new(None);
    let mut seen = STUB_SEEN.lock().unwrap_or_else(|p| p.into_inner());
    match *seen {
        Some((_, false)) => return false,
        Some((at, true)) if at.elapsed() < Duration::from_secs(30) => return true,
        _ => {}
    }
    let first = std::env::var_os("PATH").and_then(|path| {
        let mut found = std::env::split_paths(&path).map(|dir| dir.join("git"));
        found.find(|git| git.is_file())
    });
    let stub = first.is_some_and(|git| git == Path::new("/usr/bin/git")) && !has_apple_git();
    *seen = Some((Instant::now(), stub));
    stub
}

/// `xcode-select -p` prints the folder of the tools, and fails without a dialog.
#[cfg(target_os = "macos")]
fn has_apple_git() -> bool {
    let options = RunCommandOptions {
        wall_timeout: Some(Duration::from_secs(5)),
        ..RunCommandOptions::default()
    };
    let mut cmd = Command::new("/usr/bin/xcode-select");
    cmd.arg("-p");
    match run_command_capture(cmd, &options, None) {
        Ok(out) if out.success() => Path::new(out.stdout.trim()).join("usr/bin/git").is_file(),
        Ok(out) => out.timed_out,
        // Without an answer, git is used as before.
        Err(_) => true,
    }
}

#[cfg(not(target_os = "macos"))]
pub fn git_is_apple_stub() -> bool {
    false
}

pub(crate) fn run_git_raw(dir: &Path, args: &[&str]) -> Result<String, WorkspaceError> {
    checked(crate::git::command(dir, args)?, args)
}

/// `git status`, as the commit or the merge that follows it sees the files.
fn status_for_change(dir: &Path) -> Result<String, WorkspaceError> {
    let args = ["-c", "core.quotepath=false", "status", "--porcelain"];
    checked(crate::git::command_with_filters(dir, &args)?, &args)
}

fn checked(mut git: Command, args: &[&str]) -> Result<String, WorkspaceError> {
    let output = git.output()?;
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

pub(crate) fn run_git(dir: &Path, args: &[&str]) -> Result<String, WorkspaceError> {
    Ok(run_git_raw(dir, args)?.trim().to_owned())
}

/// Detects whether `dir` belongs to a git repository with at least one commit (`HEAD`).
pub fn detect_git_repo(dir: &Path) -> Option<GitRepoInfo> {
    find_git_repo(dir).ok()
}

/// The git repository of `dir`, or why Dingo cannot make a worktree of it.
pub fn find_git_repo(dir: &Path) -> Result<GitRepoInfo, NoRepo> {
    if !dir.is_dir() {
        return Err(NoRepo::Refused("the folder does not exist".to_owned()));
    }
    let repo_root = find_repo_root(dir)?;
    let base_commit =
        run_git(dir, &["rev-parse", "--verify", "HEAD"]).map_err(|_| NoRepo::NoCommit)?;
    let branch = run_git(dir, &["rev-parse", "--abbrev-ref", "HEAD"])
        .map_err(|err| NoRepo::Refused(err.to_string()))?;
    let base_branch = if branch == "HEAD" {
        base_commit.clone()
    } else {
        branch
    };

    Ok(GitRepoInfo {
        repo_root,
        base_branch,
        base_commit,
    })
}

/// Where a copy starts that has what is committed in `worktree`, another worktree of `project`.
pub(crate) fn start_from_worktree(project: &GitRepoInfo, worktree: &Path) -> Option<GitRepoInfo> {
    let git_dir = |dir: &Path| {
        let shared = run_git(dir, &["rev-parse", "--git-common-dir"]).ok()?;
        dir.join(shared).canonicalize().ok()
    };
    let theirs = detect_git_repo(worktree)?;
    (git_dir(worktree)? == git_dir(&project.repo_root)?).then(|| GitRepoInfo {
        repo_root: project.repo_root.clone(),
        ..theirs
    })
}

pub(crate) fn branch_exists(repo_root: &Path, branch: &str) -> bool {
    let name = format!("refs/heads/{branch}");
    run_git(repo_root, &["show-ref", "--verify", "--quiet", &name]).is_ok()
}

/// Whether `target` has `commit`. Not when Git cannot tell.
pub fn contains_commit(repo_root: &Path, target: &str, commit: &str) -> bool {
    let (target, commit) = (
        format!("{target}^{{commit}}"),
        format!("{commit}^{{commit}}"),
    );
    run_git(
        repo_root,
        &["merge-base", "--is-ancestor", &commit, &target],
    )
    .is_ok()
}

/// Whether Dingo made `branch` for a run.
fn is_run_branch(branch: &str) -> bool {
    branch.starts_with("dingo/")
}

fn find_repo_root(dir: &Path) -> Result<PathBuf, NoRepo> {
    if git_is_apple_stub() {
        return Err(NoRepo::AppleToolsMissing);
    }
    let output = crate::git::command(dir, &["rev-parse", "--show-toplevel"])
        // Git translates its messages.
        .and_then(|mut git| git.env("LC_ALL", "C").output())
        .map_err(|err| match err.kind() {
            std::io::ErrorKind::NotFound => NoRepo::GitMissing,
            _ => NoRepo::Refused(err.to_string()),
        })?;
    if output.status.success() {
        let root = String::from_utf8_lossy(&output.stdout);
        return Ok(PathBuf::from(root.trim()));
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if stderr.contains("not a git repository") {
        let home = crate::config::user_home_dir().and_then(|home| home.canonicalize().ok());
        if home.is_some() && dir.canonicalize().ok() == home {
            return Err(NoRepo::HomeFolder);
        }
        return Err(NoRepo::NotARepo);
    }
    let why = stderr.lines().next().unwrap_or_default();
    let why = why.trim_start_matches("fatal: ").trim_end_matches('.');
    Err(NoRepo::Refused(crate::trust::printable(why)))
}

/// Creates an isolated git worktree `<data_dir>/worktrees/<short_id>` on branch `dingo/<short_id>`.
/// A failure leaves neither behind.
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
    let folder_was_taken = worktree_path.symlink_metadata().is_ok();
    // On its own, because it fails when the branch exists: past it, the branch is ours.
    run_git(
        &repo.repo_root,
        &["branch", &branch_name, &repo.base_commit],
    )?;
    if let Err(err) = run_git(
        &repo.repo_root,
        &["worktree", "add", &worktree_str, &branch_name],
    ) {
        // Git drops a worktree it could not check out, but keeps one whose hook failed.
        if !folder_was_taken && worktree_path.exists() {
            let remove = ["worktree", "remove", "--force", &worktree_str];
            let _ = run_git(&repo.repo_root, &remove);
        }
        let _ = run_git(&repo.repo_root, &["branch", "-D", &branch_name]);
        return Err(err);
    }
    let _ = crate::git::settle(&worktree_path);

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
    let status = status_for_change(&handle.worktree_path)?;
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
    let stand_in = default_branches(repo_root)
        .into_iter()
        .find(|name| resolves(name));
    match stand_in {
        Some(name) => Ok(DiffBase {
            name,
            missing: Some(recorded.to_owned()),
        }),
        None => Err(DiffBaseError::BaseMissing(recorded.to_owned())),
    }
}

/// What the default branch of a repository can be called, the likeliest first. Not all exist.
///
/// Runs merge into local branches, which may be far ahead of `origin`, so the local copy of the
/// default branch comes first: it gives the smaller, true diff.
pub(crate) fn default_branches(repo_root: &Path) -> Vec<String> {
    let args = [
        "symbolic-ref",
        "--quiet",
        "--short",
        "refs/remotes/origin/HEAD",
    ];
    let remote = run_git(repo_root, &args).unwrap_or_else(|_| "main".to_owned());
    let local = remote.strip_prefix("origin/").unwrap_or("main").to_owned();
    vec![local, remote, "main".to_owned(), "master".to_owned()]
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

/// Merges `branch_name` into `base_branch`, then cleans up the worktree and branch. The base has to
/// be checked out in `repo_root`, or be the branch of a session, which has a worktree of its own.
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

/// A lock file outside the tracked files: which git directory holds it, and its name. Linked
/// worktrees have distinct git dirs and share one common dir. Closing the file releases the OS
/// lock even after a crash.
pub(crate) type GitLock = (&'static str, &'static str);

/// Held by the one run or merge that works in a Dingo worktree.
pub(crate) const WRITER_LOCK: GitLock = ("--absolute-git-dir", "dingo-writer.lock");
/// Held while a branch is merged into the repository's checkout.
pub(crate) const MERGE_LOCK: GitLock = ("--git-common-dir", "dingo-merge.lock");

pub(crate) fn open_git_lock(dir: &Path, (flag, name): GitLock) -> Result<fs::File, WorkspaceError> {
    let git_dir = run_git(dir, &["rev-parse", flag])?;
    Ok(fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join(git_dir).join(name))?)
}

fn git_lock(dir: &Path, lock: GitLock) -> Result<fs::File, WorkspaceError> {
    let file = open_git_lock(dir, lock)?;
    crate::process::lock_file_exclusive(&file)?;
    Ok(file)
}

pub(crate) fn lock_writer(path: &Path) -> Result<fs::File, WorkspaceError> {
    git_lock(path, WRITER_LOCK)
}

fn merge_locks(
    repo: &Path,
    wt: Option<&Path>,
) -> Result<(Option<fs::File>, fs::File), WorkspaceError> {
    let writer = wt.filter(|p| p.exists()).map(lock_writer).transpose()?;
    Ok((writer, git_lock(repo, MERGE_LOCK)?))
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

/// The folder in which `branch_name` is merged into `base_branch`: the project folder, or the
/// worktree of the session that `base_branch` belongs to.
fn folder_to_merge_in(
    repo_root: &Path,
    branch_name: &str,
    base_branch: &str,
) -> Result<PathBuf, WorkspaceError> {
    let refused = |stderr: String| WorkspaceError::GitFailed {
        action: "merge preflight".to_owned(),
        stderr,
    };
    let current = run_git(repo_root, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    if current == base_branch {
        return Ok(repo_root.to_path_buf());
    }
    if !branch_exists(repo_root, base_branch) {
        let is_commit = contains_commit(repo_root, branch_name, base_branch);
        return Err(refused(if is_commit {
            format!("'{branch_name}' started from the commit {base_branch}, which no branch stands for any more; move its own commits with `git rebase --onto '{current}' {base_branch} {branch_name}` in its folder, then merge it with Git")
        } else {
            format!("the branch '{base_branch}' that '{branch_name}' started from no longer exists; merge it with Git into the branch that shall have it")
        }));
    }
    if !is_run_branch(base_branch) {
        return Err(refused(format!(
            "checked-out branch is '{current}', expected '{base_branch}'; checkout '{base_branch}' before merging"
        )));
    }
    let worktrees = run_git(repo_root, &["worktree", "list", "--porcelain"])?;
    let wanted = format!("branch refs/heads/{base_branch}");
    let folder = worktrees
        .split("\n\n")
        .find(|worktree| worktree.lines().any(|line| line == wanted))
        .and_then(|worktree| worktree.lines().next()?.strip_prefix("worktree "))
        .map(PathBuf::from);
    folder.filter(|folder| folder.is_dir()).ok_or_else(|| {
        refused(format!(
            "'{branch_name}' belongs into '{base_branch}', the branch of the session that started it, but no folder has that branch checked out"
        ))
    })
}

/// Keeps agents out of the worktree of another session while something is merged there.
fn lock_session_folder(folder: &Path) -> Result<fs::File, WorkspaceError> {
    let file = open_git_lock(folder, WRITER_LOCK)?;
    // Without waiting: the agent there can be the one that waits for this merge.
    if crate::process::try_lock_file_exclusive(&file)? {
        return Ok(file);
    }
    Err(WorkspaceError::GitFailed {
        action: "merge preflight".to_owned(),
        stderr: format!(
            "an agent is working in {}; merge when it is done",
            folder.display()
        ),
    })
}

fn merge_locked(
    repo_root: &Path,
    worktree_path: Option<&Path>,
    branch_name: &str,
    base_branch: &str,
    squash: bool,
) -> Result<(), WorkspaceError> {
    let folder = folder_to_merge_in(repo_root, branch_name, base_branch)?;
    let in_session = folder != repo_root;
    let _session = in_session
        .then(|| lock_session_folder(&folder))
        .transpose()?;
    let repo_root = folder.as_path();
    let dirty = status_for_change(repo_root)?;
    if !dirty.trim().is_empty() {
        let place = match in_session {
            true => format!("the session's folder {}", repo_root.display()),
            false => "repository working tree".to_owned(),
        };
        return Err(WorkspaceError::GitFailed {
            action: "merge preflight".to_owned(),
            stderr: format!(
                "{place} is dirty; commit or stash changes before merging ({})",
                summarize_porcelain(&dirty)
            ),
        });
    }

    if let Some(wt_path) = worktree_path {
        let changed = || status_for_change(wt_path).map_or(true, |status| !status.is_empty());
        if wt_path.exists() && changed() {
            return Err(WorkspaceError::GitFailed {
                action: "merge preflight".to_owned(),
                stderr: "worktree has uncommitted changes; commit or discard them before merging"
                    .to_owned(),
            });
        }
    }

    if squash {
        if let Err(err) = run_git(repo_root, &["merge", "--squash", branch_name]) {
            let _ = run_git(repo_root, &["reset", "--merge"]);
            return Err(err);
        }
        let has_staged = !crate::git::command(repo_root, &["diff", "--cached", "--quiet"])?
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

    let _ = crate::git::settle(repo_root);
    let _ = backup_branch_to_trash(repo_root, branch_name);

    if let Some(wt_path) = worktree_path {
        if wt_path.exists() {
            crate::adapter::kept::end_in(wt_path);
            if let Err(err) = set_ignored_files_aside(wt_path) {
                // The merge is done. A folder too many is better than a lost file.
                eprintln!(
                    "dingo: kept the merged worktree {}: {err}",
                    wt_path.display()
                );
                return Ok(());
            }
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

/// The order in which to merge: what started from another branch goes into it before that one goes.
fn innermost_first(items: &[MergeQueueItem]) -> Vec<&MergeQueueItem> {
    let depth = |item: &MergeQueueItem| {
        let mut base = &item.base_branch;
        let mut depth = 0;
        while let Some(below) = items.iter().find(|other| other.branch_name == *base) {
            base = &below.base_branch;
            depth += 1;
            if depth > items.len() {
                break;
            }
        }
        depth
    };
    let mut order: Vec<_> = items.iter().collect();
    order.sort_by_key(|item| std::cmp::Reverse(depth(item)));
    order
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
    for item in innermost_first(items) {
        // Checked first, so that a branch which cannot be merged is not rebased either.
        let ready = folder_to_merge_in(repo_root, &item.branch_name, &item.base_branch)
            .and_then(|_| merge_locks(repo_root, Some(&item.worktree_path)));
        let _locks = match ready {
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

/// Returns `true` when `wt_path` exists and has staged, unstaged, or untracked files, also when
/// Git cannot tell.
pub fn worktree_has_uncommitted_changes(wt_path: &Path) -> bool {
    if !wt_path.exists() {
        return false;
    }
    match run_git(wt_path, &["status", "--porcelain"]) {
        Ok(out) => !out.trim().is_empty(),
        Err(_) => true,
    }
}

/// Ignored folders and files that a tool makes again.
const MADE_AGAIN: [&str; 17] = [
    "target",
    "node_modules",
    "dist",
    "build",
    "out",
    ".next",
    ".turbo",
    ".cache",
    ".gradle",
    ".venv",
    "venv",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".DS_Store",
    "Thumbs.db",
];

/// Whether `other` holds the same files as `path`, a file or a folder.
fn holds_the_same(path: &Path, other: &Path) -> std::io::Result<bool> {
    let (kind, other_kind) = (path.symlink_metadata()?, other.symlink_metadata()?);
    if kind.is_dir() && other_kind.is_dir() {
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            if !holds_the_same(&entry.path(), &other.join(entry.file_name()))? {
                return Ok(false);
            }
        }
        return Ok(true);
    }
    // A copy has the content of a link. Dingo copies nothing larger, so do not read it.
    let other_kind = fs::metadata(other)?;
    Ok(kind.is_file()
        && other_kind.is_file()
        && kind.len() <= crate::worktree_setup::MAX_COPIED_BYTES
        && kind.len() == other_kind.len()
        && fs::read(path)? == fs::read(other)?)
}

/// The files of `wt_path` that exist nowhere else, as Git names them: `(changed or new, ignored)`.
/// Ignored ones, such as `.env`, count unless a tool makes them again or the project has the same.
fn files_only_here(wt_path: &Path) -> Result<(Vec<String>, Vec<String>), WorkspaceError> {
    let git_dir = run_git(wt_path, &["rev-parse", "--git-common-dir"])?;
    let git_dir = wt_path.join(git_dir);
    let project = git_dir.parent().filter(|project| *project != wt_path);
    let status = [
        "-c",
        "core.quotepath=off",
        "status",
        "--porcelain",
        "--ignored",
    ];
    let mut changed = Vec::new();
    let mut ignored = Vec::new();
    // Not `run_git`: a line can start with a space that counts.
    for line in run_git_raw(wt_path, &status)?.lines() {
        let Some(name) = line.get(3..) else { continue };
        if !line.starts_with("!!") {
            changed.push(name.to_owned());
        } else if !name
            .trim_matches('"')
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .is_some_and(|last| MADE_AGAIN.contains(&last) || last.ends_with(".pyc"))
            && !project.is_some_and(|project| {
                let file = name.trim_matches('"');
                holds_the_same(&wt_path.join(file), &project.join(file)).unwrap_or(false)
            })
        {
            ignored.push(name.to_owned());
        }
    }
    Ok((changed, ignored))
}

/// Why `wt_path` cannot go without losing files, or `None`.
fn files_in_the_way(wt_path: &Path) -> Option<String> {
    if !wt_path.exists() {
        return None;
    }
    match files_only_here(wt_path) {
        Ok((changed, _)) if !changed.is_empty() => Some("uncommitted changes".to_owned()),
        Ok((_, ignored)) if !ignored.is_empty() => {
            Some(format!("ignored files: {}", ignored.join(", ")))
        }
        Ok(_) => None,
        Err(err) => Some(format!("contents that Git cannot read ({err})")),
    }
}

/// Moves the ignored files of a merged worktree to the `trash` folder of the data directory. The
/// merge does not have them, and nobody was asked about them.
fn set_ignored_files_aside(wt_path: &Path) -> Result<(), WorkspaceError> {
    let (_, ignored) = files_only_here(wt_path)?;
    if ignored.is_empty() {
        return Ok(());
    }
    let data_dir = wt_path.parent().and_then(Path::parent).unwrap_or(wt_path);
    let name = wt_path.file_name().unwrap_or_default().to_string_lossy();
    let aside = data_dir
        .join("trash")
        .join(format!("{name}-{}", uuid::Uuid::new_v4()));
    for file in &ignored {
        let file = file.trim_matches('"').trim_end_matches('/');
        let to = aside.join(file);
        if let Some(folder) = to.parent() {
            fs::create_dir_all(folder)?;
        }
        fs::rename(wt_path.join(file), to)?;
    }
    eprintln!(
        "dingo: moved {} from the merged worktree to {}",
        ignored.join(", "),
        aside.display()
    );
    Ok(())
}

/// How many commits of `branch_name` neither the branch that the project folder has open nor `base`,
/// the recorded one, has. `None` when Git cannot tell.
fn unmerged_commits(repo: &GitRepoInfo, branch_name: &str, base: Option<&str>) -> Option<u64> {
    let mut args = vec![
        "rev-list",
        "--count",
        branch_name,
        "--not",
        &repo.base_branch,
    ];
    args.extend(base.filter(|base| contains_commit(&repo.repo_root, base, base)));
    run_git(&repo.repo_root, &args).ok()?.parse().ok()
}

/// Why deleting `branch_name` would lose commits, or `None`.
fn commits_in_the_way(repo: &GitRepoInfo, branch_name: &str, base: Option<&str>) -> Option<String> {
    let merged = !branch_exists(&repo.repo_root, branch_name)
        || unmerged_commits(repo, branch_name, base) == Some(0);
    (!merged).then(|| base.unwrap_or(&repo.base_branch).to_owned())
}

/// Ends the refusal of [`cleanup_unshared_worktree_checked`] to delete work that is only there.
pub const FORCE_HINT: &str = "pass --force to delete anyway";

/// What is lost with a worktree and its branch.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct UnsavedWork {
    /// Changed, new and ignored files, as Git names them. A new folder is one entry.
    pub files: Vec<String>,
    /// Commits that the base branch does not have.
    pub commits: u64,
    /// Git could not read the worktree or its branch, so there can be more.
    pub unreadable: bool,
}

pub fn unsaved_work(
    project_root: &Path,
    worktree_path: &Path,
    branch_name: &str,
    base_branch: Option<&str>,
) -> UnsavedWork {
    let files =
        files_only_here(worktree_path).map(|(changed, ignored)| [changed, ignored].concat());
    let commits = detect_git_repo(project_root)
        .and_then(|repo| unmerged_commits(&repo, branch_name, base_branch));
    UnsavedWork {
        unreadable: files.is_err() || commits.is_none(),
        files: files.unwrap_or_default(),
        commits: commits.unwrap_or(0),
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
/// Unless `force` is `true`, refuses to remove worktrees with files that exist only there, branches
/// with unmerged commits, and what Git cannot read. Always backs up the deleted branch under `refs/dingo/trash/`.
pub fn cleanup_unshared_worktree_checked(
    project_root: &Path,
    worktree_path: Option<&Path>,
    branch_name: Option<&str>,
    base_branch: Option<&str>,
    is_shared: bool,
    force: bool,
) -> Result<bool, String> {
    if is_shared {
        return Ok(false);
    }
    let (Some(wt_path), Some(branch)) = (worktree_path, branch_name) else {
        return Ok(false);
    };
    if !is_run_branch(branch) {
        return Ok(false);
    }
    let Some(repo_info) = detect_git_repo(project_root) else {
        return Ok(false);
    };
    if branch == repo_info.base_branch {
        return Ok(false);
    }
    if !force {
        if let Some(files) = files_in_the_way(wt_path) {
            return Err(format!(
                "worktree '{}' has {files}; {FORCE_HINT}",
                wt_path.display()
            ));
        }
        if let Some(base) = commits_in_the_way(&repo_info, branch, base_branch) {
            return Err(format!(
                "branch '{branch}' has unmerged commits relative to '{base}'; merge it first or {FORCE_HINT}"
            ));
        }
    }
    let _ = backup_branch_to_trash(&repo_info.repo_root, branch);
    remove_worktree(&repo_info.repo_root, wt_path, branch)
        .map(|()| true)
        .map_err(|err| err.to_string())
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
/// into the base branch or the one the project folder has open). Callers must skip active runs
/// themselves.
pub fn sweep_decision(
    project_root: &Path,
    worktree_path: Option<&Path>,
    branch_name: Option<&str>,
    base_branch: Option<&str>,
    is_shared: bool,
) -> SweepDecision {
    if is_shared {
        return SweepDecision::Nothing;
    }
    let (Some(wt_path), Some(branch)) = (worktree_path, branch_name) else {
        return SweepDecision::Nothing;
    };
    if !is_run_branch(branch) {
        return SweepDecision::Nothing;
    }
    let Some(repo_info) = detect_git_repo(project_root) else {
        return SweepDecision::Nothing;
    };
    if branch == repo_info.base_branch {
        return SweepDecision::Nothing;
    }
    if !wt_path.exists() && !branch_exists(&repo_info.repo_root, branch) {
        return SweepDecision::Nothing;
    }
    if let Some(files) = files_in_the_way(wt_path) {
        return SweepDecision::Blocked(files);
    }
    if let Some(base) = commits_in_the_way(&repo_info, branch, base_branch) {
        return SweepDecision::Blocked(format!("unmerged commits vs '{base}'"));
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
        crate::adapter::kept::end_in(worktree_path);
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
    fn says_why_a_folder_has_no_repository() {
        let folder = TempDirGuard::new("dingo-no-repo");
        assert_eq!(find_git_repo(&folder.0), Err(NoRepo::NotARepo));
        run_git(&folder.0, &["init"]).expect("git init");
        assert_eq!(find_git_repo(&folder.0), Err(NoRepo::NoCommit));
        fs::write(folder.0.join(".git/config"), "[core\n").expect("break config");
        let Err(NoRepo::Refused(why)) = find_git_repo(&folder.0) else {
            panic!("a broken repository is not a missing one");
        };
        assert!(why.contains("config"), "{why}");
        let gone = folder.0.join("gone");
        assert!(matches!(find_git_repo(&gone), Err(NoRepo::Refused(_))));
    }

    /// A Mac without the developer tools: `/usr/bin/git` is the first `git`, and the folder
    /// that `xcode-select` prints holds none.
    #[cfg(target_os = "macos")]
    #[test]
    fn never_calls_the_git_that_only_opens_a_dialog() {
        let name = "workspace::tests::never_calls_the_git_that_only_opens_a_dialog";
        let Some(home) = crate::test_home::enter(name) else {
            return;
        };
        std::env::set_var("DEVELOPER_DIR", &home);
        assert!(git_is_apple_stub());
        assert_eq!(find_git_repo(&home), Err(NoRepo::AppleToolsMissing));
        assert!(run_git(&home, &["--version"]).is_err());
    }

    #[test]
    fn a_failed_worktree_leaves_nothing_behind() {
        let repo = TempDirGuard::new("dingo-wt-failed-repo");
        let data = TempDirGuard::new("dingo-wt-failed-data");
        let git = |args: &[&str]| {
            let who = ["-c", "user.name=t", "-c", "user.email=t@local"];
            run_git(&repo.0, &[&who[..], args].concat()).expect("git")
        };
        git(&["init", "-b", "main"]);
        fs::write(repo.0.join("big.txt"), "big\n").expect("write file");
        fs::write(repo.0.join(".gitattributes"), "*.txt filter=broken\n")
            .expect("write attributes");
        git(&["config", "filter.broken.clean", "cat"]);
        git(&["config", "filter.broken.smudge", "exit 1"]);
        git(&["config", "filter.broken.required", "true"]);
        git(&["add", "-A"]);
        git(&["commit", "-m", "init"]);
        let info = detect_git_repo(&repo.0).expect("detect git repo");
        let left = || {
            let trees = git(&["worktree", "list", "--porcelain"]);
            let trees = trees.lines().filter(|l| l.starts_with("worktree ")).count();
            (git(&["branch", "--list", "dingo/*"]), trees)
        };

        create_worktree(&info, &data.0, "11111111-a").expect_err("no checkout");
        assert_eq!(left(), (String::new(), 1), "after a failed checkout");

        // Git keeps the finished worktree when only its hook fails.
        git(&["config", "filter.broken.smudge", "cat"]);
        fs::create_dir_all(repo.0.join(".git/hooks")).expect("create hooks");
        let hook = repo.0.join(".git/hooks/post-checkout");
        fs::write(&hook, "#!/bin/sh\nexit 1\n").expect("write hook");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).expect("chmod hook");
        }
        create_worktree(&info, &data.0, "22222222-a").expect_err("hook failed");
        assert_eq!(left(), (String::new(), 1), "after a failed hook");
        assert!(!data.0.join("worktrees/22222222").exists());

        // A branch or worktree that was there before is not this run's to remove.
        fs::remove_file(&hook).expect("remove hook");
        let first = create_worktree(&info, &data.0, "33333333-a").expect("create worktree");
        create_worktree(&info, &data.0, "33333333-b").expect_err("the name is taken");
        assert!(first.worktree_path.join("big.txt").exists());
        assert_eq!(left().1, 2);
        git(&[
            "worktree",
            "remove",
            "--force",
            &first.worktree_path.to_string_lossy(),
        ]);
        fs::create_dir_all(&first.worktree_path).expect("create folder");
        fs::write(first.worktree_path.join("mine.txt"), "mine\n").expect("write file");
        git(&["branch", "-D", &first.branch_name]);
        create_worktree(&info, &data.0, "33333333-c").expect_err("the folder is taken");
        assert!(first.worktree_path.join("mine.txt").exists());
        assert_eq!(left(), (String::new(), 1), "after a taken folder");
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
        // Windows allows no control characters in a file name.
        let path = if cfg!(windows) {
            "with spaces.txt"
        } else {
            "line\nwith\ttabs and spaces.txt"
        };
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
            None,
            false,
            false,
        );
        assert!(blocked.unwrap_err().ends_with(FORCE_HINT));
        fs::write(wt.worktree_path.join("README.md"), "changed\n").unwrap();
        fs::create_dir(wt.worktree_path.join("çizim")).unwrap();
        fs::write(wt.worktree_path.join("çizim/a.txt"), "new\n").unwrap();
        assert_eq!(
            unsaved_work(&repo_dir.0, &wt.worktree_path, &wt.branch_name, None),
            UnsavedWork {
                files: vec!["README.md".to_owned(), "çizim/".to_owned()],
                commits: 1,
                unreadable: false,
            }
        );
        assert!(wt.worktree_path.exists());

        let forced = cleanup_unshared_worktree_checked(
            &repo_dir.0,
            Some(&wt.worktree_path),
            Some(&wt.branch_name),
            None,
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

    /// A project that ignores `.env`, `data/` and `target/`, and a worktree of it.
    fn worktree_with_ignored_files() -> (TempDirGuard, TempDirGuard, WorktreeHandle) {
        let repo_dir = TempDirGuard::new("dingo-ignored-repo");
        let data_dir = TempDirGuard::new("dingo-ignored-data");
        run_git(&repo_dir.0, &["init", "-b", "main"]).unwrap();
        fs::write(repo_dir.0.join(".gitignore"), ".env\ndata/\ntarget/\n").unwrap();
        run_git(&repo_dir.0, &["add", "."]).unwrap();
        let who = ["-c", "user.name=t", "-c", "user.email=t@local"];
        run_git(&repo_dir.0, &[&who[..], &["commit", "-m", "init"]].concat()).unwrap();
        let info = detect_git_repo(&repo_dir.0).unwrap();
        let wt = create_worktree(&info, &data_dir.0, "ign11111").unwrap();
        (repo_dir, data_dir, wt)
    }

    #[test]
    fn ignored_files_that_no_tool_makes_again_keep_a_worktree() {
        let (repo_dir, _data_dir, wt) = worktree_with_ignored_files();
        let folder = &wt.worktree_path;
        let decide = || {
            sweep_decision(
                &repo_dir.0,
                Some(folder),
                Some(&wt.branch_name),
                None,
                false,
            )
        };
        fs::create_dir(folder.join("target")).unwrap();
        fs::write(folder.join("target/app"), "built").unwrap();
        assert_eq!(decide(), SweepDecision::Removable);

        fs::write(folder.join(".env"), "KEY=1").unwrap();
        assert_eq!(
            decide(),
            SweepDecision::Blocked("ignored files: .env".to_owned())
        );
        let delete = |force| {
            let branch = Some(wt.branch_name.as_str());
            cleanup_unshared_worktree_checked(&repo_dir.0, Some(folder), branch, None, false, force)
        };
        let refused = delete(false).unwrap_err();
        assert!(refused.contains(".env") && refused.ends_with(FORCE_HINT));
        assert!(folder.join(".env").exists());
        let work = unsaved_work(&repo_dir.0, folder, &wt.branch_name, None);
        assert_eq!(work.files, [".env"]);
        assert_eq!(delete(true), Ok(true));
    }

    #[test]
    fn a_worktree_that_git_cannot_read_is_kept() {
        let (repo_dir, _data_dir, wt) = worktree_with_ignored_files();
        let folder = &wt.worktree_path;
        fs::write(folder.join("work.txt"), "important").unwrap();
        fs::write(folder.join(".git"), "gitdir: /nowhere").unwrap();
        let branch = Some(wt.branch_name.as_str());
        let decided = sweep_decision(&repo_dir.0, Some(folder), branch, None, false);
        assert!(matches!(decided, SweepDecision::Blocked(why) if why.contains("cannot read")));
        cleanup_unshared_worktree_checked(&repo_dir.0, Some(folder), branch, None, false, false)
            .unwrap_err();
        assert!(folder.join("work.txt").exists());
        assert!(unsaved_work(&repo_dir.0, folder, &wt.branch_name, None).unreadable);
        let mut repo = detect_git_repo(&repo_dir.0).unwrap();
        repo.base_branch = "no-such-branch".to_owned();
        assert!(commits_in_the_way(&repo, &wt.branch_name, None).is_some());
    }

    #[test]
    fn a_merge_does_not_enter_a_session_folder_where_an_agent_works() {
        let (repo_dir, data_dir, session) = worktree_with_ignored_files();
        let start = detect_git_repo(&session.worktree_path).unwrap();
        let child = create_worktree(&start, &data_dir.0, "chi11111").unwrap();
        fs::write(child.worktree_path.join("work.txt"), "done").unwrap();
        commit_worktree_changes(&child, "work").unwrap();
        let merge = || {
            let folder = Some(child.worktree_path.as_path());
            merge_worktree_branch(&repo_dir.0, folder, &child.branch_name, &child.base_branch)
        };
        let agent = lock_writer(&session.worktree_path).unwrap();
        let refused = merge().unwrap_err().to_string();
        assert!(refused.contains("an agent is working"), "{refused}");
        assert!(child.worktree_path.exists());
        drop(agent);
        merge().unwrap();
        assert!(session.worktree_path.join("work.txt").exists());
        assert!(!repo_dir.0.join("work.txt").exists());
    }

    #[test]
    fn a_merge_sets_ignored_files_aside() {
        let (repo_dir, data_dir, wt) = worktree_with_ignored_files();
        let folder = &wt.worktree_path;
        fs::write(folder.join("work.txt"), "done").unwrap();
        commit_worktree_changes(&wt, "work").unwrap();
        fs::write(folder.join(".env"), "KEY=1").unwrap();
        fs::create_dir(folder.join("data")).unwrap();
        fs::write(folder.join("data/a.csv"), "1").unwrap();
        merge_worktree_branch_with_options(
            &repo_dir.0,
            Some(folder),
            &wt.branch_name,
            "main",
            true,
        )
        .unwrap();
        assert!(!folder.exists());
        assert!(repo_dir.0.join("work.txt").exists());
        let aside = fs::read_dir(data_dir.0.join("trash")).unwrap();
        let aside = aside.last().unwrap().unwrap().path();
        assert_eq!(fs::read_to_string(aside.join(".env")).unwrap(), "KEY=1");
        assert_eq!(fs::read_to_string(aside.join("data/a.csv")).unwrap(), "1");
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
                None,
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
                None,
                false
            ),
            SweepDecision::Nothing
        );
        assert_eq!(
            sweep_decision(&repo_dir.0, None, Some(&wt.branch_name), None, false),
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
