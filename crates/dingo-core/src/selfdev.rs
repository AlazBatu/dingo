//! Local self-development support (new-build detection) and safe GitHub
//! contribution helpers (`issue` / `pull request` drafts through `gh`).
//!
//! Nothing in this module mutates the running process. Update detection is a
//! pure metadata comparison, and contribution drafts are built in memory so a
//! caller can show a dry-run preview before anything leaves the machine.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde::{Deserialize, Serialize};

/// Maximum title length sent to GitHub.
const MAX_TITLE_CHARS: usize = 120;
/// Maximum number of commit/file lines embedded in a pull-request body.
const MAX_BODY_LINES: usize = 80;

/// How the running `dingo` binary compares with the one installed on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum BuildStatus {
    /// The running binary is the newest build on disk.
    Current,
    /// A different, newer build is installed at `path`.
    Updated { path: PathBuf, build_id: String },
    /// The comparison could not be performed (missing path or unreadable metadata).
    Unknown { reason: String },
}

impl BuildStatus {
    /// Returns `true` when a newer build is waiting to be loaded.
    pub const fn is_update_available(&self) -> bool {
        matches!(self, Self::Updated { .. })
    }
}

/// Build identity for a binary path: package version, file size, and mtime.
///
/// A reinstall or a fresh `cargo build` changes the size and/or mtime, so the
/// identity changes even when the package version does not.
pub fn build_id_for_path(path: &Path) -> std::io::Result<String> {
    let stamp = file_stamp(path)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "not a readable file"))?;
    Ok(build_id_from_stamp(stamp.0, stamp.1))
}

/// Compares the running executable with the newest `dingo` binary reachable on
/// `PATH` (the usual install target).
///
/// `current_build_id` is the identity captured when the process started, so a
/// binary replaced in place under the same path is also detected.
pub fn check_installed_binary_update(current_exe: &Path, current_build_id: &str) -> BuildStatus {
    let installed = dingo_binary_on_path();
    check_binary_update(current_exe, current_build_id, installed.as_deref())
}

fn check_binary_update(
    current_exe: &Path,
    current_build_id: &str,
    installed: Option<&Path>,
) -> BuildStatus {
    let Some(current_stamp) = file_stamp(current_exe) else {
        return BuildStatus::Unknown {
            reason: format!("cannot read {}", current_exe.display()),
        };
    };
    let current_on_disk = build_id_from_stamp(current_stamp.0, current_stamp.1);
    let expected = if current_build_id.is_empty() {
        current_on_disk.clone()
    } else {
        current_build_id.to_owned()
    };

    // The path now points at a different file than the one this process started
    // from (for example `cargo install` replaced it in place).
    if current_on_disk != expected {
        return BuildStatus::Updated {
            path: current_exe.to_path_buf(),
            build_id: current_on_disk,
        };
    }

    let Some(installed) = installed else {
        return BuildStatus::Current;
    };
    if same_file(current_exe, installed) {
        return BuildStatus::Current;
    }
    let Some(installed_stamp) = file_stamp(installed) else {
        return BuildStatus::Current;
    };
    let installed_build_id = build_id_from_stamp(installed_stamp.0, installed_stamp.1);
    if installed_build_id == expected {
        return BuildStatus::Current;
    }
    if installed_stamp.1 > current_stamp.1 {
        BuildStatus::Updated {
            path: installed.to_path_buf(),
            build_id: installed_build_id,
        }
    } else {
        BuildStatus::Current
    }
}

fn build_id_from_stamp(len: u64, mtime_nanos: u128) -> String {
    format!("{}-{len}-{mtime_nanos}", env!("CARGO_PKG_VERSION"))
}

/// Returns `(file length, modification time in nanoseconds since the epoch)`.
fn file_stamp(path: &Path) -> Option<(u64, u128)> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    Some((meta.len(), system_time_nanos(meta.modified().ok()?)))
}

fn system_time_nanos(time: SystemTime) -> u128 {
    time.duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0)
}

fn same_file(left: &Path, right: &Path) -> bool {
    match (fs::canonicalize(left), fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

/// Finds the first executable named `dingo` on `PATH` (`.exe`/`.cmd` on Windows).
fn dingo_binary_on_path() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let names: &[&str] = if cfg!(windows) {
        &["dingo.exe", "dingo.cmd", "dingo.bat"]
    } else {
        &["dingo"]
    };
    std::env::split_paths(&path).find_map(|dir| {
        names
            .iter()
            .map(|name| dir.join(name))
            .find(|candidate| is_executable_file(candidate))
    })
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

/// GitHub contribution flavour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContributeKind {
    Issue,
    PullRequest,
}

impl ContributeKind {
    /// CLI / JSON label for this kind.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Issue => "issue",
            Self::PullRequest => "pull_request",
        }
    }

    const fn gh_subcommand(self) -> &'static str {
        match self {
            Self::Issue => "issue",
            Self::PullRequest => "pr",
        }
    }
}

/// A reviewable issue or pull-request draft. Nothing is submitted until
/// [`execute_contribute`] runs with `dry_run = false`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContributeDraft {
    pub kind: ContributeKind,
    pub title: String,
    pub body: String,
    /// `owner/name`; `None` uses the current repository.
    pub repo: Option<String>,
    pub labels: Vec<String>,
    /// PR base branch.
    pub base: Option<String>,
    /// PR head branch.
    pub head: Option<String>,
    /// Open the pull request as a draft.
    pub draft: bool,
}

impl ContributeDraft {
    /// Creates an empty draft for `title` / `body`.
    pub fn new(kind: ContributeKind, title: impl Into<String>, body: impl Into<String>) -> Self {
        Self {
            kind,
            title: title.into(),
            body: body.into(),
            repo: None,
            labels: Vec::new(),
            base: None,
            head: None,
            draft: false,
        }
    }

    /// Builder override for the target repository (`owner/name`).
    pub fn with_repo(mut self, repo: impl Into<String>) -> Self {
        self.repo = Some(repo.into());
        self
    }

    /// Builder override for labels.
    pub fn with_labels(mut self, labels: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.labels = labels.into_iter().map(Into::into).collect();
        self
    }

    /// Builder override for the pull-request base/head branches.
    pub fn with_branches(mut self, base: impl Into<String>, head: impl Into<String>) -> Self {
        self.base = Some(base.into());
        self.head = Some(head.into());
        self
    }

    /// Marks the pull request as a draft.
    pub const fn as_draft(mut self) -> Self {
        self.draft = true;
        self
    }

    /// Returns a copy with free-text fields redacted.
    ///
    /// [`execute_contribute`] always applies this, so a hand-built draft cannot
    /// leak a token that the prepare helpers would have removed.
    pub fn sanitized(&self) -> Self {
        let mut clean = self.clone();
        clean.title = redact_title(&self.title);
        clean.body = sanitize_diagnostics(&self.body);
        clean
    }
}

/// Result of [`execute_contribute`]. Dry runs stop after the command preview.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContributeOutcome {
    pub kind: ContributeKind,
    pub dry_run: bool,
    /// Exact shell-quoted `gh` command that was (or would be) run.
    pub command: String,
    /// URL printed by `gh` when an item was created.
    pub url: Option<String>,
    pub stdout: String,
    pub stderr: String,
}

/// Builds an issue draft from a short title, a human summary, and raw
/// diagnostics. Secrets and local home paths are redacted before embedding.
pub fn prepare_issue_draft(title: &str, summary: &str, diagnostics: &str) -> ContributeDraft {
    let summary = sanitize_diagnostics(summary);
    let diagnostics = sanitize_diagnostics(diagnostics);

    let mut body = String::new();
    if !summary.trim().is_empty() {
        body.push_str(summary.trim());
    }
    if !diagnostics.trim().is_empty() {
        if !body.is_empty() {
            body.push_str("\n\n");
        }
        body.push_str("## Diagnostics\n\n");
        body.push_str("<details>\n<summary>Environment and logs (redacted)</summary>\n\n");
        body.push_str("```text\n");
        body.push_str(diagnostics.trim_end());
        body.push_str("\n```\n\n</details>");
    }
    if body.is_empty() {
        body.push_str("No details provided.");
    }

    ContributeDraft::new(ContributeKind::Issue, sanitize_title(title), body)
}

/// Builds a pull-request draft from the current branch of `repo_root`.
///
/// The body records the branch, commits, changed files, and diff stat so a
/// reviewer can judge the change without opening the terminal. No network call
/// is made and nothing is pushed.
pub fn prepare_pr_draft(repo_root: &Path) -> Result<ContributeDraft, String> {
    git_capture(repo_root, &["rev-parse", "--is-inside-work-tree"])
        .map_err(|_| format!("{} is not a git repository", repo_root.display()))?;

    let branch = git_capture(repo_root, &["rev-parse", "--abbrev-ref", "HEAD"])
        .map_err(|_| "cannot resolve the current branch; create a commit first".to_owned())?;
    let base = detect_base_branch(repo_root).filter(|base| base != &branch);

    let commit_range = base
        .as_ref()
        .map(|base| format!("{base}..HEAD"))
        .unwrap_or_else(|| "HEAD".to_owned());
    let commits = if base.is_some() {
        git_capture(
            repo_root,
            &["log", "--oneline", "--no-decorate", &commit_range],
        )
    } else {
        git_capture(repo_root, &["log", "-1", "--oneline", "--no-decorate"])
    }
    .unwrap_or_default();

    let changed = match &base {
        Some(base) => {
            let range = format!("{base}...HEAD");
            git_capture(repo_root, &["diff", "--name-status", &range])
        }
        None => git_capture(repo_root, &["show", "--name-status", "--format=", "HEAD"]),
    }
    .unwrap_or_default();

    let stat = match &base {
        Some(base) => {
            let range = format!("{base}...HEAD");
            git_capture(repo_root, &["diff", "--stat", &range])
        }
        None => git_capture(repo_root, &["show", "--stat", "--format=", "HEAD"]),
    }
    .unwrap_or_default();

    let title = git_capture(repo_root, &["log", "-1", "--pretty=%s"]).unwrap_or_default();
    let title = if title.trim().is_empty() {
        "Update from Dingo".to_owned()
    } else {
        sanitize_title(&title)
    };
    let latest_body = git_capture(repo_root, &["log", "-1", "--pretty=%b"]).unwrap_or_default();
    let repo = git_capture(repo_root, &["remote", "get-url", "origin"])
        .ok()
        .and_then(|url| parse_github_repo(url.trim()));

    let mut body = String::new();
    let latest_body = sanitize_diagnostics(&latest_body);
    if !latest_body.trim().is_empty() {
        body.push_str(latest_body.trim());
        body.push_str("\n\n");
    }
    body.push_str("## Summary\n\n");
    body.push_str(&format!("- Branch: `{branch}`\n"));
    if let Some(base) = &base {
        body.push_str(&format!("- Base: `{base}`\n"));
    }
    body.push_str("\n## Commits\n\n```text\n");
    body.push_str(&truncate_lines(&commits, MAX_BODY_LINES));
    body.push_str("\n```\n\n## Changed files\n\n```text\n");
    body.push_str(&truncate_lines(&changed, MAX_BODY_LINES));
    body.push_str("\n```\n");
    let stat = truncate_lines(&stat, MAX_BODY_LINES);
    if !stat.trim().is_empty() {
        body.push_str("\n## Diff stat\n\n```text\n");
        body.push_str(&stat);
        body.push_str("\n```\n");
    }
    body.push_str(
        "\n## Checklist\n\n\
         - [ ] `cargo fmt --all`\n\
         - [ ] `cargo clippy --all-targets`\n\
         - [ ] `cargo test`\n",
    );

    let mut draft = ContributeDraft::new(ContributeKind::PullRequest, title, body);
    draft.repo = repo;
    draft.base = base;
    if branch != "HEAD" && draft.base.as_deref() != Some(branch.as_str()) {
        draft.head = Some(branch);
    }
    Ok(draft.sanitized())
}

/// Redacts credentials and local home paths from diagnostics text.
///
/// Covered: URL userinfo, `Bearer` tokens, `key=value` assignments, common
/// provider prefixes (`sk-`, `ghp_`, `github_pat_`, `xox…`, `AKIA…`, `AIza…`),
/// JWTs, and `/Users/<name>` / `/home/<name>` / `C:\Users\<name>` paths.
/// The function is idempotent: sanitizing already-clean text changes nothing.
pub fn sanitize_diagnostics(input: &str) -> String {
    let mut output = input.to_owned();
    for (pattern, replacement) in redaction_patterns() {
        output = pattern.replace_all(&output, *replacement).into_owned();
    }
    output
}

fn redaction_patterns() -> &'static Vec<(Regex, &'static str)> {
    static PATTERNS: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        let mut patterns = Vec::new();
        let mut push = |pattern: &str, replacement: &'static str| {
            patterns.push((
                Regex::new(pattern).expect("selfdev redaction regex is valid"),
                replacement,
            ));
        };

        // https://user:password@host -> https://<redacted>@host
        push(
            r"(?i)\b(https?://)[^/\s:@]+:[^/\s@]+@",
            "${1}<redacted>@",
        );
        // Authorization headers consume the whole value, including multi-word
        // schemes such as "Bearer <token>" and "Basic <credentials>".
        push(
            r#"(?i)\b(authorization)\b(\s*['"]?\s*[:=]\s*)['"]?[^\r\n]+"#,
            "${1}${2}<redacted>",
        );
        // Bare Bearer tokens outside an Authorization header.
        push(r"(?i)\bbearer\s+[A-Za-z0-9._~+/=-]{8,}", "Bearer <redacted>");
        // token=..., PREFIX_API_KEY=..., MY_SERVICE_TOKEN: ..., password = "...".
        // The optional prefix keeps env-var names such as OPENAI_API_KEY covered:
        // `_` is a word character, so a plain \b would not match before API/TOKEN.
        push(
            r#"(?i)\b([A-Za-z0-9_.-]*(?:api[_-]?key|access[_-]?token|refresh[_-]?token|auth[_-]?token|client[_-]?secret|secret|password|passwd|pwd|token|authorization))(\s*['"]?\s*[:=]\s*)['"]?[^\s'"]{4,}['"]?"#,
            "${1}${2}<redacted>",
        );
        // Well-known provider/API key prefixes.
        push(
            r"\b(?:sk-(?:proj-|ant-)?[A-Za-z0-9_-]{10,}|gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|xox[baprs]-[A-Za-z0-9-]{10,}|AKIA[0-9A-Z]{16}|AIza[0-9A-Za-z_-]{30,})",
            "<redacted>",
        );
        // JWT / JWS compact serialization.
        push(
            r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}",
            "<redacted>",
        );
        // Unix home directories.
        push(r#"(?m)(/Users/|/home/)[^/\s:'"]+"#, "~");
        // Windows home directories.
        push(r"(?i)[A-Z]:\\Users\\[^\\\s]+", "~");

        patterns
    })
}

/// Builds the exact `gh` argv for a draft. Arguments are passed as separate
/// vector items, never through a shell, so values cannot be re-interpreted.
pub fn build_gh_args(draft: &ContributeDraft) -> Vec<String> {
    let mut args = vec![
        draft.kind.gh_subcommand().to_owned(),
        "create".to_owned(),
        "--title".to_owned(),
        draft.title.clone(),
        "--body".to_owned(),
        draft.body.clone(),
    ];
    if let Some(repo) = &draft.repo {
        args.push("--repo".to_owned());
        args.push(repo.clone());
    }
    for label in &draft.labels {
        args.push("--label".to_owned());
        args.push(label.clone());
    }
    if draft.kind == ContributeKind::PullRequest {
        if let Some(base) = &draft.base {
            args.push("--base".to_owned());
            args.push(base.clone());
        }
        if let Some(head) = &draft.head {
            args.push("--head".to_owned());
            args.push(head.clone());
        }
        if draft.draft {
            args.push("--draft".to_owned());
        }
    }
    args
}

/// Runs `gh issue create` or `gh pr create` for a sanitized copy of `draft`.
///
/// With `dry_run = true` the command preview is returned without spawning
/// anything. With `dry_run = false` the draft must pass validation first.
pub fn execute_contribute(
    draft: &ContributeDraft,
    dry_run: bool,
) -> Result<ContributeOutcome, String> {
    let clean = draft.sanitized();
    validate_draft(&clean)?;
    let args = build_gh_args(&clean);
    let command = render_command("gh", &args);

    if dry_run {
        return Ok(ContributeOutcome {
            kind: clean.kind,
            dry_run: true,
            command,
            url: None,
            stdout: String::new(),
            stderr: String::new(),
        });
    }

    let mut gh_cmd = Command::new("gh");
    gh_cmd.args(&args);
    let output = crate::process::command_output(gh_cmd).map_err(|error| {
        format!("failed to run gh ({error}); install GitHub CLI from https://cli.github.com")
    })?;
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    if !output.status.success() {
        let status = output
            .status
            .code()
            .map(|code| code.to_string())
            .unwrap_or_else(|| "signal".to_owned());
        return Err(format!(
            "gh {} create failed (exit {status}): {}",
            clean.kind.gh_subcommand(),
            if stderr.is_empty() {
                "no error output"
            } else {
                &stderr
            }
        ));
    }

    let url = stdout
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| line.starts_with("http"))
        .map(str::to_owned);

    Ok(ContributeOutcome {
        kind: clean.kind,
        dry_run: false,
        command,
        url,
        stdout,
        stderr,
    })
}

fn validate_draft(draft: &ContributeDraft) -> Result<(), String> {
    if draft.title.trim().is_empty() {
        return Err("contribution title cannot be empty".to_owned());
    }
    if let Some(repo) = &draft.repo {
        if !valid_repo(repo) {
            return Err(format!(
                "repository must look like owner/name, got {repo:?}"
            ));
        }
    }
    for label in &draft.labels {
        if label.trim().is_empty() || label.starts_with('-') || label.chars().any(char::is_control)
        {
            return Err(format!("invalid label {label:?}"));
        }
    }
    for (name, value) in [("base", &draft.base), ("head", &draft.head)] {
        if let Some(value) = value {
            if value.trim().is_empty()
                || value.starts_with('-')
                || value
                    .chars()
                    .any(|ch| ch.is_whitespace() || ch.is_control())
            {
                return Err(format!("invalid {name} branch {value:?}"));
            }
        }
    }
    Ok(())
}

fn valid_repo(repo: &str) -> bool {
    let mut parts = repo.split('/');
    matches!(
        (parts.next(), parts.next(), parts.next()),
        (Some(owner), Some(name), None) if valid_repo_segment(owner) && valid_repo_segment(name)
    )
}

fn valid_repo_segment(segment: &str) -> bool {
    !segment.is_empty()
        && !segment.starts_with('-')
        && segment
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
}

/// Redacts and truncates a title without substituting a fallback.
fn redact_title(title: &str) -> String {
    let collapsed = sanitize_diagnostics(title)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if collapsed.chars().count() <= MAX_TITLE_CHARS {
        return collapsed;
    }
    let mut truncated: String = collapsed.chars().take(MAX_TITLE_CHARS).collect();
    truncated = truncated.trim_end().to_owned();
    truncated.push('…');
    truncated
}

fn sanitize_title(title: &str) -> String {
    let redacted = redact_title(title);
    if redacted.is_empty() {
        "Dingo contribution".to_owned()
    } else {
        redacted
    }
}

fn truncate_lines(text: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= max_lines {
        return lines.join("\n");
    }
    let hidden = lines.len() - max_lines;
    let mut joined = lines[..max_lines].join("\n");
    joined.push_str(&format!("\n… +{hidden} more lines"));
    joined
}

fn git_capture(repo_root: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(args)
        .output()
        .map_err(|error| format!("failed to run git: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn detect_base_branch(repo_root: &Path) -> Option<String> {
    if let Ok(remote) = git_capture(
        repo_root,
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
    ) {
        let name = remote.trim().strip_prefix("origin/").unwrap_or(&remote);
        if !name.is_empty() {
            return Some(name.to_owned());
        }
    }
    for candidate in ["main", "master"] {
        let reference = format!("refs/heads/{candidate}");
        if git_capture(repo_root, &["rev-parse", "--verify", "--quiet", &reference]).is_ok() {
            return Some(candidate.to_owned());
        }
    }
    None
}

/// Extracts `owner/name` from a GitHub remote URL.
fn parse_github_repo(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("git@github.com:")
        .or_else(|| url.strip_prefix("ssh://git@github.com/"))
        .or_else(|| url.strip_prefix("https://github.com/"))
        .or_else(|| url.strip_prefix("http://github.com/"))?;
    let rest = rest.trim_end_matches('/').trim_end_matches(".git");
    let mut parts = rest.split('/');
    let owner = parts.next()?;
    let name = parts.next()?;
    if parts.next().is_some() || !valid_repo_segment(owner) || !valid_repo_segment(name) {
        return None;
    }
    Some(format!("{owner}/{name}"))
}

fn render_command(program: &str, args: &[String]) -> String {
    let parts: Vec<&str> = std::iter::once(program)
        .chain(args.iter().map(String::as_str))
        .collect();
    shlex::try_join(parts.iter().copied()).unwrap_or_else(|_| parts.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::FileTimes;
    use std::time::Duration;

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let path = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_with_mtime(path: &Path, contents: &[u8], delta: Duration) {
        fs::write(path, contents).expect("write test binary");
        let base = SystemTime::now() - Duration::from_secs(60);
        let mtime = if delta >= Duration::ZERO {
            base + delta
        } else {
            base - delta
        };
        let file = fs::OpenOptions::new()
            .write(true)
            .open(path)
            .expect("open test binary");
        file.set_times(FileTimes::new().set_modified(mtime))
            .expect("set mtime");
    }

    // --- build update detection -------------------------------------------

    #[test]
    fn build_id_reflects_content_and_version() {
        let dir = TempDirGuard::new("dingo-selfdev-buildid");
        let binary = dir.0.join("dingo");
        write_with_mtime(&binary, b"first", Duration::from_secs(10));
        let first = build_id_for_path(&binary).expect("build id");
        assert!(first.starts_with(env!("CARGO_PKG_VERSION")));
        assert!(first.contains("-5-"));

        write_with_mtime(&binary, b"second build", Duration::from_secs(120));
        let second = build_id_for_path(&binary).expect("build id");
        assert_ne!(first, second);
    }

    #[test]
    fn matching_build_is_current() {
        let dir = TempDirGuard::new("dingo-selfdev-current");
        let current = dir.0.join("dingo");
        write_with_mtime(&current, b"running", Duration::from_secs(10));
        let build_id = build_id_for_path(&current).expect("build id");
        assert_eq!(
            check_binary_update(&current, &build_id, None),
            BuildStatus::Current
        );
        assert_eq!(
            check_binary_update(&current, &build_id, Some(&current)),
            BuildStatus::Current
        );
    }

    #[test]
    fn newer_installed_binary_is_reported() {
        let dir = TempDirGuard::new("dingo-selfdev-update");
        let current = dir.0.join("dingo");
        write_with_mtime(&current, b"old", Duration::from_secs(10));
        let build_id = build_id_for_path(&current).expect("build id");

        let installed = dir.0.join("dingo-new");
        write_with_mtime(
            &installed,
            b"new build with more bytes",
            Duration::from_secs(90),
        );
        let installed_id = build_id_for_path(&installed).expect("installed build id");

        match check_binary_update(&current, &build_id, Some(&installed)) {
            BuildStatus::Updated { path, build_id } => {
                assert_eq!(path, installed);
                assert_eq!(build_id, installed_id);
            }
            other => panic!("expected updated, got {other:?}"),
        }
    }

    #[test]
    fn older_installed_binary_keeps_current() {
        let dir = TempDirGuard::new("dingo-selfdev-older");
        let current = dir.0.join("dingo");
        write_with_mtime(&current, b"current build", Duration::from_secs(120));
        let build_id = build_id_for_path(&current).expect("build id");

        let installed = dir.0.join("dingo-old");
        write_with_mtime(&installed, b"old", Duration::from_secs(10));

        assert_eq!(
            check_binary_update(&current, &build_id, Some(&installed)),
            BuildStatus::Current
        );
        assert!(!BuildStatus::Current.is_update_available());
    }

    #[test]
    fn in_place_replacement_is_detected() {
        let dir = TempDirGuard::new("dingo-selfdev-replace");
        let current = dir.0.join("dingo");
        write_with_mtime(&current, b"first", Duration::from_secs(10));
        let captured = build_id_for_path(&current).expect("build id");

        write_with_mtime(&current, b"replaced build", Duration::from_secs(300));
        match check_binary_update(&current, &captured, None) {
            BuildStatus::Updated { path, build_id } => {
                assert_eq!(path, current);
                assert_ne!(build_id, captured);
            }
            other => panic!("expected updated, got {other:?}"),
        }
    }

    #[test]
    fn unreadable_executable_is_unknown() {
        let dir = TempDirGuard::new("dingo-selfdev-missing");
        let missing = dir.0.join("does-not-exist");
        match check_binary_update(&missing, "anything", None) {
            BuildStatus::Unknown { reason } => assert!(reason.contains("does-not-exist")),
            other => panic!("expected unknown, got {other:?}"),
        }
    }

    // --- redaction ---------------------------------------------------------

    #[test]
    fn redacts_credentials_and_home_paths() {
        let raw = concat!(
            "token=supersecretvalue\n",
            "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.signature123456\n",
            "api_key = sk-proj-abcdefghijklmnopqrstuvwxyz\n",
            "github=ghp_abcdefghijklmnopqrstuvwxyz0123456789\n",
            "url=https://alice:hunter2@example.com/path\n",
            "home=/Users/alice/work/dingo\n",
            "other=/home/bob/dingo\n",
            "windows=C:\\Users\\carol\\dingo\n",
            "plain text remains untouched\n"
        );

        let clean = sanitize_diagnostics(raw);
        assert!(!clean.contains("supersecretvalue"));
        assert!(!clean.contains("eyJhbGciOiJIUzI1NiJ9"));
        assert!(!clean.contains("sk-proj-"));
        assert!(!clean.contains("ghp_"));
        assert!(!clean.contains("alice:hunter2"));
        assert!(!clean.contains("alice"));
        assert!(!clean.contains("bob"));
        assert!(!clean.contains("carol"));
        assert!(clean.contains("<redacted>"));
        assert!(clean.contains("~/work/dingo"));
        assert!(clean.contains("plain text remains untouched"));
    }

    #[test]
    fn redacts_authorization_schemes_and_prefixed_env_vars() {
        let raw = concat!(
            "Authorization: Bearer opaqueTokenValue123\n",
            "Authorization: Basic dXNlcjpwYXNz\n",
            "OPENAI_API_KEY=sk-proj-abcdefghijklmnopqrstuvwxyz\n",
            "GITHUB_TOKEN=ghp_abcdefghijklmnopqrstuvwxyz0123456789\n",
            "MY_SERVICE_TOKEN=serviceTokenValue123\n",
            "PREFIX_API_KEY = \"prefixedKeyValue123\"\n",
            "NORMAL_FLAG=enabled\n"
        );

        let clean = sanitize_diagnostics(raw);
        for secret in [
            "opaqueTokenValue123",
            "dXNlcjpwYXNz",
            "sk-proj-",
            "ghp_",
            "serviceTokenValue123",
            "prefixedKeyValue123",
        ] {
            assert!(!clean.contains(secret), "leaked {secret}: {clean}");
        }
        assert!(clean.contains("Authorization: <redacted>"));
        assert!(clean.contains("OPENAI_API_KEY=<redacted>"));
        assert!(clean.contains("GITHUB_TOKEN=<redacted>"));
        assert!(clean.contains("MY_SERVICE_TOKEN=<redacted>"));
        assert!(clean.contains("PREFIX_API_KEY = <redacted>"));
        assert!(clean.contains("NORMAL_FLAG=enabled"));
    }

    #[test]
    fn redaction_is_idempotent() {
        let raw = "token=abc12345\nBearer abcdefghijkl\n/Users/alice/dingo";
        let once = sanitize_diagnostics(raw);
        let twice = sanitize_diagnostics(&once);
        assert_eq!(once, twice);
    }

    #[test]
    fn issue_draft_embeds_redacted_diagnostics() {
        let draft = prepare_issue_draft(
            "Crash on launch",
            "Dingo exits after login.",
            "token=secretvalue123\nhome=/Users/alice/project",
        );
        assert_eq!(draft.kind, ContributeKind::Issue);
        assert_eq!(draft.title, "Crash on launch");
        assert!(draft.body.contains("Dingo exits after login."));
        assert!(draft.body.contains("## Diagnostics"));
        assert!(draft.body.contains("~/project"));
        assert!(!draft.body.contains("secretvalue123"));
        assert!(!draft.body.contains("alice"));
    }

    // --- gh args / execution ----------------------------------------------

    #[test]
    fn issue_args_are_shell_safe_and_complete() {
        let draft = prepare_issue_draft("Crash", "Details", "")
            .with_repo("acme/dingo")
            .with_labels(["bug", "triage"]);
        let args = build_gh_args(&draft);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();

        assert_eq!(&args[..2], ["issue", "create"]);
        assert!(args.windows(2).any(|pair| pair == ["--repo", "acme/dingo"]));
        assert!(args.windows(2).any(|pair| pair == ["--label", "bug"]));
        assert!(args.windows(2).any(|pair| pair == ["--label", "triage"]));
        assert!(!args.contains(&"--draft"));
        assert!(!args.contains(&"--base"));
    }

    #[test]
    fn pull_request_args_include_branches_and_draft_flag() {
        let draft = ContributeDraft::new(ContributeKind::PullRequest, "Fix race", "Body")
            .with_repo("acme/dingo")
            .with_branches("main", "fix/race")
            .as_draft();
        let args = build_gh_args(&draft);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();

        assert_eq!(&args[..2], ["pr", "create"]);
        assert!(args.windows(2).any(|pair| pair == ["--base", "main"]));
        assert!(args.windows(2).any(|pair| pair == ["--head", "fix/race"]));
        assert!(args.contains(&"--draft"));
    }

    #[test]
    fn dry_run_previews_without_spawning_gh_and_redacts() {
        let draft =
            prepare_issue_draft("Crash", "token=supersecretvalue", "Bearer abcdefghijklmnop");
        let outcome = execute_contribute(&draft, true).expect("dry run");
        assert!(outcome.dry_run);
        assert!(outcome.command.starts_with("gh issue create"));
        assert!(outcome.command.contains("--title"));
        assert!(!outcome.command.contains("supersecretvalue"));
        assert!(!outcome.command.contains("abcdefghijklmnop"));
        assert!(outcome.url.is_none());
        assert!(outcome.stdout.is_empty());
    }

    #[test]
    fn invalid_repo_is_rejected_before_running() {
        let draft =
            ContributeDraft::new(ContributeKind::Issue, "Title", "Body").with_repo("-evil/repo");
        let error = execute_contribute(&draft, true).expect_err("invalid repo");
        assert!(error.contains("owner/name"));
    }

    #[test]
    fn empty_title_is_rejected_before_running() {
        let draft = ContributeDraft::new(ContributeKind::Issue, "   ", "Body");
        let error = execute_contribute(&draft, true).expect_err("empty title");
        assert!(error.contains("title"));
    }

    #[test]
    fn github_remote_urls_are_parsed() {
        assert_eq!(
            parse_github_repo("git@github.com:acme/dingo.git"),
            Some("acme/dingo".to_owned())
        );
        assert_eq!(
            parse_github_repo("https://github.com/acme/dingo.git"),
            Some("acme/dingo".to_owned())
        );
        assert_eq!(
            parse_github_repo("ssh://git@github.com/acme/dingo"),
            Some("acme/dingo".to_owned())
        );
        assert_eq!(parse_github_repo("https://gitlab.com/acme/dingo"), None);
    }

    // --- pull-request draft from a real repository ------------------------

    fn git(repo: &Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .status()
            .expect("run git");
        assert!(status.success(), "git {args:?} failed");
    }

    #[test]
    fn pull_request_draft_describes_branch_and_changes() {
        let dir = TempDirGuard::new("dingo-selfdev-pr");
        git(&dir.0, &["init", "-q", "-b", "main"]);
        git(&dir.0, &["config", "user.email", "test@example.com"]);
        git(&dir.0, &["config", "user.name", "Dingo Test"]);

        fs::write(dir.0.join("README.md"), "base\n").expect("write readme");
        git(&dir.0, &["add", "-A"]);
        git(&dir.0, &["commit", "-q", "-m", "Initial import"]);

        git(&dir.0, &["checkout", "-q", "-b", "feature/selfdev"]);
        fs::write(dir.0.join("selfdev.txt"), "contribution\n").expect("write change");
        git(&dir.0, &["add", "-A"]);
        git(&dir.0, &["commit", "-q", "-m", "Add contribution helper"]);

        let draft = prepare_pr_draft(&dir.0).expect("prepare pr draft");
        assert_eq!(draft.kind, ContributeKind::PullRequest);
        assert_eq!(draft.title, "Add contribution helper");
        assert_eq!(draft.base.as_deref(), Some("main"));
        assert_eq!(draft.head.as_deref(), Some("feature/selfdev"));
        assert!(draft.body.contains("feature/selfdev"));
        assert!(draft.body.contains("selfdev.txt"));
        assert!(draft.body.contains("Add contribution helper"));
        assert!(draft.repo.is_none());
    }

    #[test]
    fn pull_request_draft_rejects_non_repo() {
        let dir = TempDirGuard::new("dingo-selfdev-not-repo");
        let error = prepare_pr_draft(&dir.0).expect_err("not a repo");
        assert!(error.contains("not a git repository"));
    }

    #[test]
    fn pull_request_draft_redacts_commit_message_secrets() {
        let dir = TempDirGuard::new("dingo-selfdev-pr-secret");
        git(&dir.0, &["init", "-q", "-b", "main"]);
        git(&dir.0, &["config", "user.email", "test@example.com"]);
        git(&dir.0, &["config", "user.name", "Dingo Test"]);

        fs::write(dir.0.join("README.md"), "base\n").expect("write readme");
        git(&dir.0, &["add", "-A"]);
        git(
            &dir.0,
            &["commit", "-q", "-m", "Ship with token=supersecretvalue"],
        );

        let draft = prepare_pr_draft(&dir.0).expect("prepare pr draft");
        assert!(!draft.title.contains("supersecretvalue"));
        assert!(!draft.body.contains("supersecretvalue"));
    }
}
