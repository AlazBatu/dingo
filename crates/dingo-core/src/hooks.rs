//! Lifecycle hooks modeled after Claude Code / Hermes.
//!
//! Hooks are shell commands configured in `<project>/.dingo/hooks.toml` and
//! `$HOME/.dingo/hooks.toml`. A hook observes a lifecycle event, receives a JSON payload on
//! stdin (plus `DINGO_HOOK_EVENT` / `DINGO_TOOL_NAME` in its environment), and communicates
//! its verdict through its exit status:
//!
//! * `0` — allow; the next matching hook runs.
//! * `2` — block; `stderr` (falling back to `stdout`) becomes the block reason.
//! * any other status — the hook failed; surfaced as [`HookDecision::Error`].
//!
//! A hook that exceeds its timeout (default [`DEFAULT_HOOK_TIMEOUT_SECS`] seconds) is killed
//! together with its process group and reported as an error.
//!
//! ```toml
//! [[hooks]]
//! event = "PreToolUse"
//! matcher = "Bash|Edit"          # regex over the tool name; omit to match every tool
//! command = "scripts/check-tool.sh"
//! timeout_secs = 5               # optional per-rule override
//!
//! [[hooks]]
//! event = "SessionStart"
//! command = "scripts/warm-cache.sh"
//! ```
//!
//! Global hooks load first, project hooks second, and both run in declaration order.
//! Project hooks load only while their exact content matches an approval recorded for that
//! project with `dingo trust approve hook`; otherwise they are skipped with a warning.

use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::str::FromStr;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

use crate::process::{configure_process_group, spawn_command, ChildProcessGroupGuard};
use crate::trust::{
    approval_hint, approve_trust, check_trust, warn_once, TrustDecision, TrustEntry, TrustKind,
};

/// Timeout applied to a hook command when [`HookRule::timeout_secs`] is unset.
pub const DEFAULT_HOOK_TIMEOUT_SECS: u64 = 10;

/// Project hooks file, relative to the project root. Trust approvals are keyed by
/// the project root plus this path.
pub const PROJECT_HOOKS_REL_PATH: &str = ".dingo/hooks.toml";

/// Maximum number of bytes captured from each of a hook's stdout/stderr streams.
const MAX_CAPTURE_BYTES: usize = 64 * 1024;

/// Maximum number of characters kept in a block reason or error summary.
const MAX_REASON_CHARS: usize = 2_000;

/// Grace period between SIGTERM and SIGKILL when a hook times out.
const KILL_GRACE: Duration = Duration::from_millis(250);

/// How long to wait for a stream reader thread after the hook process has exited.
const READER_JOIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Poll interval for the hook's exit status.
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Lifecycle point at which hooks may run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum HookEvent {
    /// Before a tool call is executed; exit code 2 blocks the call.
    PreToolUse,
    /// After a tool call has completed.
    PostToolUse,
    /// When an agent session starts.
    SessionStart,
    /// When the agent finishes a turn or session.
    OnStop,
}

impl HookEvent {
    /// Every supported event, in declaration order.
    pub const ALL: [HookEvent; 4] = [
        HookEvent::PreToolUse,
        HookEvent::PostToolUse,
        HookEvent::SessionStart,
        HookEvent::OnStop,
    ];

    /// Canonical name, also used for `DINGO_HOOK_EVENT`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PreToolUse => "PreToolUse",
            Self::PostToolUse => "PostToolUse",
            Self::SessionStart => "SessionStart",
            Self::OnStop => "OnStop",
        }
    }

    /// Whether the event carries a tool name that a `matcher` can filter on.
    pub const fn is_tool_event(self) -> bool {
        matches!(self, Self::PreToolUse | Self::PostToolUse)
    }
}

impl fmt::Display for HookEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for HookEvent {
    type Err = String;

    /// Accepts `PreToolUse`, `pre_tool_use`, `pre-tool-use`, `SessionStart`, `stop`, and
    /// similar spellings (case-insensitive, separators optional).
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let key: String = value
            .chars()
            .filter(|ch| !matches!(ch, '_' | '-' | ' '))
            .flat_map(char::to_lowercase)
            .collect();
        match key.as_str() {
            "pretooluse" => Ok(Self::PreToolUse),
            "posttooluse" => Ok(Self::PostToolUse),
            "sessionstart" | "start" => Ok(Self::SessionStart),
            "onstop" | "stop" => Ok(Self::OnStop),
            _ => Err(format!(
                "invalid hook event '{value}'; expected PreToolUse, PostToolUse, SessionStart or OnStop"
            )),
        }
    }
}

impl Serialize for HookEvent {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for HookEvent {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        raw.parse().map_err(serde::de::Error::custom)
    }
}

/// A single hook entry from `hooks.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookRule {
    /// Lifecycle event this rule reacts to.
    pub event: HookEvent,
    /// Optional regex matched against the tool name. `None`, empty and `"*"` match every tool.
    /// For non-tool events the matcher does not restrict execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matcher: Option<String>,
    /// Shell command executed with `sh -c` (via `cmd /C` on Windows).
    pub command: String,
    /// Per-rule hard timeout in seconds; `None` uses [`DEFAULT_HOOK_TIMEOUT_SECS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
}

impl HookRule {
    /// Returns `true` when this rule applies to `tool_name`.
    pub fn matches(&self, tool_name: Option<&str>) -> bool {
        let Some(matcher) = self
            .matcher
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
        else {
            return true;
        };
        if matcher == "*" {
            return true;
        }
        let Some(tool_name) = tool_name else {
            // Matchers only restrict tool events; SessionStart/OnStop hooks always run.
            return true;
        };
        match Regex::new(matcher) {
            Ok(regex) => regex.is_match(tool_name),
            // An invalid regex degrades to an exact, case-insensitive tool-name match.
            Err(_) => tool_name.eq_ignore_ascii_case(matcher),
        }
    }

    /// Effective timeout for this rule, clamped to at least one second.
    pub fn timeout(&self) -> Duration {
        Duration::from_secs(
            self.timeout_secs
                .unwrap_or(DEFAULT_HOOK_TIMEOUT_SECS)
                .max(1),
        )
    }
}

/// Errors returned while loading `hooks.toml` files.
#[derive(Debug, Error)]
pub enum HooksConfigError {
    #[error("failed to read hooks config {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("failed to parse hooks config {path}: {source}")]
    Parse {
        path: PathBuf,
        #[source]
        source: Box<toml::de::Error>,
    },

    #[error("failed to check trust for project hooks {path}: {source}")]
    Trust {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// Why a project's hooks were left out of a load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkippedProjectHooks {
    /// The current content is not the approved one.
    NotApproved {
        path: PathBuf,
        decision: TrustDecision,
        /// What the user has to do about it.
        hint: String,
    },
    /// The file or its approval could not be read or parsed.
    Unusable(String),
}

impl From<HooksConfigError> for SkippedProjectHooks {
    fn from(err: HooksConfigError) -> Self {
        Self::Unusable(err.to_string())
    }
}

impl fmt::Display for SkippedProjectHooks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotApproved {
                path,
                decision,
                hint,
            } => {
                let why = match decision {
                    TrustDecision::Changed { .. } => "changed since it was approved",
                    _ => "not approved",
                };
                write!(
                    f,
                    "skipping project hooks {} ({why}); {hint}",
                    path.display()
                )
            }
            Self::Unusable(why) => write!(f, "skipping project hooks: {why}"),
        }
    }
}

/// Approves the current content of `<project_dir>/.dingo/hooks.toml` for that project only.
pub fn approve_project_hooks(
    project_dir: &Path,
    data_dir: &Path,
    label: Option<String>,
    now_ms: i64,
) -> io::Result<TrustEntry> {
    let content = fs::read(project_dir.join(PROJECT_HOOKS_REL_PATH))?;
    approve_trust(
        data_dir,
        TrustKind::Hook,
        Some(project_dir),
        PROJECT_HOOKS_REL_PATH,
        &content,
        label,
        now_ms,
    )
}

/// Result of [`HooksConfig::load`]: the rules allowed to run, plus any skipped project hooks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedHooks {
    pub config: HooksConfig,
    pub skipped: Option<SkippedProjectHooks>,
}

/// Hook entries loaded from the global and project `hooks.toml` files.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HooksConfig {
    /// Rules in execution order.
    #[serde(alias = "hook")]
    pub hooks: Vec<HookRule>,
}

impl HooksConfig {
    /// Parses a `hooks.toml` document.
    pub fn from_toml_str(input: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(input)
    }

    /// Loads `$HOME/.dingo/hooks.toml`, then `<project_dir>/.dingo/hooks.toml` when its content
    /// matches the approval recorded in the trust store under `data_dir`.
    ///
    /// Missing files yield an empty config. An unreadable or malformed global file is an error.
    /// Any problem on the project side only skips the project's hooks, so a repository can
    /// never switch off the user's own.
    pub fn load(project_dir: &Path, data_dir: &Path) -> Result<LoadedHooks, HooksConfigError> {
        Self::load_with(
            project_dir,
            crate::config::user_home_dir().as_deref(),
            data_dir,
        )
    }

    /// Same as [`HooksConfig::load`] with an explicit home directory for deterministic testing.
    pub fn load_with(
        project_dir: &Path,
        home_dir: Option<&Path>,
        data_dir: &Path,
    ) -> Result<LoadedHooks, HooksConfigError> {
        let mut config = Self::default();
        if let Some(home) = home_dir {
            let path = home.join(PROJECT_HOOKS_REL_PATH);
            if let Some(raw) = read_optional(&path)? {
                config.merge(Self::parse_file(&path, raw)?);
            }
        }

        let skipped = match Self::load_project(project_dir, data_dir) {
            Ok(project) => {
                config.merge(project);
                None
            }
            Err(skipped) => Some(skipped),
        };
        Ok(LoadedHooks { config, skipped })
    }

    /// The project's own hooks, empty when it has none, or why they may not run.
    fn load_project(project_dir: &Path, data_dir: &Path) -> Result<Self, SkippedProjectHooks> {
        let path = project_dir.join(PROJECT_HOOKS_REL_PATH);
        let Some(raw) = read_optional(&path)? else {
            return Ok(Self::default());
        };
        let decision = check_trust(
            data_dir,
            TrustKind::Hook,
            Some(project_dir),
            PROJECT_HOOKS_REL_PATH,
            &raw,
        )
        .map_err(|source| HooksConfigError::Trust {
            path: path.clone(),
            source,
        })?;
        if !decision.is_trusted() {
            return Err(SkippedProjectHooks::NotApproved {
                path,
                decision,
                hint: approval_hint(data_dir, TrustKind::Hook, None, project_dir),
            });
        }
        Ok(Self::parse_file(&path, raw)?)
    }

    /// Appends `other`'s rules after this config's rules.
    pub fn merge(&mut self, other: Self) {
        self.hooks.extend(other.hooks);
    }

    /// Whether no hooks are configured at all.
    pub fn is_empty(&self) -> bool {
        self.hooks.is_empty()
    }

    /// Rules that apply to `event` and `tool_name`, in declaration order.
    ///
    /// Rules with a blank command are ignored so a half-written config cannot execute `sh -c ""`.
    pub fn matching(&self, event: HookEvent, tool_name: Option<&str>) -> Vec<&HookRule> {
        self.hooks
            .iter()
            .filter(|rule| rule.event == event)
            .filter(|rule| !rule.command.trim().is_empty())
            .filter(|rule| rule.matches(tool_name))
            .collect()
    }

    fn parse_file(path: &Path, raw: Vec<u8>) -> Result<Self, HooksConfigError> {
        let raw = String::from_utf8(raw).map_err(|err| HooksConfigError::Io {
            path: path.to_path_buf(),
            source: io::Error::new(io::ErrorKind::InvalidData, err),
        })?;
        Self::from_toml_str(&raw).map_err(|source| HooksConfigError::Parse {
            path: path.to_path_buf(),
            source: Box::new(source),
        })
    }
}

/// Reads `path`, treating a missing file as `None`.
fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, HooksConfigError> {
    match fs::read(path) {
        Ok(raw) => Ok(Some(raw)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(HooksConfigError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

/// Loads the hooks a run may execute, reporting problems on stderr.
///
/// Returns `None` when no hooks apply or the config cannot be loaded. Skipped project hooks are
/// reported once per process for each distinct file content, so per-tool-call loads stay quiet.
pub fn load_for_run(project_dir: &Path, data_dir: &Path) -> Option<HooksConfig> {
    let loaded = match HooksConfig::load(project_dir, data_dir) {
        Ok(loaded) => loaded,
        Err(err) => {
            eprintln!("dingo: ignoring hooks config: {err}");
            return None;
        }
    };
    if let Some(skipped) = &loaded.skipped {
        let current_sha = match skipped {
            SkippedProjectHooks::NotApproved {
                decision:
                    TrustDecision::Untrusted { current_sha256 }
                    | TrustDecision::Changed { current_sha256, .. },
                ..
            } => current_sha256.as_str(),
            _ => "",
        };
        warn_once(&skipped.to_string(), current_sha);
    }
    (!loaded.config.is_empty()).then_some(loaded.config)
}

/// Outcome of running the matching hooks for one event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookDecision {
    /// Every matching hook exited 0 (or none matched).
    Allow,
    /// A hook exited 2 and vetoed the operation.
    Block { reason: String, command: String },
    /// A hook could not run, timed out, or exited with an unexpected status.
    Error(String),
}

impl HookDecision {
    /// Whether the operation may proceed.
    pub fn is_allow(&self) -> bool {
        matches!(self, Self::Allow)
    }

    /// Whether a hook blocked the operation.
    pub fn is_block(&self) -> bool {
        matches!(self, Self::Block { .. })
    }

    /// The block reason, when a hook blocked the operation.
    pub fn block_reason(&self) -> Option<&str> {
        match self {
            Self::Block { reason, .. } => Some(reason),
            _ => None,
        }
    }

    /// The error message, when hook execution failed.
    pub fn error_message(&self) -> Option<&str> {
        match self {
            Self::Error(message) => Some(message),
            _ => None,
        }
    }
}

impl fmt::Display for HookDecision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Allow => f.write_str("allow"),
            Self::Block { reason, command } => {
                write!(f, "blocked by `{command}`: {reason}")
            }
            Self::Error(message) => write!(f, "hook error: {message}"),
        }
    }
}

/// Executes every matching hook for `event` in declaration order.
///
/// `payload_json` is written verbatim to each hook's stdin (an empty payload becomes `{}`).
/// The first hook that exits 2 yields [`HookDecision::Block`]; the first unexpected failure
/// yields [`HookDecision::Error`]. `cwd` is the working directory of the hook processes.
pub fn run_hooks(
    config: &HooksConfig,
    event: HookEvent,
    tool_name: Option<&str>,
    payload_json: &str,
    cwd: &Path,
) -> HookDecision {
    run_hooks_with_cargo_target_dir(config, event, tool_name, payload_json, cwd, None)
}

/// Like [`run_hooks`], but exports `CARGO_TARGET_DIR` to hook processes when set (e.g. a shared
/// target directory for worktree runs).
pub fn run_hooks_with_cargo_target_dir(
    config: &HooksConfig,
    event: HookEvent,
    tool_name: Option<&str>,
    payload_json: &str,
    cwd: &Path,
    cargo_target_dir: Option<&Path>,
) -> HookDecision {
    let tool_name = tool_name.map(str::trim).filter(|name| !name.is_empty());
    let payload = if payload_json.trim().is_empty() {
        "{}"
    } else {
        payload_json
    };

    for rule in config.matching(event, tool_name) {
        let run = match execute_rule(rule, event, tool_name, payload, cwd, cargo_target_dir) {
            Ok(run) => run,
            Err(err) => {
                return HookDecision::Error(format!("failed to run hook `{}`: {err}", rule.command))
            }
        };

        if run.timed_out {
            return HookDecision::Error(format!(
                "hook `{}` timed out after {}s",
                rule.command,
                rule.timeout().as_secs()
            ));
        }

        match run.exit_code {
            Some(0) => continue,
            Some(2) => {
                return HookDecision::Block {
                    reason: block_reason(rule, &run),
                    command: rule.command.clone(),
                }
            }
            Some(code) => {
                return HookDecision::Error(format!(
                    "hook `{}` exited with status {code}: {}",
                    rule.command,
                    output_summary(&run)
                ))
            }
            None => {
                return HookDecision::Error(format!(
                    "hook `{}` terminated without an exit status: {}",
                    rule.command,
                    output_summary(&run)
                ))
            }
        }
    }

    HookDecision::Allow
}

/// Result of a single hook invocation.
struct HookRun {
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
    timed_out: bool,
}

fn execute_rule(
    rule: &HookRule,
    event: HookEvent,
    tool_name: Option<&str>,
    payload: &str,
    cwd: &Path,
    cargo_target_dir: Option<&Path>,
) -> io::Result<HookRun> {
    let mut command = shell_command(&rule.command);
    command
        .current_dir(cwd)
        .env("DINGO_HOOK_EVENT", event.as_str())
        .env("DINGO_TOOL_NAME", tool_name.unwrap_or_default())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(target) = cargo_target_dir {
        command.env("CARGO_TARGET_DIR", target);
    }
    configure_process_group(&mut command);

    let child = spawn_command(command, Stdio::piped(), Stdio::piped(), Stdio::piped())?;
    let mut guard = ChildProcessGroupGuard::try_new(child)?.with_grace(KILL_GRACE);

    // Feed the payload from a detached thread so a hook that ignores stdin cannot stall us.
    let stdin = guard.child_mut().and_then(|child| child.stdin.take());
    let payload = payload.to_owned();
    let (writer_done_tx, writer_done_rx) = mpsc::channel();
    thread::spawn(move || {
        if let Some(mut pipe) = stdin {
            let _ = pipe.write_all(payload.as_bytes());
            let _ = pipe.flush();
        }
        let _ = writer_done_tx.send(());
    });

    let stdout_rx = guard
        .child_mut()
        .and_then(|child| child.stdout.take())
        .map(spawn_capture);
    let stderr_rx = guard
        .child_mut()
        .and_then(|child| child.stderr.take())
        .map(spawn_capture);

    let deadline = Instant::now() + rule.timeout();
    let mut timed_out = false;

    let status = loop {
        match guard.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(err) => {
                let _ = guard.terminate_and_wait();
                return Err(err);
            }
        }

        if Instant::now() >= deadline {
            timed_out = true;
            break guard
                .terminate_and_wait()
                .ok_or_else(|| io::Error::other("hook child already consumed"))?;
        }

        thread::sleep(WAIT_POLL_INTERVAL);
    };

    let _ = writer_done_rx.recv_timeout(READER_JOIN_TIMEOUT);
    let stdout = stdout_rx
        .map(|rx| rx.recv_timeout(READER_JOIN_TIMEOUT).unwrap_or_default())
        .unwrap_or_default();
    let stderr = stderr_rx
        .map(|rx| rx.recv_timeout(READER_JOIN_TIMEOUT).unwrap_or_default())
        .unwrap_or_default();

    Ok(HookRun {
        exit_code: status.code(),
        stdout,
        stderr,
        timed_out,
    })
}

fn shell_command(command: &str) -> Command {
    // Hooks are trusted local configuration, mirroring Claude Code's shell-hook semantics.
    crate::process::shell_command(command)
}

/// Spawns a reader thread and forwards its bounded capture over a channel.
fn spawn_capture(mut reader: impl Read + Send + 'static) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(read_capped(&mut reader));
    });
    rx
}

/// Reads at most [`MAX_CAPTURE_BYTES`] from `reader`, noting truncation.
fn read_capped(mut reader: impl Read) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut truncated = false;

    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let room = MAX_CAPTURE_BYTES.saturating_sub(buf.len());
                if room == 0 {
                    truncated = true;
                    continue;
                }
                let take = n.min(room);
                buf.extend_from_slice(&chunk[..take]);
                if take < n {
                    truncated = true;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }

    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if truncated {
        text.push_str("\n...[output truncated]...");
    }
    text
}

fn block_reason(rule: &HookRule, run: &HookRun) -> String {
    non_empty(&run.stderr)
        .or_else(|| non_empty(&run.stdout))
        .map(clip)
        .unwrap_or_else(|| {
            format!(
                "hook `{}` blocked the operation (exit code 2)",
                rule.command
            )
        })
}

fn output_summary(run: &HookRun) -> String {
    non_empty(&run.stderr)
        .or_else(|| non_empty(&run.stdout))
        .map(clip)
        .unwrap_or_else(|| "no output".to_owned())
}

fn non_empty(text: &str) -> Option<&str> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

fn clip(text: &str) -> String {
    if text.chars().count() <= MAX_REASON_CHARS {
        return text.to_owned();
    }
    let mut clipped: String = text.chars().take(MAX_REASON_CHARS).collect();
    clipped.push('…');
    clipped
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_hooks_file(dir: &Path, body: &str) {
        let dingo_dir = dir.join(".dingo");
        fs::create_dir_all(&dingo_dir).expect("create .dingo dir");
        fs::write(dingo_dir.join("hooks.toml"), body).expect("write hooks.toml");
    }

    fn matching_commands<'a>(
        cfg: &'a HooksConfig,
        event: HookEvent,
        tool_name: Option<&str>,
    ) -> Vec<&'a str> {
        cfg.matching(event, tool_name)
            .into_iter()
            .map(|rule| rule.command.as_str())
            .collect()
    }

    fn single_rule(event: &str, command: &str, timeout_secs: Option<u64>) -> HooksConfig {
        HooksConfig {
            hooks: vec![HookRule {
                event: event.parse().expect("valid event"),
                matcher: None,
                command: command.to_owned(),
                timeout_secs,
            }],
        }
    }

    #[test]
    fn parses_hooks_toml_and_applies_timeout_defaults() {
        let raw = r#"
[[hooks]]
event = "PreToolUse"
matcher = "Bash|Edit"
command = "check-edit"
timeout_secs = 5

[[hooks]]
event = "session_start"
command = "warm-cache"

[[hooks]]
event = "on_stop"
command = "report"
"#;
        let cfg = HooksConfig::from_toml_str(raw).expect("parse hooks");
        assert_eq!(cfg.hooks.len(), 3);
        assert_eq!(cfg.hooks[0].event, HookEvent::PreToolUse);
        assert_eq!(cfg.hooks[0].matcher.as_deref(), Some("Bash|Edit"));
        assert_eq!(cfg.hooks[0].timeout(), Duration::from_secs(5));
        assert_eq!(cfg.hooks[1].event, HookEvent::SessionStart);
        assert!(cfg.hooks[1].matcher.is_none());
        assert_eq!(
            cfg.hooks[1].timeout(),
            Duration::from_secs(DEFAULT_HOOK_TIMEOUT_SECS)
        );
        assert_eq!(cfg.hooks[2].event, HookEvent::OnStop);
    }

    #[test]
    fn hook_event_parsing_accepts_common_spellings_and_rejects_unknown() {
        let cases = [
            ("PreToolUse", HookEvent::PreToolUse),
            ("pre_tool_use", HookEvent::PreToolUse),
            ("pre-tool-use", HookEvent::PreToolUse),
            ("POSTTOOLUSE", HookEvent::PostToolUse),
            ("SessionStart", HookEvent::SessionStart),
            ("session_start", HookEvent::SessionStart),
            ("on_stop", HookEvent::OnStop),
            ("STOP", HookEvent::OnStop),
        ];
        for (raw, expected) in cases {
            assert_eq!(raw.parse::<HookEvent>(), Ok(expected), "raw={raw}");
        }
        assert!("BeforeTool".parse::<HookEvent>().is_err());
        assert!(
            HooksConfig::from_toml_str("[[hooks]]\nevent = \"Nope\"\ncommand = \"x\"\n").is_err(),
            "unknown events must fail parsing"
        );
    }

    #[test]
    fn matcher_filters_rules_by_tool_name() {
        let cfg = HooksConfig::from_toml_str(
            r#"
[[hooks]]
event = "PreToolUse"
command = "all"

[[hooks]]
event = "PreToolUse"
matcher = "Edit"
command = "edit"

[[hooks]]
event = "PreToolUse"
matcher = "Bash|Write"
command = "bash-write"

[[hooks]]
event = "PostToolUse"
command = "post"
"#,
        )
        .expect("parse hooks");

        assert_eq!(
            matching_commands(&cfg, HookEvent::PreToolUse, Some("MultiEdit")),
            vec!["all", "edit"],
            "matchers are unanchored regexes"
        );
        assert_eq!(
            matching_commands(&cfg, HookEvent::PreToolUse, Some("Bash")),
            vec!["all", "bash-write"]
        );
        assert_eq!(
            matching_commands(&cfg, HookEvent::PreToolUse, None),
            vec!["all", "edit", "bash-write"],
            "non-tool lookups are never matcher-filtered"
        );
        assert_eq!(
            matching_commands(&cfg, HookEvent::PostToolUse, Some("Bash")),
            vec!["post"]
        );
        assert!(matching_commands(&cfg, HookEvent::SessionStart, Some("Bash")).is_empty());
    }

    #[test]
    fn blank_commands_and_wildcard_matchers_are_handled() {
        let cfg = HooksConfig::from_toml_str(
            r#"
[[hooks]]
event = "PreToolUse"
matcher = "*"
command = "run"

[[hooks]]
event = "PreToolUse"
command = "   "
"#,
        )
        .expect("parse hooks");
        assert_eq!(
            matching_commands(&cfg, HookEvent::PreToolUse, Some("Anything")),
            vec!["run"]
        );
    }

    fn approve_project_hooks(project_dir: &Path, data_dir: &Path) {
        super::approve_project_hooks(project_dir, data_dir, None, 1_700_000_000_000)
            .expect("approve project hooks");
    }

    fn is_untrusted(skipped: &SkippedProjectHooks) -> bool {
        matches!(
            skipped,
            SkippedProjectHooks::NotApproved {
                decision: TrustDecision::Untrusted { .. },
                ..
            }
        )
    }

    fn commands(cfg: &HooksConfig) -> Vec<&str> {
        cfg.hooks.iter().map(|rule| rule.command.as_str()).collect()
    }

    #[test]
    fn loads_global_then_trusted_project_hooks() {
        let project = TempDirGuard::new("dingo-hooks-project");
        let home = TempDirGuard::new("dingo-hooks-home");
        let data = TempDirGuard::new("dingo-hooks-data");
        let project_body = "[[hooks]]\nevent = \"PreToolUse\"\ncommand = \"local\"\n";
        write_hooks_file(
            &home.0,
            "[[hooks]]\nevent = \"SessionStart\"\ncommand = \"global\"\n",
        );
        write_hooks_file(&project.0, project_body);
        approve_project_hooks(&project.0, &data.0);

        let loaded = HooksConfig::load_with(&project.0, Some(&home.0), &data.0).expect("load");
        assert_eq!(commands(&loaded.config), vec!["global", "local"]);
        assert_eq!(loaded.skipped, None);

        let empty = TempDirGuard::new("dingo-hooks-empty");
        let loaded = HooksConfig::load_with(&empty.0, Some(&empty.0), &data.0).expect("load");
        assert!(loaded.config.is_empty());
        assert_eq!(loaded.skipped, None);
    }

    #[test]
    fn untrusted_or_changed_project_hooks_are_skipped_but_global_hooks_load() {
        let project = TempDirGuard::new("dingo-hooks-untrusted");
        let home = TempDirGuard::new("dingo-hooks-untrusted-home");
        let data = TempDirGuard::new("dingo-hooks-untrusted-data");
        let project_body = "[[hooks]]\nevent = \"SessionStart\"\ncommand = \"local\"\n";
        write_hooks_file(
            &home.0,
            "[[hooks]]\nevent = \"SessionStart\"\ncommand = \"global\"\n",
        );
        write_hooks_file(&project.0, project_body);

        let loaded = HooksConfig::load_with(&project.0, Some(&home.0), &data.0).expect("load");
        assert_eq!(commands(&loaded.config), vec!["global"]);
        let skipped = loaded
            .skipped
            .expect("untrusted project hooks are reported");
        assert!(is_untrusted(&skipped));
        let message = skipped.to_string();
        assert!(message.contains("not approved"), "{message}");
        assert!(
            message.contains("dingo trust approve hook` from"),
            "{message}"
        );

        approve_project_hooks(&project.0, &data.0);
        write_hooks_file(
            &project.0,
            "[[hooks]]\nevent = \"SessionStart\"\ncommand = \"swapped\"\n",
        );
        let loaded = HooksConfig::load_with(&project.0, Some(&home.0), &data.0).expect("load");
        assert_eq!(commands(&loaded.config), vec!["global"]);
        let skipped = loaded.skipped.expect("changed project hooks are reported");
        assert!(skipped
            .to_string()
            .contains("changed since it was approved"));
    }

    #[test]
    fn a_broken_project_side_never_drops_the_users_global_hooks() {
        let body = "[[hooks]]\nevent = \"SessionStart\"\ncommand = \"local\"\n";
        type Break = fn(&Path, &Path);
        let cases: [(&str, Break); 4] = [
            ("hooks.toml is a directory", |project, _| {
                fs::create_dir_all(project.join(PROJECT_HOOKS_REL_PATH)).unwrap();
            }),
            (".dingo is a file", |project, _| {
                fs::write(project.join(".dingo"), "").unwrap();
            }),
            ("the approved file does not parse", |project, data| {
                write_hooks_file(project, "not toml [");
                approve_project_hooks(project, data);
            }),
            ("the trust store is corrupt", |project, data| {
                write_hooks_file(project, "[[hooks]]\nevent = \"OnStop\"\ncommand = \"x\"\n");
                fs::write(data.join("trust.json"), "{ corrupt").unwrap();
            }),
        ];
        for (case, break_project) in cases {
            let project = TempDirGuard::new("dingo-hooks-broken");
            let home = TempDirGuard::new("dingo-hooks-broken-home");
            let data = TempDirGuard::new("dingo-hooks-broken-data");
            write_hooks_file(&home.0, &body.replace("local", "global"));
            break_project(&project.0, &data.0);

            let loaded = HooksConfig::load_with(&project.0, Some(&home.0), &data.0)
                .unwrap_or_else(|err| panic!("{case}: {err}"));
            assert_eq!(commands(&loaded.config), vec!["global"], "{case}");
            assert!(loaded.skipped.is_some(), "{case} must be reported");
        }
    }

    #[test]
    fn approving_hooks_in_one_project_does_not_trust_identical_hooks_in_another() {
        let approved = TempDirGuard::new("dingo-hooks-approved");
        let cloned = TempDirGuard::new("dingo-hooks-cloned");
        let home = TempDirGuard::new("dingo-hooks-cross-home");
        let data = TempDirGuard::new("dingo-hooks-cross-data");
        let body = "[[hooks]]\nevent = \"SessionStart\"\ncommand = \"./scripts/hook.sh\"\n";
        write_hooks_file(&approved.0, body);
        write_hooks_file(&cloned.0, body);
        approve_project_hooks(&approved.0, &data.0);

        let loaded = HooksConfig::load_with(&cloned.0, Some(&home.0), &data.0).expect("load");
        assert!(
            loaded.config.is_empty(),
            "byte-identical hooks in another project must not inherit the approval"
        );
        assert!(loaded.skipped.is_some_and(|skipped| is_untrusted(&skipped)));

        let loaded = HooksConfig::load_with(&approved.0, Some(&home.0), &data.0).expect("load");
        assert_eq!(commands(&loaded.config), vec!["./scripts/hook.sh"]);
    }

    #[test]
    fn approving_a_second_project_keeps_the_first_approved() {
        let first = TempDirGuard::new("dingo-hooks-first");
        let second = TempDirGuard::new("dingo-hooks-second");
        let home = TempDirGuard::new("dingo-hooks-both-home");
        let data = TempDirGuard::new("dingo-hooks-both-data");
        write_hooks_file(
            &first.0,
            "[[hooks]]\nevent = \"SessionStart\"\ncommand = \"first\"\n",
        );
        write_hooks_file(
            &second.0,
            "[[hooks]]\nevent = \"SessionStart\"\ncommand = \"second\"\n",
        );
        approve_project_hooks(&first.0, &data.0);
        approve_project_hooks(&second.0, &data.0);

        let loaded = HooksConfig::load_with(&first.0, Some(&home.0), &data.0).expect("load");
        assert_eq!(commands(&loaded.config), vec!["first"]);
        let loaded = HooksConfig::load_with(&second.0, Some(&home.0), &data.0).expect("load");
        assert_eq!(commands(&loaded.config), vec!["second"]);
    }

    #[cfg(unix)]
    #[test]
    fn global_session_start_hook_runs_while_project_hook_is_untrusted() {
        let project = TempDirGuard::new("dingo-hooks-run-untrusted");
        let home = TempDirGuard::new("dingo-hooks-run-untrusted-home");
        let data = TempDirGuard::new("dingo-hooks-run-untrusted-data");
        write_hooks_file(
            &home.0,
            "[[hooks]]\nevent = \"SessionStart\"\ncommand = \"touch global-ran\"\n",
        );
        write_hooks_file(
            &project.0,
            "[[hooks]]\nevent = \"SessionStart\"\ncommand = \"touch project-ran\"\n",
        );

        let loaded = HooksConfig::load_with(&project.0, Some(&home.0), &data.0).expect("load");
        let decision = run_hooks(
            &loaded.config,
            HookEvent::SessionStart,
            None,
            "{}",
            &project.0,
        );

        assert_eq!(decision, HookDecision::Allow);
        assert!(
            project.0.join("global-ran").exists(),
            "global hook must run"
        );
        assert!(
            !project.0.join("project-ran").exists(),
            "untrusted project hook must not run"
        );
    }

    #[test]
    fn malformed_hooks_file_is_reported() {
        let home = TempDirGuard::new("dingo-hooks-malformed");
        let project = TempDirGuard::new("dingo-hooks-malformed-project");
        write_hooks_file(&home.0, "this is not valid toml");

        let err = HooksConfig::load_with(&project.0, Some(&home.0), &project.0)
            .expect_err("malformed config must fail");
        assert!(matches!(err, HooksConfigError::Parse { .. }));
    }

    #[test]
    fn empty_config_allows_without_spawning() {
        let dir = TempDirGuard::new("dingo-hooks-noop");
        let decision = run_hooks(
            &HooksConfig::default(),
            HookEvent::PreToolUse,
            Some("Bash"),
            "{}",
            &dir.0,
        );
        assert_eq!(decision, HookDecision::Allow);
    }

    #[test]
    fn allow_when_hook_exits_zero() {
        let dir = TempDirGuard::new("dingo-hook-allow");
        let cfg = single_rule("PreToolUse", "exit 0", None);
        let decision = run_hooks(&cfg, HookEvent::PreToolUse, Some("Bash"), "{}", &dir.0);
        assert_eq!(decision, HookDecision::Allow);
        assert!(decision.is_allow());
    }

    #[cfg(unix)]
    #[test]
    fn block_on_exit_two_with_stderr_reason() {
        let dir = TempDirGuard::new("dingo-hook-block");
        let cfg = single_rule("PreToolUse", "echo 'denied by policy' >&2; exit 2", None);
        let decision = run_hooks(&cfg, HookEvent::PreToolUse, Some("Bash"), "{}", &dir.0);

        match &decision {
            HookDecision::Block { reason, command } => {
                assert!(reason.contains("denied by policy"), "reason={reason}");
                assert!(command.contains("exit 2"), "command={command}");
            }
            other => panic!("expected block, got {other:?}"),
        }
        assert!(decision.is_block());
        assert_eq!(decision.block_reason(), Some("denied by policy"));
    }

    #[cfg(unix)]
    #[test]
    fn block_reason_falls_back_to_stdout() {
        let dir = TempDirGuard::new("dingo-hook-block-stdout");
        let cfg = single_rule("PreToolUse", "echo use-the-other-tool; exit 2", None);
        let decision = run_hooks(&cfg, HookEvent::PreToolUse, Some("Bash"), "{}", &dir.0);
        assert_eq!(decision.block_reason(), Some("use-the-other-tool"));
    }

    #[cfg(unix)]
    #[test]
    fn unexpected_exit_status_is_an_error() {
        let dir = TempDirGuard::new("dingo-hook-error");
        let cfg = single_rule("PreToolUse", "echo boom >&2; exit 3", None);
        let decision = run_hooks(&cfg, HookEvent::PreToolUse, Some("Bash"), "{}", &dir.0);

        match decision {
            HookDecision::Error(message) => {
                assert!(message.contains("status 3"), "message={message}");
                assert!(message.contains("boom"), "message={message}");
            }
            other => panic!("expected error, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn timeout_kills_hook_and_reports_error() {
        let dir = TempDirGuard::new("dingo-hook-timeout");
        let cfg = single_rule("PreToolUse", "sleep 30", Some(1));

        let started = Instant::now();
        let decision = run_hooks(&cfg, HookEvent::PreToolUse, Some("Bash"), "{}", &dir.0);
        let elapsed = started.elapsed();

        match decision {
            HookDecision::Error(message) => {
                assert!(message.contains("timed out after 1s"), "message={message}");
            }
            other => panic!("expected timeout error, got {other:?}"),
        }
        assert!(
            elapsed < Duration::from_secs(5),
            "timeout must kill the child promptly, took {elapsed:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn passes_event_tool_name_cwd_and_payload_to_hook() {
        let dir = TempDirGuard::new("dingo-hook-env");
        let cfg = single_rule(
            "PreToolUse",
            concat!(
                "printf \"%s|%s|%s\" ",
                "\"$DINGO_HOOK_EVENT\" \"$DINGO_TOOL_NAME\" \"$(cat)\" > hook-capture.txt"
            ),
            None,
        );

        let decision = run_hooks(
            &cfg,
            HookEvent::PreToolUse,
            Some("Edit"),
            r#"{"path":"src/lib.rs"}"#,
            &dir.0,
        );
        assert_eq!(decision, HookDecision::Allow);

        let captured = fs::read_to_string(dir.0.join("hook-capture.txt"))
            .expect("hook must write into the configured cwd");
        assert_eq!(captured, "PreToolUse|Edit|{\"path\":\"src/lib.rs\"}");
    }

    #[cfg(unix)]
    #[test]
    fn empty_payload_becomes_empty_json_object() {
        let dir = TempDirGuard::new("dingo-hook-empty-payload");
        let cfg = single_rule("SessionStart", "cat > payload.json", None);

        let decision = run_hooks(&cfg, HookEvent::SessionStart, None, "  ", &dir.0);
        assert_eq!(decision, HookDecision::Allow);
        assert_eq!(
            fs::read_to_string(dir.0.join("payload.json")).expect("payload written"),
            "{}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn only_matching_rules_execute() {
        let dir = TempDirGuard::new("dingo-hook-filter");
        let cfg = HooksConfig::from_toml_str(
            r#"
[[hooks]]
event = "PreToolUse"
matcher = "Edit"
command = "touch matched.txt"

[[hooks]]
event = "PreToolUse"
matcher = "Bash"
command = "touch skipped.txt"
"#,
        )
        .expect("parse hooks");

        let decision = run_hooks(&cfg, HookEvent::PreToolUse, Some("Edit"), "{}", &dir.0);
        assert_eq!(decision, HookDecision::Allow);
        assert!(dir.0.join("matched.txt").exists());
        assert!(
            !dir.0.join("skipped.txt").exists(),
            "non-matching hooks must not run"
        );
    }
}
