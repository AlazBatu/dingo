//! Permission modes, deny/ask rule evaluation, and approval request structures.

use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use globset::GlobBuilder;
use serde::{Deserialize, Serialize};
use serde_json::Value;

const MAX_PREVIEW_BYTES: usize = 240;
const MAX_SHELL_PARSE_DEPTH: usize = 8;

/// Interactive/autonomous permission mode governing tool execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionMode {
    #[default]
    Auto,
    Ask,
    #[serde(alias = "readonly", alias = "read_only")]
    ReadOnly,
}

impl PermissionMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Ask => "ask",
            Self::ReadOnly => "read-only",
        }
    }
}

impl fmt::Display for PermissionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for PermissionMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "ask" => Ok(Self::Ask),
            "read-only" | "readonly" | "read_only" => Ok(Self::ReadOnly),
            other => Err(format!(
                "invalid permission mode '{other}'; expected one of: auto, ask, read-only"
            )),
        }
    }
}

fn default_allow_tools() -> Vec<String> {
    [
        "read",
        "grep",
        "glob",
        "repo_map",
        "list_dir",
        "load_skill",
        "read_subagent",
        "wait_subagent",
        "list_roles",
        "list_workflows",
        "todo_read",
        "memory_search",
        "memory_get",
    ]
    .into_iter()
    .map(ToOwned::to_owned)
    .collect()
}

fn default_deny_bash() -> Vec<String> {
    ["rm -rf /", "sudo ", "mkfs", "dd if=", "> /dev/sd"]
        .into_iter()
        .map(ToOwned::to_owned)
        .collect()
}

fn default_ask_bash() -> Vec<String> {
    ["git push", "git reset --hard", "rm -rf"]
        .into_iter()
        .map(ToOwned::to_owned)
        .collect()
}

fn default_deny_paths() -> Vec<String> {
    [".env", ".env.*", "*.pem", "*.key", ".git/config"]
        .into_iter()
        .map(ToOwned::to_owned)
        .collect()
}

/// Permission rules loaded from `<project_root>/.dingo/permissions.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PermissionPolicy {
    pub mode: PermissionMode,
    #[serde(default = "default_allow_tools")]
    pub allow: Vec<String>,
    #[serde(default = "default_deny_bash")]
    pub deny_bash: Vec<String>,
    #[serde(default = "default_ask_bash")]
    pub ask_bash: Vec<String>,
    #[serde(default = "default_deny_paths")]
    pub deny_paths: Vec<String>,
    /// Optional explicit allowlist of tool names (`--tools`). When set, only listed tools may run.
    #[serde(default)]
    pub enabled_tools: Option<Vec<String>>,
    /// Explicit denylist of tool names (`--disabled-tools`). Denied in all modes.
    #[serde(default)]
    pub disabled_tools: Vec<String>,
}

impl Default for PermissionPolicy {
    fn default() -> Self {
        Self {
            mode: PermissionMode::Auto,
            allow: default_allow_tools(),
            deny_bash: default_deny_bash(),
            ask_bash: default_ask_bash(),
            deny_paths: default_deny_paths(),
            enabled_tools: None,
            disabled_tools: Vec::new(),
        }
    }
}

impl PermissionPolicy {
    /// Parses `.dingo/permissions.toml` preserving default rule lists for omitted keys.
    pub fn from_toml_str(input: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(input)
    }

    /// Returns `true` if `path` (resolved/canonicalized against `workspace_root`) matches any
    /// rule in `deny_paths`.
    pub fn is_path_denied(&self, path: &Path, workspace_root: &Path) -> bool {
        self.matching_deny_path_rule(path, workspace_root).is_some()
    }

    /// Returns the first `deny_paths` rule matching `path` within `workspace_root`, if any.
    ///
    /// Evaluates both the lexical path and the canonicalized path (or canonicalized existing
    /// ancestor + remaining components for non-existent write targets, and symlink targets for
    /// dangling symlinks) across workspace-relative and absolute forms, with case-insensitive
    /// matching for patterns such as `*.pem`, `.env`, `.env.*`, and `id_rsa`.
    pub fn matching_deny_path_rule(&self, path: &Path, workspace_root: &Path) -> Option<&str> {
        if self.deny_paths.is_empty() {
            return None;
        }

        let abs_input = if path.is_absolute() {
            path.to_path_buf()
        } else {
            workspace_root.join(path)
        };
        let cleaned_input = clean_lexical_path(&abs_input);
        let cleaned_root = clean_lexical_path(workspace_root);
        let canonical_root = canonicalize_best_effort(workspace_root);
        let canonical_path = canonicalize_best_effort(&abs_input);

        let mut candidates: Vec<(String, bool)> = Vec::with_capacity(6);

        if let Ok(rel) = cleaned_input.strip_prefix(&cleaned_root) {
            push_candidate(&mut candidates, &path_to_slash(rel), false);
        } else if !path.is_absolute() {
            push_candidate(
                &mut candidates,
                &path_to_slash(&clean_lexical_path(path)),
                false,
            );
        }
        push_candidate(&mut candidates, &path_to_slash(&cleaned_input), true);

        if let Ok(rel) = canonical_path.strip_prefix(&canonical_root) {
            push_candidate(&mut candidates, &path_to_slash(rel), false);
        }
        push_candidate(&mut candidates, &path_to_slash(&canonical_path), true);

        // If the path itself is a symlink whose target doesn't exist yet (dangling symlink),
        // also inspect the resolved link target so symlinks to non-existent `.env` / `*.pem`
        // cannot slip past deny_paths.
        if let Ok(meta) = fs::symlink_metadata(&cleaned_input) {
            if meta.file_type().is_symlink() {
                if let Ok(link_target) = fs::read_link(&cleaned_input) {
                    let target_abs = if link_target.is_absolute() {
                        link_target
                    } else {
                        cleaned_input
                            .parent()
                            .unwrap_or(workspace_root)
                            .join(link_target)
                    };
                    let target_canon = canonicalize_best_effort(&target_abs);
                    if let Ok(rel) = target_canon.strip_prefix(&canonical_root) {
                        push_candidate(&mut candidates, &path_to_slash(rel), false);
                    }
                    push_candidate(&mut candidates, &path_to_slash(&target_canon), true);
                }
            }
        }

        for pat in &self.deny_paths {
            let pat_norm = normalize_pattern(pat);
            if pat_norm.is_empty() {
                continue;
            }
            for (cand, is_abs) in &candidates {
                if matches_deny_path_candidate(&pat_norm, cand, *is_abs) {
                    return Some(pat.as_str());
                }
            }
        }

        None
    }

    /// Returns `true` if a raw path string matches any rule in `deny_paths` (without a workspace root).
    pub fn is_raw_path_denied(&self, raw_path: &str) -> bool {
        self.matching_deny_raw_path_rule(raw_path).is_some()
    }

    /// Returns the first `deny_paths` rule matching a raw path string (lexical check only).
    pub fn matching_deny_raw_path_rule(&self, raw_path: &str) -> Option<&str> {
        if self.deny_paths.is_empty() {
            return None;
        }
        let trimmed = raw_path.trim();
        if trimmed.is_empty() {
            return None;
        }
        let cleaned = clean_lexical_path(Path::new(trimmed));
        let norm = path_to_slash(&cleaned);
        let raw_norm = trimmed.replace('\\', "/");
        let raw_norm = raw_norm.strip_prefix("./").unwrap_or(&raw_norm).to_owned();
        let is_abs = Path::new(trimmed).is_absolute();

        for pat in &self.deny_paths {
            let pat_norm = normalize_pattern(pat);
            if pat_norm.is_empty() {
                continue;
            }
            if matches_deny_path_candidate(&pat_norm, &norm, is_abs)
                || matches_deny_path_candidate(&pat_norm, &raw_norm, is_abs)
            {
                return Some(pat.as_str());
            }
        }
        None
    }

    /// Returns `true` if a raw path string is denied when resolved against `workspace_root`.
    pub fn is_raw_path_denied_in_workspace(&self, raw_path: &str, workspace_root: &Path) -> bool {
        self.matching_deny_raw_path_rule_in_workspace(raw_path, workspace_root)
            .is_some()
    }

    /// Returns the first `deny_paths` rule matching `raw_path` either lexically or canonicalized
    /// against `workspace_root`.
    pub fn matching_deny_raw_path_rule_in_workspace(
        &self,
        raw_path: &str,
        workspace_root: &Path,
    ) -> Option<&str> {
        let trimmed = raw_path.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(rule) = self.matching_deny_raw_path_rule(trimmed) {
            return Some(rule);
        }
        self.matching_deny_path_rule(Path::new(trimmed), workspace_root)
    }
}

/// Interactive tool approval prompt emitted to connected clients / TUI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub request_id: String,
    pub run_id: String,
    pub tool_name: String,
    pub summary: String,
    pub input_preview: String,
}

/// Blocking callback invoked when a tool call requires explicit user approval.
pub type ApprovalCallback = Arc<dyn Fn(ApprovalRequest) -> bool + Send + Sync>;

/// Outcome of evaluating a [`PermissionPolicy`] against one tool invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionDecision {
    Allow,
    Deny(String),
    Ask(String),
}

/// Loads `<project_root>/.dingo/permissions.toml`.
///
/// If the file does not exist, returns [`PermissionPolicy::default`]. If the file exists
/// but cannot be read or parsed, logs a warning and fails safe to [`PermissionMode::Ask`].
pub fn load_permission_policy(project_root: &Path) -> PermissionPolicy {
    let path = project_root.join(".dingo").join("permissions.toml");
    if !path.exists() {
        return PermissionPolicy::default();
    }
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(err) => {
            eprintln!(
                "warning: failed to read {}: {err}; falling back to 'ask' permission mode",
                path.display()
            );
            return PermissionPolicy {
                mode: PermissionMode::Ask,
                ..PermissionPolicy::default()
            };
        }
    };
    match PermissionPolicy::from_toml_str(&raw) {
        Ok(policy) => policy,
        Err(err) => {
            eprintln!(
                "warning: failed to parse {}: {err}; falling back to 'ask' permission mode",
                path.display()
            );
            PermissionPolicy {
                mode: PermissionMode::Ask,
                ..PermissionPolicy::default()
            }
        }
    }
}

/// Evaluates whether `tool_name` with JSON `input` is allowed, denied, or requires user approval.
pub fn evaluate_permission(
    policy: &PermissionPolicy,
    tool_name: &str,
    input: &Value,
) -> PermissionDecision {
    evaluate_permission_internal(policy, None, tool_name, input)
}

/// Evaluates whether `tool_name` with JSON `input` is allowed, denied, or requires user approval,
/// canonicalizing path arguments against `workspace_root`.
pub fn evaluate_permission_in_workspace(
    policy: &PermissionPolicy,
    workspace_root: &Path,
    tool_name: &str,
    input: &Value,
) -> PermissionDecision {
    evaluate_permission_internal(policy, Some(workspace_root), tool_name, input)
}

fn evaluate_permission_internal(
    policy: &PermissionPolicy,
    workspace_root: Option<&Path>,
    tool_name: &str,
    input: &Value,
) -> PermissionDecision {
    if policy
        .disabled_tools
        .iter()
        .any(|disabled| disabled.eq_ignore_ascii_case(tool_name))
    {
        return PermissionDecision::Deny(format!(
            "tool '{tool_name}' is disabled by active tool profile"
        ));
    }
    if let Some(ref enabled) = policy.enabled_tools {
        if !enabled
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(tool_name))
        {
            return PermissionDecision::Deny(format!(
                "tool '{tool_name}' is not enabled in active tool profile"
            ));
        }
    }
    if let Some(path) = input.get("path").and_then(Value::as_str) {
        let matched = match workspace_root {
            Some(root) => policy.matching_deny_raw_path_rule_in_workspace(path, root),
            None => policy.matching_deny_raw_path_rule(path),
        };
        if let Some(pat) = matched {
            return PermissionDecision::Deny(format!(
                "path '{path}' matches deny_paths rule '{pat}'"
            ));
        }
    }

    let mut bash_unparseable = false;
    if tool_name == "bash" {
        if let Some(cmd) = input.get("command").and_then(Value::as_str) {
            let analysis = analyze_shell_command(cmd);
            bash_unparseable = analysis.has_unparseable_segment;

            if let Some(pat) = match_bash_rules(&analysis, &policy.deny_bash) {
                return PermissionDecision::Deny(format!("bash command matches deny rule '{pat}'"));
            }

            if let Some((arg, pat)) = find_denied_bash_path_arg(&analysis, policy, workspace_root) {
                return PermissionDecision::Deny(format!(
                    "bash command references path '{arg}' matching deny_paths rule '{pat}'"
                ));
            }
        }
    }

    let is_explicitly_allowed = policy.allow.iter().any(|allowed| allowed == tool_name);
    match policy.mode {
        PermissionMode::ReadOnly => {
            if is_explicitly_allowed {
                PermissionDecision::Allow
            } else {
                PermissionDecision::Deny(format!(
                    "tool '{tool_name}' is blocked in read-only permission mode"
                ))
            }
        }
        PermissionMode::Ask => {
            if is_explicitly_allowed {
                PermissionDecision::Allow
            } else {
                PermissionDecision::Ask(summarize_tool_call(tool_name, input))
            }
        }
        PermissionMode::Auto => {
            if tool_name == "bash" {
                if let Some(cmd) = input.get("command").and_then(Value::as_str) {
                    let analysis = analyze_shell_command(cmd);
                    if match_bash_rules(&analysis, &policy.ask_bash).is_some() {
                        return PermissionDecision::Ask(summarize_tool_call(tool_name, input));
                    }
                    if bash_unparseable {
                        return PermissionDecision::Ask(summarize_tool_call(tool_name, input));
                    }
                }
            }
            PermissionDecision::Allow
        }
    }
}

/// Produces a concise one-line summary for approval banners and logs.
pub fn summarize_tool_call(tool_name: &str, input: &Value) -> String {
    let detail = match tool_name {
        "bash" => input
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        "write" | "edit" | "read" | "list_dir" => input
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        "mcp_call_tool" => {
            let server = input.get("server").and_then(Value::as_str).unwrap_or("?");
            let tool = input.get("tool").and_then(Value::as_str).unwrap_or("?");
            format!("{server}.{tool}")
        }
        "spawn_subagent" => input
            .get("prompt")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        "create_role" => input
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        "learn_skill" => input
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        "create_workflow" => input
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        "run_workflow" => {
            let wf = input
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("default");
            let task = input.get("task").and_then(Value::as_str).unwrap_or("");
            format!("{wf}: {task}")
        }
        "todo_write" => {
            let count = input
                .get("items")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            format!("{count} item(s)")
        }
        "memory_save" => input
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        "memory_delete" => input
            .get("id")
            .and_then(Value::as_i64)
            .map(|id| format!("#{id}"))
            .unwrap_or_default(),
        "web_fetch" => input
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        "diagnostics" => input
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("workspace")
            .to_owned(),
        _ => input.to_string(),
    };
    let single = detail.split_whitespace().collect::<Vec<_>>().join(" ");
    let clipped = clip_utf8(&single, MAX_PREVIEW_BYTES);
    if clipped.is_empty() {
        tool_name.to_owned()
    } else {
        format!("{tool_name}: {clipped}")
    }
}

/// Returns a bounded UTF-8 JSON preview of `input` for display in approval prompts.
pub fn preview_tool_input(input: &Value) -> String {
    clip_utf8(&input.to_string(), MAX_PREVIEW_BYTES)
}

fn clip_utf8(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_owned();
    }
    let mut end = max_bytes;
    while !input.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &input[..end])
}

// ============================================================================
// Canonical deny_paths matching (R-T8)
// ============================================================================

fn clean_lexical_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() && !path.is_absolute() {
                    out.push(Component::ParentDir);
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn canonicalize_best_effort(path: &Path) -> PathBuf {
    if let Ok(real) = fs::canonicalize(path) {
        return real;
    }
    let cleaned = clean_lexical_path(path);
    if let Ok(real) = fs::canonicalize(&cleaned) {
        return real;
    }

    let mut cur = cleaned.as_path();
    let mut suffix = Vec::new();
    loop {
        if let Ok(real) = fs::canonicalize(cur) {
            let mut out = real;
            for part in suffix.into_iter().rev() {
                out.push(part);
            }
            return out;
        }
        let Some(name) = cur.file_name() else {
            break;
        };
        suffix.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            break;
        };
        if parent.as_os_str().is_empty() {
            break;
        }
        cur = parent;
    }

    cleaned
}

fn path_to_slash(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    if s.len() > 1 {
        s.trim_end_matches('/').to_owned()
    } else {
        s
    }
}

fn normalize_pattern(pattern: &str) -> String {
    let p = pattern.trim().replace('\\', "/");
    let p = p.strip_prefix("./").unwrap_or(&p);
    if p.len() > 1 {
        p.trim_end_matches('/').to_owned()
    } else {
        p.to_owned()
    }
}

fn push_candidate(out: &mut Vec<(String, bool)>, cand: &str, is_abs: bool) {
    let trimmed = cand.strip_prefix("./").unwrap_or(cand);
    if trimmed.is_empty() || trimmed == "." {
        return;
    }
    let owned = trimmed.to_owned();
    if !out
        .iter()
        .any(|(existing, abs)| existing == &owned && *abs == is_abs)
    {
        out.push((owned, is_abs));
    }
}

fn matches_deny_path_candidate(pattern: &str, candidate: &str, candidate_is_abs: bool) -> bool {
    if pattern.is_empty() || candidate.is_empty() {
        return false;
    }

    let pat_lower = pattern.to_ascii_lowercase();
    let cand_lower = candidate.to_ascii_lowercase();
    let file_name_lower = cand_lower.rsplit('/').next().unwrap_or(&cand_lower);
    let pat_is_abs = pat_lower.starts_with('/')
        || (pat_lower.len() >= 3
            && pat_lower.as_bytes()[0].is_ascii_alphabetic()
            && pat_lower.as_bytes()[1] == b':'
            && pat_lower.as_bytes()[2] == b'/');

    if pat_is_abs {
        return glob_or_wildcard_match(&pat_lower, &cand_lower, false);
    }

    if pat_lower.contains('/') {
        // Path-segment rule such as `.git/config` or `secrets/*.pem` or `certs/**`.
        if glob_or_wildcard_match(&pat_lower, &cand_lower, true) {
            return true;
        }
        let anchored = format!("**/{pat_lower}");
        if glob_or_wildcard_match(&anchored, &cand_lower, true) {
            return true;
        }
        if cand_lower
            .strip_suffix(&pat_lower)
            .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with('/'))
        {
            return true;
        }
        // Check if any prefix directory matches (e.g., rule `secrets/prod` denies `secrets/prod/a.txt`).
        let under_rule = format!("{pat_lower}/**");
        let under_anywhere = format!("**/{pat_lower}/**");
        glob_or_wildcard_match(&under_rule, &cand_lower, true)
            || glob_or_wildcard_match(&under_anywhere, &cand_lower, true)
    } else {
        // Filename / single-component rule such as `.env`, `.env.*`, `*.pem`, `*.key`, `id_rsa`.
        if glob_or_wildcard_match(&pat_lower, file_name_lower, true) {
            return true;
        }
        // For workspace-relative paths, also deny any path inside a matching directory component
        // (e.g., `.ssh` denies `.ssh/id_rsa`, `.env` denies `.env/secret`). Avoid scanning
        // ancestor directories outside the workspace root on absolute paths.
        if !candidate_is_abs {
            for comp in cand_lower.split('/') {
                if !comp.is_empty() && glob_or_wildcard_match(&pat_lower, comp, true) {
                    return true;
                }
            }
        }
        false
    }
}

fn glob_or_wildcard_match(pattern: &str, text: &str, literal_separator: bool) -> bool {
    if let Ok(glob) = GlobBuilder::new(pattern)
        .case_insensitive(true)
        .literal_separator(literal_separator)
        .build()
    {
        if glob.compile_matcher().is_match(text) {
            return true;
        }
    }
    wildcard_match(pattern, text)
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

// ============================================================================
// Shell-lexer token-based bash permission analyzer (R-T9)
// ============================================================================

#[derive(Debug, Clone)]
struct ShellAnalysis {
    commands: Vec<ParsedCommand>,
    unparseable_segments: Vec<String>,
    has_unparseable_segment: bool,
}

#[derive(Debug, Clone)]
struct ParsedCommand {
    /// Normalized executable basename (ASCII lowercase).
    cmd: String,
    /// Raw executable token (preserving leading path if any).
    raw_cmd: String,
    /// Normalized flags (short flags expanded: `-rf` -> `-r`, `-f`).
    flags: Vec<String>,
    /// Positional arguments in order (excluding flags and flag values for known option-taking flags).
    positionals: Vec<String>,
    /// All non-command tokens (including `key=value` and flag values) for path/prefix checks.
    all_args: Vec<String>,
    /// Extracted redirections `(operator, target)`.
    redirections: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
struct RawSegment {
    text: String,
    unbalanced: bool,
}

#[derive(Debug, Clone)]
enum RawPiece {
    Word(String),
    Redir(String),
}

#[derive(Debug, Clone)]
enum ParsedRule {
    Redirection {
        op: String,
        target: String,
    },
    Command {
        cmd: String,
        flags: Vec<String>,
        positionals: Vec<String>,
    },
    RawFallback(String),
}

fn analyze_shell_command(command: &str) -> ShellAnalysis {
    let mut out = ShellAnalysis {
        commands: Vec::new(),
        unparseable_segments: Vec::new(),
        has_unparseable_segment: false,
    };
    analyze_shell_recursive(command, 0, &mut out);
    out
}

fn analyze_shell_recursive(command: &str, depth: usize, out: &mut ShellAnalysis) {
    if depth > MAX_SHELL_PARSE_DEPTH {
        out.has_unparseable_segment = true;
        out.unparseable_segments.push(command.to_owned());
        return;
    }

    let (segments, embedded) = split_shell_segments(command);

    for seg in segments {
        if seg.unbalanced {
            out.has_unparseable_segment = true;
            out.unparseable_segments.push(seg.text);
            continue;
        }
        let trimmed = seg.text.trim();
        if trimmed.is_empty() {
            continue;
        }
        match parse_segment_commands(trimmed) {
            Some((cmds, nested_scripts)) => {
                out.commands.extend(cmds);
                for script in nested_scripts {
                    analyze_shell_recursive(&script, depth + 1, out);
                }
            }
            None => {
                out.has_unparseable_segment = true;
                out.unparseable_segments.push(trimmed.to_owned());
            }
        }
    }

    for sub in embedded {
        analyze_shell_recursive(&sub, depth + 1, out);
    }
}

/// Splits a shell script into compound-operator-delimited segments (`;`, `&&`, `||`, `|`, `|&`,
/// background `&`, newlines) while extracting subshells `(...)`, command substitutions `$(...)`
/// and `` `...` ``, and process substitutions `<(...)` / `>(...)`.
fn split_shell_segments(input: &str) -> (Vec<RawSegment>, Vec<String>) {
    let chars: Vec<char> = input.chars().collect();
    let len = chars.len();
    let mut i = 0usize;

    let mut segments = Vec::new();
    let mut embedded = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut current_unbalanced = false;

    while i < len {
        let ch = chars[i];

        if in_single {
            current.push(ch);
            if ch == '\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }

        if in_double {
            if escaped {
                current.push(ch);
                escaped = false;
                i += 1;
                continue;
            }
            match ch {
                '\\' => {
                    current.push(ch);
                    escaped = true;
                    i += 1;
                }
                '"' => {
                    current.push(ch);
                    in_double = false;
                    i += 1;
                }
                '$' if i + 1 < len && chars[i + 1] == '(' => {
                    let (inner, next_idx, closed) = extract_paren_group(&chars, i + 2);
                    embedded.push(inner);
                    for c in &chars[i..next_idx] {
                        current.push(*c);
                    }
                    if !closed {
                        current_unbalanced = true;
                    }
                    i = next_idx;
                }
                '`' => {
                    let (inner, next_idx, closed) = extract_backtick(&chars, i + 1);
                    embedded.push(inner);
                    for c in &chars[i..next_idx] {
                        current.push(*c);
                    }
                    if !closed {
                        current_unbalanced = true;
                    }
                    i = next_idx;
                }
                _ => {
                    current.push(ch);
                    i += 1;
                }
            }
            continue;
        }

        // Outside quotes.
        if escaped {
            current.push(ch);
            escaped = false;
            i += 1;
            continue;
        }

        match ch {
            '\\' => {
                if i + 1 < len && chars[i + 1] == '\n' {
                    // POSIX line continuation.
                    i += 2;
                } else {
                    current.push(ch);
                    escaped = true;
                    i += 1;
                }
            }
            '\'' => {
                current.push(ch);
                in_single = true;
                i += 1;
            }
            '"' => {
                current.push(ch);
                in_double = true;
                i += 1;
            }
            '#' if current.is_empty() || current.ends_with(char::is_whitespace) => {
                // Shell comment until end of line.
                while i < len && chars[i] != '\n' {
                    i += 1;
                }
            }
            '$' if i + 1 < len && chars[i + 1] == '(' => {
                let (inner, next_idx, closed) = extract_paren_group(&chars, i + 2);
                embedded.push(inner);
                for c in &chars[i..next_idx] {
                    current.push(*c);
                }
                if !closed {
                    current_unbalanced = true;
                }
                i = next_idx;
            }
            '<' | '>' if i + 1 < len && chars[i + 1] == '(' => {
                let (inner, next_idx, closed) = extract_paren_group(&chars, i + 2);
                embedded.push(inner);
                for c in &chars[i..next_idx] {
                    current.push(*c);
                }
                if !closed {
                    current_unbalanced = true;
                }
                i = next_idx;
            }
            '`' => {
                let (inner, next_idx, closed) = extract_backtick(&chars, i + 1);
                embedded.push(inner);
                for c in &chars[i..next_idx] {
                    current.push(*c);
                }
                if !closed {
                    current_unbalanced = true;
                }
                i = next_idx;
            }
            '(' if current.trim().is_empty() => {
                let (inner, next_idx, closed) = extract_paren_group(&chars, i + 1);
                embedded.push(inner);
                if !closed {
                    current_unbalanced = true;
                }
                i = next_idx;
            }
            ';' | '\n' => {
                flush_segment(&mut segments, &mut current, &mut current_unbalanced);
                i += 1;
            }
            '|' => {
                if i + 1 < len && (chars[i + 1] == '|' || chars[i + 1] == '&') {
                    i += 2;
                } else {
                    i += 1;
                }
                flush_segment(&mut segments, &mut current, &mut current_unbalanced);
            }
            '&' => {
                let prev_is_redir = current.ends_with('>') || current.ends_with('<');
                let next_is_redir = i + 1 < len && chars[i + 1] == '>';
                if i + 1 < len && chars[i + 1] == '&' {
                    i += 2;
                    flush_segment(&mut segments, &mut current, &mut current_unbalanced);
                } else if prev_is_redir || next_is_redir {
                    current.push(ch);
                    i += 1;
                } else {
                    // Background separator `&`.
                    i += 1;
                    flush_segment(&mut segments, &mut current, &mut current_unbalanced);
                }
            }
            _ => {
                current.push(ch);
                i += 1;
            }
        }
    }

    if in_single || in_double || escaped {
        current_unbalanced = true;
    }
    flush_segment(&mut segments, &mut current, &mut current_unbalanced);

    (segments, embedded)
}

fn flush_segment(segments: &mut Vec<RawSegment>, current: &mut String, unbalanced: &mut bool) {
    let text = std::mem::take(current);
    let was_unbalanced = std::mem::replace(unbalanced, false);
    if !text.trim().is_empty() || was_unbalanced {
        segments.push(RawSegment {
            text,
            unbalanced: was_unbalanced,
        });
    }
}

/// Extracts characters inside `(...)` starting at `start` (the index right after `(`).
/// Returns `(inner_text, next_index_after_closing_paren, was_closed)`.
fn extract_paren_group(chars: &[char], start: usize) -> (String, usize, bool) {
    let len = chars.len();
    let mut i = start;
    let mut depth = 1usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut inner = String::new();

    while i < len {
        let ch = chars[i];
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            inner.push(ch);
            i += 1;
            continue;
        }
        if escaped {
            inner.push(ch);
            escaped = false;
            i += 1;
            continue;
        }
        match ch {
            '\\' => {
                inner.push(ch);
                escaped = true;
            }
            '\'' if !in_double => {
                in_single = true;
                inner.push(ch);
            }
            '"' => {
                in_double = !in_double;
                inner.push(ch);
            }
            '(' if !in_double => {
                depth += 1;
                inner.push(ch);
            }
            ')' if !in_double => {
                depth -= 1;
                if depth == 0 {
                    return (inner, i + 1, true);
                }
                inner.push(ch);
            }
            _ => inner.push(ch),
        }
        i += 1;
    }

    (inner, len, false)
}

/// Extracts characters inside backticks `` `...` `` starting at `start` (right after opening `` ` ``).
fn extract_backtick(chars: &[char], start: usize) -> (String, usize, bool) {
    let len = chars.len();
    let mut i = start;
    let mut escaped = false;
    let mut inner = String::new();

    while i < len {
        let ch = chars[i];
        if escaped {
            if ch != '`' && ch != '\\' && ch != '$' {
                inner.push('\\');
            }
            inner.push(ch);
            escaped = false;
            i += 1;
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '`' => return (inner, i + 1, true),
            _ => inner.push(ch),
        }
        i += 1;
    }

    (inner, len, false)
}

type Redirection = (String, String);
type SegmentTokens = (Vec<String>, Vec<Redirection>);

/// Scans a single shell segment into unquoted redirections and raw word slices, then unquotes words
/// via `shlex::split`. Returns `None` if quoting is malformed.
fn split_segment_words_and_redirs(segment: &str) -> Option<SegmentTokens> {
    let pieces = lex_segment_pieces(segment)?;
    let mut words = Vec::new();
    let mut redirs = Vec::new();
    let mut iter = pieces.into_iter().peekable();

    while let Some(piece) = iter.next() {
        match piece {
            RawPiece::Redir(op) => {
                if let Some(RawPiece::Word(raw_target)) = iter.next() {
                    let target = unquote_single_word(&raw_target)?;
                    redirs.push((op, target));
                }
            }
            RawPiece::Word(raw_word) => {
                let mut unquoted = shlex::split(&raw_word)?;
                words.append(&mut unquoted);
            }
        }
    }

    Some((words, redirs))
}

fn unquote_single_word(raw_word: &str) -> Option<String> {
    let mut parts = shlex::split(raw_word)?;
    if parts.len() == 1 {
        Some(parts.remove(0))
    } else {
        Some(parts.join(" "))
    }
}

fn lex_segment_pieces(segment: &str) -> Option<Vec<RawPiece>> {
    let chars: Vec<char> = segment.chars().collect();
    let len = chars.len();
    let mut i = 0usize;
    let mut pieces = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;

    while i < len {
        let ch = chars[i];
        if in_single {
            cur.push(ch);
            if ch == '\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if escaped {
            cur.push(ch);
            escaped = false;
            i += 1;
            continue;
        }
        if in_double {
            match ch {
                '\\' => {
                    cur.push(ch);
                    escaped = true;
                }
                '"' => {
                    cur.push(ch);
                    in_double = false;
                }
                _ => cur.push(ch),
            }
            i += 1;
            continue;
        }

        match ch {
            '\\' => {
                cur.push(ch);
                escaped = true;
                i += 1;
            }
            '\'' => {
                cur.push(ch);
                in_single = true;
                i += 1;
            }
            '"' => {
                cur.push(ch);
                in_double = true;
                i += 1;
            }
            c if c.is_whitespace() => {
                if !cur.is_empty() {
                    pieces.push(RawPiece::Word(std::mem::take(&mut cur)));
                }
                i += 1;
            }
            '>' | '<' => {
                // Attach leading fd digit (e.g. `1>`, `2>>`, `0<`) to the redirection operator.
                let mut op = String::new();
                if !cur.is_empty() && cur.chars().all(|c| c.is_ascii_digit()) {
                    op.push_str(&std::mem::take(&mut cur));
                } else if !cur.is_empty() {
                    pieces.push(RawPiece::Word(std::mem::take(&mut cur)));
                }
                op.push(ch);
                i += 1;
                if i < len && (chars[i] == ch || chars[i] == '&' || (ch == '<' && chars[i] == '>'))
                {
                    op.push(chars[i]);
                    i += 1;
                    if op == "<<" && i < len && (chars[i] == '<' || chars[i] == '-') {
                        op.push(chars[i]);
                        i += 1;
                    }
                }
                pieces.push(RawPiece::Redir(op));
            }
            '&' if i + 1 < len && chars[i + 1] == '>' => {
                if !cur.is_empty() {
                    pieces.push(RawPiece::Word(std::mem::take(&mut cur)));
                }
                let mut op = String::from("&>");
                i += 2;
                if i < len && chars[i] == '>' {
                    op.push('>');
                    i += 1;
                }
                pieces.push(RawPiece::Redir(op));
            }
            _ => {
                cur.push(ch);
                i += 1;
            }
        }
    }

    if in_single || in_double || escaped {
        return None;
    }
    if !cur.is_empty() {
        pieces.push(RawPiece::Word(cur));
    }
    Some(pieces)
}

fn is_env_assignment(token: &str) -> bool {
    let Some((key, _)) = token.split_once('=') else {
        return false;
    };
    !key.is_empty()
        && key
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn command_basename(raw_cmd: &str) -> String {
    raw_cmd
        .rsplit('/')
        .next()
        .unwrap_or(raw_cmd)
        .to_ascii_lowercase()
}

fn parse_segment_commands(segment: &str) -> Option<(Vec<ParsedCommand>, Vec<String>)> {
    let (mut words, redirs) = split_segment_words_and_redirs(segment)?;

    // Strip trailing shell block closing braces.
    while words
        .last()
        .is_some_and(|w| w == "}" || w == "done" || w == "fi")
    {
        words.pop();
    }

    if words.is_empty() {
        if redirs.is_empty() {
            return Some((Vec::new(), Vec::new()));
        }
        return Some((
            vec![ParsedCommand {
                cmd: String::new(),
                raw_cmd: String::new(),
                flags: Vec::new(),
                positionals: Vec::new(),
                all_args: Vec::new(),
                redirections: redirs,
            }],
            Vec::new(),
        ));
    }

    let mut commands = Vec::new();
    let mut nested_scripts = Vec::new();
    let mut idx = 0usize;

    // Skip leading shell keywords and inline env assignments (`FOO=1 cmd ...`).
    while idx < words.len() {
        let w = words[idx].as_str();
        if matches!(
            w,
            "{" | "!"
                | "then"
                | "do"
                | "else"
                | "elif"
                | "time"
                | "nohup"
                | "exec"
                | "command"
                | "builtin"
        ) || is_env_assignment(w)
        {
            idx += 1;
            // Skip flags belonging to `command`/`exec`/`time` (e.g. `command -p rm ...`).
            if matches!(w, "command" | "exec" | "time") {
                while idx < words.len() && words[idx].starts_with('-') && words[idx] != "--" {
                    idx += 1;
                }
                if idx < words.len() && words[idx] == "--" {
                    idx += 1;
                }
            }
            continue;
        }
        break;
    }

    if idx >= words.len() {
        if !redirs.is_empty() {
            commands.push(ParsedCommand {
                cmd: String::new(),
                raw_cmd: String::new(),
                flags: Vec::new(),
                positionals: Vec::new(),
                all_args: Vec::new(),
                redirections: redirs,
            });
        }
        return Some((commands, nested_scripts));
    }

    build_command_chain(&words[idx..], &redirs, &mut commands, &mut nested_scripts);
    Some((commands, nested_scripts))
}

fn build_command_chain(
    tokens: &[String],
    redirs: &[(String, String)],
    out_cmds: &mut Vec<ParsedCommand>,
    out_scripts: &mut Vec<String>,
) {
    if tokens.is_empty() {
        return;
    }
    let parsed = build_parsed_command(tokens, redirs);

    // Extract inline scripts passed to `sh -c "..."`, `bash -lc "..."`, `zsh -c "..."`.
    if matches!(
        parsed.cmd.as_str(),
        "sh" | "bash" | "zsh" | "dash" | "ksh" | "ash"
    ) && parsed.flags.iter().any(|f| f == "-c")
    {
        if let Some(script) = parsed.positionals.first() {
            out_scripts.push(script.clone());
        }
    }

    let wrapper_next_idx = unwrap_prefix_command(&parsed.cmd, tokens);
    out_cmds.push(parsed);

    if let Some(next_idx) = wrapper_next_idx {
        if next_idx < tokens.len() {
            build_command_chain(&tokens[next_idx..], redirs, out_cmds, out_scripts);
        }
    }
}

fn unwrap_prefix_command(cmd: &str, tokens: &[String]) -> Option<usize> {
    let mut i = 1usize;
    match cmd {
        "env" => {
            while i < tokens.len() {
                let t = &tokens[i];
                if t == "--" {
                    i += 1;
                    break;
                }
                if t == "-u" || t == "-C" || t == "-S" {
                    i += 2;
                    continue;
                }
                if t.starts_with('-') || is_env_assignment(t) {
                    i += 1;
                    continue;
                }
                break;
            }
            (i < tokens.len()).then_some(i)
        }
        "sudo" => {
            while i < tokens.len() {
                let t = &tokens[i];
                if t == "--" {
                    i += 1;
                    break;
                }
                if matches!(
                    t.as_str(),
                    "-u" | "-g" | "-C" | "-h" | "-p" | "-r" | "-t" | "-T"
                ) {
                    i += 2;
                    continue;
                }
                if t.starts_with('-') || is_env_assignment(t) {
                    i += 1;
                    continue;
                }
                break;
            }
            (i < tokens.len()).then_some(i)
        }
        "nice" => {
            while i < tokens.len() {
                let t = &tokens[i];
                if t == "-n" {
                    i += 2;
                    continue;
                }
                if t.starts_with('-') {
                    i += 1;
                    continue;
                }
                break;
            }
            (i < tokens.len()).then_some(i)
        }
        "timeout" => {
            let mut saw_duration = false;
            while i < tokens.len() {
                let t = &tokens[i];
                if t == "--" {
                    i += 1;
                    break;
                }
                if matches!(t.as_str(), "-k" | "-s" | "--kill-after" | "--signal") {
                    i += 2;
                    continue;
                }
                if t.starts_with('-') {
                    i += 1;
                    continue;
                }
                if !saw_duration {
                    saw_duration = true;
                    i += 1;
                    continue;
                }
                break;
            }
            (i < tokens.len()).then_some(i)
        }
        _ => None,
    }
}

fn build_parsed_command(tokens: &[String], redirs: &[(String, String)]) -> ParsedCommand {
    let raw_cmd = tokens[0].clone();
    let cmd = command_basename(&raw_cmd);
    let mut flags = Vec::new();
    let mut positionals = Vec::new();
    let mut all_args = Vec::new();
    let mut end_of_flags = false;
    let mut skip_next_as_flag_value = false;

    for tok in &tokens[1..] {
        all_args.push(tok.clone());
        if skip_next_as_flag_value {
            skip_next_as_flag_value = false;
            continue;
        }
        if !end_of_flags && tok == "--" {
            end_of_flags = true;
            continue;
        }
        if !end_of_flags && tok.starts_with('-') && tok.len() > 1 {
            let expanded = expand_flag_token(&cmd, tok);
            if flag_takes_separate_value(&cmd, tok) {
                skip_next_as_flag_value = true;
            }
            flags.extend(expanded);
        } else {
            positionals.push(tok.clone());
        }
    }

    ParsedCommand {
        cmd,
        raw_cmd,
        flags,
        positionals,
        all_args,
        redirections: redirs.to_vec(),
    }
}

fn flag_takes_separate_value(cmd: &str, tok: &str) -> bool {
    match cmd {
        "git" => matches!(
            tok,
            "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" | "-m" | "-F"
        ),
        _ => false,
    }
}

fn expand_flag_token(cmd: &str, tok: &str) -> Vec<String> {
    if tok.starts_with("--") {
        let lower = tok.to_ascii_lowercase();
        let name = lower.split('=').next().unwrap_or(&lower);
        let mut out = vec![name.to_owned()];
        if cmd == "rm" {
            if name == "--recursive" {
                out.push("-r".to_owned());
            } else if name == "--force" {
                out.push("-f".to_owned());
            }
        }
        return out;
    }

    // Combined short flags like `-rf` -> `["-r", "-f"]`.
    let rest = &tok[1..];
    if rest.len() > 1 && rest.chars().all(|c| c.is_ascii_alphanumeric()) {
        let mut out = Vec::with_capacity(rest.len());
        for ch in rest.chars() {
            let normalized = if cmd == "rm" && ch == 'R' { 'r' } else { ch };
            out.push(format!("-{normalized}"));
        }
        return out;
    }

    if cmd == "rm" && tok == "-R" {
        return vec!["-r".to_owned()];
    }
    vec![tok.to_owned()]
}

fn parse_bash_rule(rule: &str) -> Option<ParsedRule> {
    let trimmed = rule.trim();
    if trimmed.is_empty() {
        return None;
    }

    if trimmed.starts_with('>') || trimmed.starts_with("1>") || trimmed.starts_with("&>") {
        if let Some((_, redirs)) = split_segment_words_and_redirs(trimmed) {
            if let Some((op, target)) = redirs.into_iter().next() {
                return Some(ParsedRule::Redirection { op, target });
            }
        }
        return Some(ParsedRule::RawFallback(trimmed.to_owned()));
    }

    let Some(tokens) = shlex::split(trimmed) else {
        return Some(ParsedRule::RawFallback(trimmed.to_owned()));
    };
    if tokens.is_empty() {
        return None;
    }

    let cmd = command_basename(&tokens[0]);
    let mut flags = Vec::new();
    let mut positionals = Vec::new();
    let mut end_of_flags = false;

    for tok in &tokens[1..] {
        if !end_of_flags && tok == "--" {
            end_of_flags = true;
            continue;
        }
        if !end_of_flags && tok.starts_with('-') && tok.len() > 1 {
            flags.extend(expand_flag_token(&cmd, tok));
        } else {
            positionals.push(tok.clone());
        }
    }

    Some(ParsedRule::Command {
        cmd,
        flags,
        positionals,
    })
}

fn match_bash_rules<'a>(analysis: &ShellAnalysis, rules: &'a [String]) -> Option<&'a str> {
    for rule_str in rules {
        let Some(parsed_rule) = parse_bash_rule(rule_str) else {
            continue;
        };
        for cmd in &analysis.commands {
            if command_matches_rule(cmd, &parsed_rule) {
                return Some(rule_str.as_str());
            }
        }
        for raw_seg in &analysis.unparseable_segments {
            if raw_segment_matches_rule_fallback(raw_seg, &parsed_rule, rule_str) {
                return Some(rule_str.as_str());
            }
        }
    }
    None
}

fn command_matches_rule(seg: &ParsedCommand, rule: &ParsedRule) -> bool {
    match rule {
        ParsedRule::Redirection { op, target } => {
            seg.redirections.iter().any(|(seg_op, seg_tgt)| {
                redirection_op_compatible(op, seg_op) && redirection_target_matches(target, seg_tgt)
            })
        }
        ParsedRule::Command {
            cmd,
            flags,
            positionals,
        } => {
            if !command_name_matches(&seg.cmd, &seg.raw_cmd, cmd) {
                return false;
            }
            for req_flag in flags {
                if !seg.flags.iter().any(|f| f == req_flag) {
                    return false;
                }
            }
            positionals_match(seg, positionals)
        }
        ParsedRule::RawFallback(raw_rule) => {
            let mut joined = seg.raw_cmd.clone();
            for a in &seg.all_args {
                joined.push(' ');
                joined.push_str(a);
            }
            joined
                .to_ascii_lowercase()
                .contains(&raw_rule.to_ascii_lowercase())
        }
    }
}

fn command_name_matches(seg_cmd: &str, seg_raw_cmd: &str, rule_cmd: &str) -> bool {
    if rule_cmd.is_empty() {
        return false;
    }
    if rule_cmd.contains('/') {
        return seg_raw_cmd.eq_ignore_ascii_case(rule_cmd);
    }
    seg_cmd == rule_cmd || (rule_cmd == "mkfs" && seg_cmd.starts_with("mkfs."))
}

fn redirection_op_compatible(rule_op: &str, seg_op: &str) -> bool {
    let rule_is_write = rule_op.contains('>');
    let seg_is_write = seg_op.contains('>');
    if rule_is_write && seg_is_write {
        return true;
    }
    rule_op == seg_op
}

fn redirection_target_matches(rule_target: &str, seg_target: &str) -> bool {
    let r = rule_target.trim();
    let s = seg_target.trim();
    if r.is_empty() || s.is_empty() {
        return false;
    }
    if s == r {
        return true;
    }
    // Device-prefix rules like `> /dev/sd` match `/dev/sda`, `/dev/sdb1`, etc.
    if r.starts_with("/dev/") && s.starts_with(r) {
        return true;
    }
    if (r.contains('*') || r.contains('?')) && wildcard_match(r, s) {
        return true;
    }
    false
}

fn positionals_match(seg: &ParsedCommand, rule_positionals: &[String]) -> bool {
    let mut non_path_idx = 0usize;

    for r_pos in rule_positionals {
        if r_pos.ends_with('=') {
            // Prefix key=value match such as `dd if=`.
            let prefix_lower = r_pos.to_ascii_lowercase();
            let found = seg
                .all_args
                .iter()
                .any(|a| a.to_ascii_lowercase().starts_with(&prefix_lower));
            if !found {
                return false;
            }
        } else if is_root_path_arg(r_pos) {
            // Structural root-path match: matches `/`, `//`, `/.`, `/*`, `/tmp/..`,
            // while NEVER falsely matching `/tmp/x` or `./target`.
            if !seg.positionals.iter().any(|p| is_root_path_arg(p)) {
                return false;
            }
        } else if is_path_like_arg(r_pos) {
            let norm_rule = normalize_arg_path(r_pos);
            if !seg
                .positionals
                .iter()
                .any(|p| normalize_arg_path(p) == norm_rule)
            {
                return false;
            }
        } else {
            // Subcommand / keyword positional argument (e.g. `push` in `git push`,
            // `reset` in `git reset --hard`): match in order starting at `non_path_idx`.
            if non_path_idx == 0 {
                // First keyword must match the first positional (subcommand).
                let Some(first) = seg.positionals.first() else {
                    return false;
                };
                if first != r_pos {
                    return false;
                }
                non_path_idx = 1;
            } else {
                let mut found = None;
                for (i, p) in seg.positionals.iter().enumerate().skip(non_path_idx) {
                    if p == r_pos {
                        found = Some(i + 1);
                        break;
                    }
                }
                match found {
                    Some(next) => non_path_idx = next,
                    None => return false,
                }
            }
        }
    }

    true
}

fn is_path_like_arg(arg: &str) -> bool {
    arg.starts_with('/') || arg.starts_with("./") || arg.starts_with("../") || arg.starts_with("~/")
}

fn normalize_arg_path(arg: &str) -> String {
    let cleaned = clean_lexical_path(Path::new(arg));
    let s = path_to_slash(&cleaned);
    if s.is_empty() && arg.starts_with('/') {
        "/".to_owned()
    } else {
        s
    }
}

/// Returns `true` when `arg` lexically targets filesystem root (`/`, `//`, `/.`, `/*`, `/tmp/..`).
fn is_root_path_arg(arg: &str) -> bool {
    let trimmed = arg.trim();
    if !trimmed.starts_with('/') {
        return false;
    }
    if trimmed == "/" || trimmed == "/*" {
        return true;
    }
    let without_glob = trimmed.strip_suffix("/*").unwrap_or(trimmed);
    let cleaned = clean_lexical_path(Path::new(without_glob));
    let s = path_to_slash(&cleaned);
    s == "/"
}

/// Conservative fallback matcher when `shlex::split` fails due to malformed/unclosed quoting.
fn raw_segment_matches_rule_fallback(
    raw_segment: &str,
    parsed_rule: &ParsedRule,
    raw_rule: &str,
) -> bool {
    // Strip quote characters and whitespace-tokenize so structural rules (including expanded flags
    // and root-path checks) still trigger on malformed commands like `rm -r -f / "unclosed`.
    let stripped: String = raw_segment
        .chars()
        .filter(|&c| c != '\'' && c != '"')
        .collect();

    if let Some((cmds, _)) = parse_segment_commands(&stripped) {
        if cmds.iter().any(|c| command_matches_rule(c, parsed_rule)) {
            return true;
        }
    }

    // Fallback to raw substring check only for rules that couldn't be parsed structurally
    // or redirection rules in broken syntax.
    match parsed_rule {
        ParsedRule::RawFallback(_) | ParsedRule::Redirection { .. } => {
            let norm_seg = raw_segment
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_ascii_lowercase();
            let norm_rule = raw_rule
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_ascii_lowercase();
            !norm_rule.is_empty() && norm_seg.contains(&norm_rule)
        }
        ParsedRule::Command { .. } => false,
    }
}

/// Inspects file-path arguments and redirection targets of parsed bash commands against `deny_paths`.
fn find_denied_bash_path_arg<'a>(
    analysis: &ShellAnalysis,
    policy: &'a PermissionPolicy,
    workspace_root: Option<&Path>,
) -> Option<(String, &'a str)> {
    if policy.deny_paths.is_empty() {
        return None;
    }

    let check_candidate = |candidate: &str| -> Option<&'a str> {
        let trimmed = candidate.trim();
        if trimmed.is_empty() || trimmed == "-" || trimmed == "--" {
            return None;
        }
        // Ignore pure short/long flags (except `--opt=VALUE`, handled below).
        if trimmed.starts_with('-') {
            return None;
        }
        match workspace_root {
            Some(root) => policy.matching_deny_raw_path_rule_in_workspace(trimmed, root),
            None => policy.matching_deny_raw_path_rule(trimmed),
        }
    };

    for cmd in &analysis.commands {
        for arg in &cmd.all_args {
            if let Some((_, val)) = arg.split_once('=') {
                if let Some(pat) = check_candidate(val) {
                    return Some((val.to_owned(), pat));
                }
            }
            if let Some(pat) = check_candidate(arg) {
                return Some((arg.clone(), pat));
            }
        }
        for (op, target) in &cmd.redirections {
            // Skip file-descriptor duplications like `2>&1`.
            if op.ends_with('&') && target.chars().all(|c| c.is_ascii_digit() || c == '-') {
                continue;
            }
            if let Some(pat) = check_candidate(target) {
                return Some((target.clone(), pat));
            }
        }
    }

    for raw_seg in &analysis.unparseable_segments {
        let stripped: String = raw_seg.chars().filter(|&c| c != '\'' && c != '"').collect();
        for tok in stripped.split_whitespace().skip(1) {
            if let Some((_, val)) = tok.split_once('=') {
                if let Some(pat) = check_candidate(val) {
                    return Some((val.to_owned(), pat));
                }
            }
            if let Some(pat) = check_candidate(tok) {
                return Some((tok.to_owned(), pat));
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn mode_parses_and_toml_preserves_safe_defaults() {
        assert_eq!("auto".parse::<PermissionMode>(), Ok(PermissionMode::Auto));
        assert_eq!("ask".parse::<PermissionMode>(), Ok(PermissionMode::Ask));
        assert_eq!(
            "read-only".parse::<PermissionMode>(),
            Ok(PermissionMode::ReadOnly)
        );
        assert_eq!(
            "readonly".parse::<PermissionMode>(),
            Ok(PermissionMode::ReadOnly)
        );

        let policy = PermissionPolicy::from_toml_str(r#"mode = "ask""#).expect("parse partial");
        assert_eq!(policy.mode, PermissionMode::Ask);
        assert!(policy.deny_paths.iter().any(|p| p == ".env"));
        assert!(policy.deny_bash.iter().any(|p| p == "sudo "));
        assert!(policy.allow.iter().any(|t| t == "read"));
        assert!(policy.allow.iter().any(|t| t == "list_dir"));
    }

    #[test]
    fn evaluates_deny_ask_and_readonly_rules() {
        let auto_policy = PermissionPolicy::default();
        assert!(matches!(
            evaluate_permission(&auto_policy, "read", &json!({ "path": ".env.local" })),
            PermissionDecision::Deny(_)
        ));
        assert!(matches!(
            evaluate_permission(&auto_policy, "read", &json!({ "path": "creds/server.key" })),
            PermissionDecision::Deny(_)
        ));
        assert!(matches!(
            evaluate_permission(
                &auto_policy,
                "bash",
                &json!({ "command": "sudo rm -rf /tmp/x" })
            ),
            PermissionDecision::Deny(_)
        ));
        assert!(matches!(
            evaluate_permission(
                &auto_policy,
                "bash",
                &json!({ "command": "git push origin main" })
            ),
            PermissionDecision::Ask(_)
        ));
        assert_eq!(
            evaluate_permission(&auto_policy, "write", &json!({ "path": "src/lib.rs" })),
            PermissionDecision::Allow
        );

        let ask_policy = PermissionPolicy {
            mode: PermissionMode::Ask,
            ..PermissionPolicy::default()
        };
        assert_eq!(
            evaluate_permission(&ask_policy, "read", &json!({ "path": "src/lib.rs" })),
            PermissionDecision::Allow
        );
        assert!(matches!(
            evaluate_permission(&ask_policy, "write", &json!({ "path": "src/lib.rs" })),
            PermissionDecision::Ask(_)
        ));
        assert!(matches!(
            evaluate_permission(
                &ask_policy,
                "mcp_call_tool",
                &json!({ "server": "fs", "tool": "write" })
            ),
            PermissionDecision::Ask(_)
        ));

        let ro_policy = PermissionPolicy {
            mode: PermissionMode::ReadOnly,
            ..PermissionPolicy::default()
        };
        assert_eq!(
            evaluate_permission(&ro_policy, "glob", &json!({ "pattern": "*.rs" })),
            PermissionDecision::Allow
        );
        assert_eq!(
            evaluate_permission(&ro_policy, "list_dir", &json!({ "path": "src" })),
            PermissionDecision::Allow
        );
        assert!(matches!(
            evaluate_permission(&ro_policy, "bash", &json!({ "command": "ls" })),
            PermissionDecision::Deny(_)
        ));
        for side_effect_tool in ["diagnostics", "mcp_list_tools", "web_fetch"] {
            assert!(
                matches!(
                    evaluate_permission(&ro_policy, side_effect_tool, &json!({})),
                    PermissionDecision::Deny(_)
                ),
                "{side_effect_tool} must be denied in read-only mode"
            );
        }
    }

    #[test]
    fn shell_lexer_blocks_flag_reordering_compound_and_subshell_variants_without_false_positives() {
        let policy_no_ask = PermissionPolicy {
            ask_bash: Vec::new(),
            ..PermissionPolicy::default()
        };

        // Variants of `rm -rf /` must all be DENIED.
        for dangerous in [
            "rm -rf /",
            "rm -r -f /",
            "rm -f -r /",
            "rm -fr /",
            "rm -rfv /",
            "rm --recursive --force /",
            "rm -rf -- /",
            "rm -rf //",
            "rm -rf /*",
            "rm -rf /tmp/..",
            "echo ok && rm -rf /",
            "echo ok && rm -fr /",
            "echo ok; rm -r -f /",
            "false || rm -fr /",
            "echo hi | rm -rf /",
            "echo $(rm -rf /)",
            "echo \"$(rm -fr /)\"",
            "echo `rm -r -f /`",
            "(cd /tmp && rm -rf /)",
            "FOO=1 /bin/rm -fr /",
            "env FOO=1 rm -r -f /",
            "sh -c 'rm -fr /'",
            "rm -r -f / \"unclosed",
        ] {
            assert!(
                matches!(
                    evaluate_permission(&policy_no_ask, "bash", &json!({ "command": dangerous })),
                    PermissionDecision::Deny(_)
                ),
                "expected DENY for: {dangerous}"
            );
        }

        // Non-root `rm -rf` targets must NOT be falsely denied by `rm -rf /`.
        for safe in [
            "rm -rf /tmp/x",
            "rm -rf ./target",
            "rm -fr target/debug",
            "echo \"rm -rf /\"",
            "echo 'sudo rm -rf /'",
            "echo ok # rm -rf /",
        ] {
            assert_eq!(
                evaluate_permission(&policy_no_ask, "bash", &json!({ "command": safe })),
                PermissionDecision::Allow,
                "expected ALLOW (not falsely denied) for: {safe}"
            );
        }

        // With default policy (`ask_bash` contains `rm -rf`), `rm -rf /tmp/x` asks rather than denies.
        let default_policy = PermissionPolicy::default();
        assert!(matches!(
            evaluate_permission(
                &default_policy,
                "bash",
                &json!({ "command": "rm -rf /tmp/x" })
            ),
            PermissionDecision::Ask(_)
        ));
        assert!(matches!(
            evaluate_permission(
                &default_policy,
                "bash",
                &json!({ "command": "rm -rf ./target" })
            ),
            PermissionDecision::Ask(_)
        ));
    }

    #[test]
    fn shell_lexer_handles_redirections_dd_mkfs_and_malformed_quoting() {
        let policy = PermissionPolicy::default();

        for denied in [
            "echo x > /dev/sda",
            "echo x >/dev/sdb1",
            "cat img >> /dev/sda",
            "dd if=/dev/zero of=/tmp/out",
            "mkfs.ext4 /dev/loop0",
            "echo hi && sudo id",
            "cat .env",
            "head creds/server.pem",
            "cat < .env.local",
        ] {
            assert!(
                matches!(
                    evaluate_permission(&policy, "bash", &json!({ "command": denied })),
                    PermissionDecision::Deny(_)
                ),
                "expected DENY for: {denied}"
            );
        }

        // Quoted redirection or harmless commands are allowed.
        for allowed in [
            "echo '> /dev/sda'",
            "echo hi > /dev/null",
            "git commit -m push",
            "git status",
        ] {
            assert_eq!(
                evaluate_permission(&policy, "bash", &json!({ "command": allowed })),
                PermissionDecision::Allow,
                "expected ALLOW for: {allowed}"
            );
        }

        // Unparseable quoting without a deny match fails safe to Ask in Auto mode.
        assert!(matches!(
            evaluate_permission(&policy, "bash", &json!({ "command": "echo \"unclosed" })),
            PermissionDecision::Ask(_)
        ));
    }

    #[test]
    fn canonical_deny_paths_blocks_case_variants_and_symlinks() {
        let dir = std::env::temp_dir().join(format!(
            "dingo-perm-canon-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(dir.join("certs")).unwrap();
        let pem = dir.join("certs/server.pem");
        fs::write(&pem, "SECRET_KEY").unwrap();

        let policy = PermissionPolicy::default();

        // Direct, relative, absolute, and case-variant checks.
        assert!(policy.is_path_denied(Path::new("certs/server.pem"), &dir));
        assert!(policy.is_path_denied(&pem, &dir));
        assert!(policy.is_path_denied(Path::new("certs/SERVER.PEM"), &dir));
        assert!(policy.is_path_denied(Path::new(".ENV"), &dir));
        assert!(policy.is_path_denied(Path::new("sub/.Env.Local"), &dir));
        assert!(policy.is_path_denied(Path::new(".git/CONFIG"), &dir));
        // Non-existent write target under existing directory.
        assert!(policy.is_path_denied(Path::new("certs/new_key.PEM"), &dir));
        assert!(!policy.is_path_denied(Path::new("src/main.rs"), &dir));

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let link = dir.join("harmless.txt");
            symlink(&pem, &link).unwrap();
            assert!(
                policy.is_path_denied(Path::new("harmless.txt"), &dir),
                "symlink to .pem must be denied via canonicalization"
            );
            assert!(matches!(
                evaluate_permission_in_workspace(
                    &policy,
                    &dir,
                    "read",
                    &json!({ "path": "harmless.txt" })
                ),
                PermissionDecision::Deny(_)
            ));
            assert!(matches!(
                evaluate_permission_in_workspace(
                    &policy,
                    &dir,
                    "bash",
                    &json!({ "command": "cat harmless.txt" })
                ),
                PermissionDecision::Deny(_)
            ));
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_permission_policy_fails_safe_on_malformed_toml_and_accepts_readonly_alias() {
        let parsed =
            PermissionPolicy::from_toml_str(r#"mode = "readonly""#).expect("readonly alias");
        assert_eq!(parsed.mode, PermissionMode::ReadOnly);

        let dir = std::env::temp_dir().join(format!(
            "dingo-perm-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let dingo_dir = dir.join(".dingo");
        fs::create_dir_all(&dingo_dir).unwrap();
        fs::write(
            dingo_dir.join("permissions.toml"),
            "mode = \"not_a_mode\"\n",
        )
        .unwrap();

        let loaded = load_permission_policy(&dir);
        assert_eq!(loaded.mode, PermissionMode::Ask);

        let _ = fs::remove_dir_all(&dir);
    }
}
