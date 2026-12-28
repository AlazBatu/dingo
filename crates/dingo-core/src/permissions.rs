//! Permission modes, deny/ask rule evaluation, and approval request structures.

use std::collections::VecDeque;
use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use globset::GlobBuilder;

use crate::actor::{ActorContext, Capability};
use crate::web_fetch::{metadata_reason, reach_of_call, Reach};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const MAX_PREVIEW_BYTES: usize = 240;
/// Longest tool input an approval shows. The person decides on what is on screen, so only an
/// input nobody would read to the end is cut.
const MAX_INPUT_BYTES: usize = 64 * 1024;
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

    /// The more restrictive of the two modes: `auto` < `ask` < `read-only`. Raising a policy's
    /// mode never loosens a decision; see [`PermissionPolicy::allow_skips_prompts`].
    pub fn stricter(self, other: Self) -> Self {
        const fn rank(mode: PermissionMode) -> u8 {
            match mode {
                PermissionMode::Auto => 0,
                PermissionMode::Ask => 1,
                PermissionMode::ReadOnly => 2,
            }
        }
        if rank(other) > rank(self) {
            other
        } else {
            self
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

/// Severity of a tool invocation's observable side effects, used by the autonomous
/// (`Auto`) permission mode to decide allow-vs-ask. Ordering is monotonic:
/// `Read < LocalWrite < DestructiveLocal < ExternalWrite < Admin`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum EffectClass {
    Read,
    LocalWrite,
    DestructiveLocal,
    ExternalWrite,
    Admin,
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
        "read_board",
        "ask_user",
        "note_assumption",
        "read_decisions",
        "list_bots",
        "list_runs",
        "read_run_logs",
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

/// Permission rules, resolved by [`load_permission_policy`] from the built-in defaults, the
/// user's `$HOME/.dingo/permissions.toml`, and the project's `.dingo/permissions.toml`.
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
    /// What `allow` means in `ask` mode. `true` only when files the user wrote or approved
    /// list the tools for `ask` mode: those tools then run without a prompt, whatever they do.
    ///
    /// Otherwise something else raised the mode (an unapproved repo file, a broken one, a bot,
    /// or a live switch), and a listed tool still gets the `auto` checks, so `git push` asks
    /// although `allow` names `bash`. `ask` is then never looser than `auto`.
    #[serde(skip)]
    pub allow_skips_prompts: bool,
    /// The user gave this agent full access: what would ask runs. What is denied stays denied.
    #[serde(skip)]
    pub never_asks: bool,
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
            allow_skips_prompts: false,
            never_asks: false,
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
    /// Raw tool input as a JSON string, retained server-side to re-validate an approval
    /// against the current permission policy. Never serialized to clients.
    #[serde(skip)]
    pub input_json: String,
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

/// Permissions file, relative to the project root. `$HOME/.dingo/permissions.toml` is the
/// user's own policy.
pub const PROJECT_PERMISSIONS_REL_PATH: &str = ".dingo/permissions.toml";

/// The keys a `permissions.toml` sets; omitted keys stay `None`.
#[derive(Debug, Clone, Default, Deserialize)]
struct PolicyLayer {
    mode: Option<PermissionMode>,
    allow: Option<Vec<String>>,
    deny_bash: Option<Vec<String>>,
    ask_bash: Option<Vec<String>>,
    deny_paths: Option<Vec<String>>,
    enabled_tools: Option<Vec<String>>,
    disabled_tools: Option<Vec<String>>,
}

impl PolicyLayer {
    /// Applies a file the user wrote or approved: each key it sets replaces the current value.
    fn apply(&self, policy: &mut PermissionPolicy) {
        let replace = |field: &mut Vec<String>, layer: &Option<Vec<String>>| {
            if let Some(values) = layer {
                field.clone_from(values);
            }
        };
        policy.mode = self.mode.unwrap_or(policy.mode);
        replace(&mut policy.allow, &self.allow);
        // A list written for `auto`, where it has no effect, says nothing about `ask`.
        policy.allow_skips_prompts = policy.mode == PermissionMode::Ask
            && (self.allow.is_some() || policy.allow_skips_prompts);
        replace(&mut policy.deny_bash, &self.deny_bash);
        replace(&mut policy.ask_bash, &self.ask_bash);
        replace(&mut policy.deny_paths, &self.deny_paths);
        replace(&mut policy.disabled_tools, &self.disabled_tools);
        if self.enabled_tools.is_some() {
            policy.enabled_tools.clone_from(&self.enabled_tools);
        }
    }

    /// Applies a repo file the user has not approved. It can only tighten:
    /// - `mode` moves toward read-only (`auto` < `ask` < `read-only`), never back.
    /// - `allow` and `enabled_tools` can only drop tools from the user's lists.
    /// - `deny_bash`, `ask_bash`, `deny_paths`, and `disabled_tools` add to the user's rules.
    fn tighten(&self, policy: &mut PermissionPolicy) {
        fn union(field: &mut Vec<String>, layer: &Option<Vec<String>>) {
            for value in layer.iter().flatten() {
                if !field.contains(value) {
                    field.push(value.clone());
                }
            }
        }
        policy.mode = policy.mode.stricter(self.mode.unwrap_or(policy.mode));
        if let Some(allow) = &self.allow {
            policy.allow.retain(|tool| allow.contains(tool));
        }
        if let Some(enabled) = &self.enabled_tools {
            let listed = |tool: &String| enabled.iter().any(|e| e.eq_ignore_ascii_case(tool));
            match &mut policy.enabled_tools {
                Some(current) => current.retain(listed),
                None => policy.enabled_tools = Some(enabled.clone()),
            }
        }
        union(&mut policy.deny_bash, &self.deny_bash);
        union(&mut policy.ask_bash, &self.ask_bash);
        union(&mut policy.deny_paths, &self.deny_paths);
        union(&mut policy.disabled_tools, &self.disabled_tools);
    }
}

/// Parses the bytes of a `permissions.toml`.
fn parse_policy_layer(raw: &[u8]) -> Result<PolicyLayer, String> {
    let text = std::str::from_utf8(raw).map_err(|err| err.to_string())?;
    toml::from_str(text).map_err(|err| crate::parse_error::toml(text, &err))
}

/// Checks that the user's own permissions file can be used, and that each bash rule can
/// match; see [`crate::config::check_user_settings`].
pub(crate) fn check_user_permissions(raw: &[u8]) -> Result<(), String> {
    let layer = parse_policy_layer(raw)?;
    for (key, rules) in [("deny_bash", layer.deny_bash), ("ask_bash", layer.ask_bash)] {
        if let Some(rule) = rules
            .iter()
            .flatten()
            .find(|r| parse_bash_rule(r).is_none())
        {
            return Err(format!(
                "the {key} rule {rule:?} names no command, so it would never match"
            ));
        }
    }
    Ok(())
}

/// Why a project's `permissions.toml` does not apply in full.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoPermissionsIssue {
    /// The user has not approved it and it would loosen their policy.
    Loosens,
    /// It cannot be read or parsed.
    Unusable(String),
}

/// Loads the permission policy for `project_root`; see [`load_permission_policy_with`].
pub fn load_permission_policy(project_root: &Path, data_dir: &Path) -> PermissionPolicy {
    let home = crate::config::user_home_dir();
    load_permission_policy_with(project_root, home.as_deref(), data_dir)
}

/// Loads the policy a run of `role_name` starts with: the project's policy with the role's
/// `permission:` profile applied. Use this for every turn, so a follow-up or a delegated run
/// has the same limits as the first one.
pub fn load_role_permission_policy(
    project_root: &Path,
    data_dir: &Path,
    role_name: &str,
) -> PermissionPolicy {
    let mut policy = load_permission_policy(project_root, data_dir);
    policy.mode = crate::config::role_permission_mode(project_root, role_name, policy.mode);
    policy
}

/// Resolves the permission policy in layers: the built-in defaults, then the user's
/// `<home>/.dingo/permissions.toml`, then `<project_root>/.dingo/permissions.toml`.
///
/// The repo file can only tighten the user's policy (see `PolicyLayer::tighten`) until the
/// user approves its exact bytes with `dingo trust approve permissions`; after that, every
/// key it sets replaces the user's value. A broken repo file raises the mode to at least
/// `ask`. A broken user file yields `read-only`, which no repo file loosens, and
/// [`crate::config::check_user_settings`] keeps runs from starting at all.
pub fn load_permission_policy_with(
    project_root: &Path,
    home_dir: Option<&Path>,
    data_dir: &Path,
) -> PermissionPolicy {
    resolve_permission_policy(project_root, home_dir, data_dir).0
}

/// [`load_permission_policy_with`], plus what it left out of the repo file.
pub(crate) fn resolve_permission_policy(
    project_root: &Path,
    home_dir: Option<&Path>,
    data_dir: &Path,
) -> (PermissionPolicy, Option<RepoPermissionsIssue>) {
    let mut policy = PermissionPolicy::default();
    let repo_path = project_root.join(PROJECT_PERMISSIONS_REL_PATH);
    let user_path = home_dir.map(|home| home.join(PROJECT_PERMISSIONS_REL_PATH));
    let repo_is_user_file = user_path
        .as_deref()
        .is_some_and(|path| crate::config::same_file(path, &repo_path));
    let mut user_file_works = true;
    if let Some(path) = user_path {
        let layer = crate::config::read_user_file(&path)
            .and_then(|raw| parse_policy_layer(&raw.unwrap_or_default()));
        match layer {
            Ok(layer) => layer.apply(&mut policy),
            Err(_) => {
                user_file_works = false;
                policy.mode = PermissionMode::ReadOnly;
            }
        }
    }
    if repo_is_user_file {
        return (policy, None);
    }

    let raw = match crate::sandbox::read_file(&repo_path) {
        Ok(raw) => Ok(raw),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return (policy, None),
        Err(err) => Err(err.to_string()),
    };
    let (raw, layer) = match raw.and_then(|raw| parse_policy_layer(&raw).map(|layer| (raw, layer)))
    {
        Ok(found) => found,
        Err(err) => {
            policy.mode = policy.mode.stricter(PermissionMode::Ask);
            return (policy, Some(RepoPermissionsIssue::Unusable(err)));
        }
    };
    // The user approved the file on top of their own rules, not instead of them.
    if user_file_works
        && crate::trust::is_project_file_trusted(
            data_dir,
            crate::trust::TrustKind::Permissions,
            project_root,
            &raw,
        )
    {
        layer.apply(&mut policy);
        return (policy, None);
    }
    let mut loosened = policy.clone();
    layer.apply(&mut loosened);
    layer.tighten(&mut policy);
    let issue = (!same_rules(&loosened, &policy)).then_some(RepoPermissionsIssue::Loosens);
    (policy, issue)
}

/// Whether two policies decide alike: the same mode and the same rules, ignoring list order.
fn same_rules(a: &PermissionPolicy, b: &PermissionPolicy) -> bool {
    use std::collections::BTreeSet;
    let set = |list: &[String]| list.iter().cloned().collect::<BTreeSet<_>>();
    let skips_prompts = |p: &PermissionPolicy| p.allow_skips_prompts && !p.allow.is_empty();
    a.mode == b.mode
        && skips_prompts(a) == skips_prompts(b)
        && set(&a.allow) == set(&b.allow)
        && set(&a.deny_bash) == set(&b.deny_bash)
        && set(&a.ask_bash) == set(&b.ask_bash)
        && set(&a.deny_paths) == set(&b.deny_paths)
        && set(&a.disabled_tools) == set(&b.disabled_tools)
        && a.enabled_tools.as_deref().map(set) == b.enabled_tools.as_deref().map(set)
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

    let leads_to = match tool_name {
        "web_fetch" => reach_of_call(input),
        _ => Reach::Public,
    };
    if leads_to == Reach::Metadata {
        let url = input["url"].as_str().unwrap_or_default().trim();
        return PermissionDecision::Deny(format!("{url}: {}", metadata_reason()));
    }

    if tool_name == "bash" {
        if let Some(cmd) = input.get("command").and_then(Value::as_str) {
            let analysis = analyze_shell_command(cmd);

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

    let listed = policy.allow.iter().any(|allowed| allowed == tool_name);
    let ask = || PermissionDecision::Ask(summarize_tool_call(tool_name, input));
    match policy.mode {
        PermissionMode::ReadOnly => {
            if listed && allowed_in_auto(policy, workspace_root, tool_name, input) {
                PermissionDecision::Allow
            } else if listed && leads_to == Reach::Local {
                PermissionDecision::Deny(format!(
                    "{} needs a yes of the user, and read-only permission mode does not ask",
                    summarize_tool_call(tool_name, input)
                ))
            } else {
                PermissionDecision::Deny(format!(
                    "tool '{tool_name}' is blocked in read-only permission mode"
                ))
            }
        }
        PermissionMode::Ask if listed && policy.allow_skips_prompts => PermissionDecision::Allow,
        PermissionMode::Ask if !listed => ask(),
        PermissionMode::Ask | PermissionMode::Auto => {
            if allowed_in_auto(policy, workspace_root, tool_name, input) {
                PermissionDecision::Allow
            } else {
                ask()
            }
        }
    }
}

/// Whether `auto` mode runs this call without asking: it is a read or a write inside the
/// workspace, and no `ask_bash` rule matches. Unknown or unparseable commands class as
/// `Admin`, so they ask.
fn allowed_in_auto(
    policy: &PermissionPolicy,
    workspace_root: Option<&Path>,
    tool_name: &str,
    input: &Value,
) -> bool {
    !matches_ask_rule(policy, tool_name, input)
        && matches!(
            effect_class(tool_name, input, workspace_root),
            EffectClass::Read | EffectClass::LocalWrite
        )
}

/// Whether the user wants to be asked about this command, whatever else allows it.
pub(crate) fn matches_ask_rule(policy: &PermissionPolicy, tool_name: &str, input: &Value) -> bool {
    let command = input["command"].as_str().filter(|_| tool_name == "bash");
    command.is_some_and(|command| {
        match_bash_rules(&analyze_shell_command(command), &policy.ask_bash).is_some()
    })
}

/// Whether this call reads files and nothing else, and a command only files of the workspace.
pub(crate) fn only_looks_around(tool_name: &str, input: &Value, workspace_root: &Path) -> bool {
    let stays = |command: &str| {
        let analysis = analyze_shell_command(command);
        let words = analysis.commands.iter().flat_map(|cmd| {
            let files = cmd.redirections.iter().map(|(_, target)| target);
            let files = files.filter(|target| !is_discard_target(target));
            cmd.all_args.iter().chain(files)
        });
        // An option can hold a path as well.
        words
            .flat_map(|word| word.split('='))
            .all(|word| word.is_empty() || !path_leaves_workspace(word, workspace_root))
            && !goes_elsewhere(command, workspace_root)
    };
    effect_class(tool_name, input, Some(workspace_root)) == EffectClass::Read
        && match tool_name {
            "read" | "grep" | "glob" => true,
            "bash" => input["command"].as_str().is_some_and(stays),
            _ => false,
        }
}

/// Like [`write_target_leaves_workspace`], for a path that is only read: patterns are fine.
fn path_leaves_workspace(word: &str, root: &Path) -> bool {
    word.starts_with('~') || word.contains(['$', '`']) || path_escapes_workspace(word, root)
}

/// The script of `sh -c script`, the form in which Codex reports every command, else `command`.
pub(crate) fn unwrap_shell(command: &str) -> String {
    let words = shlex::split(command).unwrap_or_default();
    match words.as_slice() {
        [shell, flag, script]
            if matches!(flag.as_str(), "-c" | "-lc")
                && matches!(
                    Path::new(shell).file_name().and_then(|name| name.to_str()),
                    Some("sh" | "bash" | "zsh")
                ) =>
        {
            script.clone()
        }
        _ => command.to_owned(),
    }
}

/// Computes the [`EffectClass`] for a tool invocation, applying the workspace-aware upgrade
/// that turns a workspace file write into [`EffectClass::ExternalWrite`] when the target
/// path escapes the workspace root.
pub(crate) fn effect_class(
    tool_name: &str,
    input: &Value,
    workspace_root: Option<&Path>,
) -> EffectClass {
    let mut effect = if tool_name == "bash" {
        match input.get("command").and_then(Value::as_str) {
            Some(command) => classify_shell_effect(command),
            None => EffectClass::Admin,
        }
    } else {
        classify_tool_effect(tool_name, input)
    };

    if effect == EffectClass::LocalWrite && is_file_mutation_tool_name(tool_name) {
        if let Some(path) = input.get("path").and_then(Value::as_str) {
            let leaves = |root| path_escapes_workspace(path, root) || leads_to_rights(path, root);
            if workspace_root.map_or(holds_rights(Path::new(path)), leaves) {
                effect = EffectClass::ExternalWrite;
            }
        }
    }
    if effect == EffectClass::LocalWrite && tool_name == "bash" {
        // Without a workspace, a virtual root still puts absolute, `..` and unresolved
        // targets outside it.
        let root = workspace_root.unwrap_or(Path::new("/__dingo_workspace__"));
        let command = input.get("command").and_then(Value::as_str).unwrap_or("");
        // After a `cd` out of the project the names of files mean others.
        if goes_elsewhere(command, root)
            || links_hide_targets(command, root)
            || shell_write_targets(command)
                .iter()
                .any(|target| write_target_leaves_workspace(target, root))
        {
            effect = EffectClass::ExternalWrite;
        }
    }
    effect
}

/// Whether the command changes to a folder outside the workspace, or to one that only the shell
/// knows, such as with `cd` alone or `cd -`.
fn goes_elsewhere(command: &str, root: &Path) -> bool {
    let analysis = analyze_shell_command(command);
    let mut changes = analysis.commands.iter().filter(|cmd| cmd.cmd == "cd");
    changes.any(|cmd| {
        cmd.positionals.first().map_or(true, |folder| {
            folder == "-" || write_target_leaves_workspace(folder, root)
        })
    })
}

/// Whether a link can make a name in this command mean another file than the one it is judged by.
/// The command has not run yet, so a link that it makes itself cannot be followed.
fn links_hide_targets(command: &str, root: &Path) -> bool {
    let has = |cmd: &ParsedCommand, names: &[&str]| {
        cmd.flags.iter().any(|flag| names.contains(&flag.as_str()))
    };
    let makes_link = |cmd: &ParsedCommand| match cmd.cmd.as_str() {
        "ln" => true,
        "cp" => has(cmd, &["-l", "-s", "--link", "--symbolic-link"]),
        "install" => has(cmd, &["-l"]),
        _ => false,
    };
    // A link that is moved, or copied as a link, is read from its new place.
    const KEEPS_LINKS: &[&str] = &[
        "-P",
        "-R",
        "-r",
        "-a",
        "-d",
        "--archive",
        "--recursive",
        "--no-dereference",
    ];
    let moves_link = |cmd: &ParsedCommand| {
        let moves = match cmd.cmd.as_str() {
            "mv" => true,
            "cp" => has(cmd, KEEPS_LINKS),
            "git" => cmd.positionals.first().is_some_and(|sub| sub == "mv"),
            _ => false,
        };
        moves && (cmd.positionals.iter()).any(|name| root.join(name).is_symlink())
    };
    // In these folders a link can also name its target from beside it.
    let is_guarded = |name: &String| {
        Path::new(&name.to_ascii_lowercase()).iter().any(|part| {
            [".claude", ".codex", ".git", ".dingo"]
                .iter()
                .any(|dir| part == *dir)
        }) || write_target_leaves_workspace(name, root)
    };
    let analysis = analyze_shell_command(command);
    let (links, others): (Vec<_>, Vec<_>) = analysis.commands.iter().partition(|c| makes_link(c));
    let writes = |cmd: &&ParsedCommand| {
        cmd.cmd != "mkdir" && classify_shell_command(cmd) != EffectClass::Read
    };
    !links.is_empty() && others.iter().any(writes)
        || (links.iter()).any(|cmd| cmd.positionals.iter().any(is_guarded))
        || others.into_iter().any(moves_link)
}

/// Paths a shell command may write: write redirections plus the destination arguments of
/// the file-writing commands that [`classify_command_by_name`] marks `LocalWrite`.
/// Over-inclusive on purpose: a source path that lands here only costs an ask.
fn shell_write_targets(command: &str) -> Vec<String> {
    let analysis = analyze_shell_command(command);
    let mut targets = Vec::new();
    for cmd in &analysis.commands {
        for (op, target) in &cmd.redirections {
            let fd_dup =
                op.ends_with('&') && (target == "-" || target.chars().all(|c| c.is_ascii_digit()));
            if op.contains('>') && !fd_dup && !is_discard_target(target) {
                targets.push(target.clone());
            }
        }
        if classify_command_by_name(cmd) == EffectClass::LocalWrite {
            targets.extend(command_write_targets(cmd));
        }
    }
    targets
}

/// The words of a command that name a file that [`holds_rights`]. For programs that write what
/// their arguments say in a way of their own, such as `python3 -c "open('.mcp.json', 'w')"`.
fn named_rights(cmd: &ParsedCommand) -> Vec<String> {
    let is_path = |c: char| c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | '~');
    let words = cmd
        .all_args
        .iter()
        .flat_map(|arg| arg.split(|c| !is_path(c)));
    words
        .filter(|word| holds_rights(Path::new(word)))
        .map(str::to_owned)
        .collect()
}

fn command_write_targets(cmd: &ParsedCommand) -> Vec<String> {
    let target_dir_flag = cmd.flags.iter().any(|f| {
        f.starts_with("--target-directory") || (f.starts_with("-t") && !f.starts_with("--"))
    });
    match cmd.cmd.as_str() {
        "cp" | "ln" if !target_dir_flag => {
            let mut out: Vec<String> = cmd.positionals.last().cloned().into_iter().collect();
            if cmd.cmd == "ln" && cmd.positionals.len() == 1 {
                out.push(".".to_owned());
            }
            out
        }
        "sed" => {
            let script_from_flag = cmd
                .flags
                .iter()
                .any(|f| matches!(f.as_str(), "-e" | "-f" | "--expression" | "--file"));
            let skip = usize::from(!script_from_flag);
            cmd.positionals.iter().skip(skip).cloned().collect()
        }
        "sort" | "uniq" | "file" | "find" | "mv" | "cp" | "ln" | "install" | "touch" | "mkdir"
        | "chmod" | "chown" | "tee" => {
            let mut out = cmd.positionals.clone();
            out.extend(flag_values(
                cmd,
                &["-o", "--output", "-t", "--target-directory"],
            ));
            for (i, arg) in cmd.all_args.iter().enumerate() {
                if arg.starts_with("-fprint") || arg == "-fls" {
                    out.extend(cmd.all_args.get(i + 1).cloned());
                }
            }
            out
        }
        "git" => {
            // These two only read the files they name.
            let reads =
                matches!(cmd.positionals.first(), Some(sub) if sub == "add" || sub == "commit");
            let named = cmd.positionals.iter().skip(1).filter(|_| !reads);
            let mut out: Vec<String> = named.cloned().collect();
            out.extend(flag_values(
                cmd,
                &["-C", "--git-dir", "--work-tree", "--output", "-o"],
            ));
            out
        }
        "cargo" | "npm" | "yarn" | "pnpm" | "pip" | "pip3" | "poetry" => flag_values(
            cmd,
            &[
                "--target-dir",
                "--manifest-path",
                "--out-dir",
                "--artifact-dir",
                "--root",
                "--prefix",
                "--target",
                "-t",
                "--cwd",
                "--dir",
                "-C",
            ],
        ),
        "curl" => curl_outputs(cmd),
        "less" | "tree" => cmd
            .positionals
            .iter()
            .cloned()
            .chain(flag_values(cmd, &["-o", "-O"]))
            .collect(),
        "jq" => Vec::new(),
        _ => named_rights(cmd),
    }
}

/// Values of `names` given as `NAME VALUE`, `NAME=VALUE`, or an attached short `-oVALUE`.
fn flag_values(cmd: &ParsedCommand, names: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    let mut take_next = false;
    for arg in &cmd.all_args {
        if std::mem::take(&mut take_next) {
            out.push(arg.clone());
            continue;
        }
        for name in names {
            if arg == name {
                take_next = true;
            } else if let Some(value) = arg.strip_prefix(&format!("{name}=")) {
                out.push(value.to_owned());
            } else if name.len() == 2 && arg.len() > 2 && !arg.starts_with("--") {
                if let Some(value) = arg.strip_prefix(name) {
                    out.push(value.to_owned());
                }
            }
        }
    }
    out
}

/// `true` when a shell write target is outside `root` (lexically or through symlinks),
/// names a protected control path or a file that [`holds_rights`], uses any shell expansion, or
/// contains a glob component.
fn write_target_leaves_workspace(target: &str, root: &Path) -> bool {
    let target = target.trim();
    let unresolved = target.is_empty()
        || target.starts_with('~')
        || target.contains(['$', '`', '{', '*', '?', '[', ']']);
    if unresolved {
        return true;
    }
    let path = Path::new(target);
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    };
    if path_escapes_workspace(target, root) {
        return true;
    }
    let (Some(resolved), Some(root_real)) = (real_path(&absolute), real_path(root)) else {
        return true;
    };
    !resolved.starts_with(&root_real)
        || ControlPaths::default().contains(&absolute, root)
        || ControlPaths::default().contains(&resolved, root)
        || holds_rights(&absolute)
        || holds_rights(&resolved)
}

/// Whether a file tool that writes to `raw_path` changes a file that [`holds_rights`], as
/// written or through a link.
fn leads_to_rights(raw_path: &str, root: &Path) -> bool {
    let absolute = root.join(raw_path);
    holds_rights(&clean_lexical_path(&absolute))
        || real_path(&absolute).map_or(true, |real| holds_rights(&real))
}

/// Whether `path` decides what an agent may do, or what runs by itself, at a later start: the
/// settings, hooks and MCP servers of Claude Code and Codex, the hooks and configuration of Git,
/// and Dingo's own settings. The folder around them counts too, since it can be replaced whole.
fn holds_rights(path: &Path) -> bool {
    let names: Vec<String> = path
        .components()
        .filter_map(|part| match part {
            Component::Normal(name) => Some(name.to_string_lossy().to_ascii_lowercase()),
            _ => None,
        })
        .collect();
    names.iter().enumerate().any(|(at, folder)| {
        let below: Vec<&str> = names[at + 1..].iter().map(String::as_str).collect();
        match (folder.as_str(), below.as_slice()) {
            (".mcp.json" | ".dingo", _) | (".claude" | ".codex" | ".git", []) => true,
            // The user's own: Claude Code keeps their MCP servers there, Git their settings.
            (".claude.json" | ".gitconfig", _) | (".config", ["git", "config"]) => true,
            (".claude", [name, ..]) => {
                *name == "hooks" || name.starts_with("settings") && name.ends_with(".json")
            }
            (".codex", [name, ..]) => {
                matches!(*name, "config.toml" | "hooks" | "hooks.json" | "rules")
            }
            // Also those of submodules and linked worktrees, which lie deeper.
            (".git", below) => below
                .iter()
                .any(|name| matches!(*name, "hooks" | "config" | "config.worktree")),
            _ => false,
        }
    })
}

/// Where `path` really is, even when it does not exist yet, in the one spelling that two such
/// paths can be compared in: Windows has several names for the same folder, such as
/// `C:\Users\RUNNER~1` and `\\?\C:\Users\runneradmin`. `None` when it cannot be told.
fn real_path(path: &Path) -> Option<PathBuf> {
    resolve_symlink_path(path, 0).map(|resolved| canonicalize_existing_prefix(&resolved))
}

/// Resolves every symlink component in `path` without requiring the target to exist.
/// Returns `None` on unreadable metadata, symlink loops, or excessive nesting (fail closed).
fn resolve_symlink_path(path: &Path, depth: usize) -> Option<PathBuf> {
    use std::path::Component;
    if depth > 40 {
        return None;
    }
    let mut out = PathBuf::new();
    let mut components = path.components();
    while let Some(comp) = components.next() {
        match comp {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(name) => {
                let next = out.join(name);
                match fs::symlink_metadata(&next) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        let link = fs::read_link(&next).ok()?;
                        let base = if link.is_absolute() {
                            link
                        } else {
                            out.join(link)
                        };
                        let remaining = components.as_path();
                        let target = if remaining.as_os_str().is_empty() {
                            base
                        } else {
                            base.join(remaining)
                        };
                        return resolve_symlink_path(&target, depth + 1);
                    }
                    Ok(_) => out.push(name),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => out.push(name),
                    Err(_) => return None,
                }
            }
        }
    }
    Some(out)
}

/// `true` when `raw_path` is outside `workspace_root`, as written and in fact.
fn path_escapes_workspace(raw_path: &str, workspace_root: &Path) -> bool {
    let path = Path::new(raw_path);
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace_root.join(path)
    };
    let cleaned = clean_lexical_path(&joined);
    let root_cleaned = clean_lexical_path(workspace_root);
    if cleaned.starts_with(&root_cleaned) {
        return false;
    }
    match (real_path(&joined), real_path(workspace_root)) {
        (Some(real), Some(root)) => !real.starts_with(root),
        _ => true,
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
        "spawn_subagent" | "start_session" => {
            let chosen: Vec<&str> = ["provider", "model", "effort"]
                .iter()
                .filter_map(|key| input[*key].as_str())
                .collect();
            let prompt = input["prompt"].as_str().unwrap_or("");
            match chosen.is_empty() {
                true => prompt.to_owned(),
                false => format!("on {}: {prompt}", chosen.join(", ")),
            }
        }
        "message_subagent" => {
            let run = input["run_id"].as_str().unwrap_or("");
            format!("{run}: {}", input["message"].as_str().unwrap_or(""))
        }
        "stop_subagent" => input["run_id"].as_str().unwrap_or("").to_owned(),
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
            match input["models"]
                .as_array()
                .filter(|models| !models.is_empty())
            {
                Some(models) => {
                    let models: Vec<&str> = models.iter().filter_map(Value::as_str).collect();
                    format!("{wf} on {}: {task}", models.join(", "))
                }
                None => format!("{wf}: {task}"),
            }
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
        "web_fetch" => {
            let url = input["url"].as_str().unwrap_or("").trim();
            // First, because a long address is cut.
            match (reach_of_call(input), input["address"].as_str()) {
                (Reach::Public, _) => url.to_owned(),
                (_, None) => format!("on this computer or in the local network: {url}"),
                (_, Some(ip)) => format!("{ip}, on this computer or in the local network: {url}"),
            }
        }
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
    clip_utf8(&input.to_string(), MAX_INPUT_BYTES)
}

fn clip_utf8(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_owned();
    }
    let mut end = max_bytes;
    while !input.is_char_boundary(end) {
        end -= 1;
    }
    let kept = crate::output_spill::without_half_a_number(input, end);
    format!("{kept}...")
}

// ============================================================================
// Canonical deny_paths matching (R-T8)
// ============================================================================

pub(crate) fn clean_lexical_path(path: &Path) -> PathBuf {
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
    /// `true` when inline env assignments (`FOO=1 cmd`) preceded the command.
    env_prefixed: bool,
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
            Some(found) => {
                out.commands.extend(found.commands);
                if found.unreadable {
                    out.has_unparseable_segment = true;
                    out.unparseable_segments.push(trimmed.to_owned());
                }
                for script in found.scripts {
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
    let basename = raw_cmd
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(raw_cmd)
        .to_ascii_lowercase();
    for ext in [".exe", ".cmd", ".bat", ".com"] {
        if let Some(stripped) = basename.strip_suffix(ext) {
            if !stripped.is_empty() {
                return stripped.to_owned();
            }
        }
    }
    basename
}

/// The commands of one segment: a wrapper such as `env` and the command it starts are two.
#[derive(Debug, Default)]
struct SegmentCommands {
    commands: Vec<ParsedCommand>,
    /// Scripts for another shell, as in `sh -c "..."`.
    scripts: Vec<String>,
    /// Something here may start another command than the ones listed.
    unreadable: bool,
}

/// Whether the shell may turn this word into other words. The quotes are gone by now, so a quoted
/// `$` counts as well.
fn shell_may_expand(word: &str) -> bool {
    word.contains(['$', '`', '*', '?', '[', '{'])
}

/// Whether `option` of the shell word `wrapper` takes the word after it as its value.
fn takes_next_word(wrapper: &str, option: &str) -> bool {
    if let Some(name) = option.strip_prefix("--") {
        let names = ["output", "format"];
        return wrapper == "time" && !name.is_empty() && names.iter().any(|n| n.starts_with(name));
    }
    let with_value: &[char] = match wrapper {
        "exec" => &['a'],
        "time" => &['o', 'f'],
        _ => &[],
    };
    option
        .find(with_value)
        .is_some_and(|at| at + 1 == option.len())
}

fn parse_segment_commands(segment: &str) -> Option<SegmentCommands> {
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
            return Some(SegmentCommands::default());
        }
        return Some(SegmentCommands {
            commands: vec![ParsedCommand {
                cmd: String::new(),
                raw_cmd: String::new(),
                flags: Vec::new(),
                positionals: Vec::new(),
                all_args: Vec::new(),
                redirections: redirs,
                env_prefixed: false,
            }],
            ..SegmentCommands::default()
        });
    }

    let mut found = SegmentCommands::default();
    let mut idx = 0usize;
    let mut env_prefixed = false;

    // Skip leading shell keywords and inline env assignments (`FOO=1 cmd ...`).
    while idx < words.len() {
        let w = words[idx].as_str();
        env_prefixed |= is_env_assignment(w);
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
                    let option = words[idx].as_str();
                    // The shell's own `time` knows only `-p`. The program can write a file.
                    found.unreadable |= w == "time" && option != "-p";
                    idx += 1;
                    if takes_next_word(w, option) {
                        found.unreadable |= words.get(idx).is_some_and(|v| shell_may_expand(v));
                        idx += 1;
                    }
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
            found.commands.push(ParsedCommand {
                cmd: String::new(),
                raw_cmd: String::new(),
                flags: Vec::new(),
                positionals: Vec::new(),
                all_args: Vec::new(),
                redirections: redirs,
                env_prefixed,
            });
        }
        return Some(found);
    }

    build_command_chain(&words[idx..], &redirs, &mut found);
    if let Some(first) = found.commands.first_mut() {
        first.env_prefixed = env_prefixed;
    }
    Some(found)
}

fn build_command_chain(tokens: &[String], redirs: &[(String, String)], out: &mut SegmentCommands) {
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
            out.scripts.push(script.clone());
        }
    }

    // Windows shell wrappers: `cmd /C "..."`, `cmd /K "..."`, `powershell -Command "..."`.
    if parsed.cmd == "cmd" {
        if let Some(pos) = parsed
            .positionals
            .iter()
            .position(|arg| arg.eq_ignore_ascii_case("/c") || arg.eq_ignore_ascii_case("/k"))
        {
            if let Some(script) = parsed.positionals.get(pos + 1) {
                out.scripts.push(script.clone());
            }
        }
    }
    if matches!(parsed.cmd.as_str(), "powershell" | "pwsh") {
        let script = parsed.positionals.first();
        let has_command_flag = parsed.flags.iter().any(|flag| {
            flag.eq_ignore_ascii_case("-command")
                || flag.eq_ignore_ascii_case("-c")
                || flag.eq_ignore_ascii_case("--command")
        });
        if has_command_flag {
            if let Some(script) = script {
                out.scripts.push(script.clone());
            }
        }
    }

    if parsed.cmd == "env" {
        out.commands.push(parsed);
        let env = read_env_arguments(&tokens[1..]);
        out.unreadable |= env.unreadable;
        if let Some(folder) = env.folder {
            let change = ["cd".to_owned(), "--".to_owned(), folder];
            out.commands.push(build_parsed_command(&change, &[]));
        }
        let first = out.commands.len();
        build_command_chain(&env.command, redirs, out);
        if let Some(started) = out.commands.get_mut(first) {
            started.env_prefixed = env.sets_variables;
        }
        return;
    }

    let wrapper_next_idx = unwrap_prefix_command(&parsed.cmd, tokens);
    out.commands.push(parsed);

    if let Some(next_idx) = wrapper_next_idx {
        if next_idx < tokens.len() {
            build_command_chain(&tokens[next_idx..], redirs, out);
        }
    }
}

/// What `env` does with its arguments.
#[derive(Debug, Default)]
struct EnvArguments {
    /// The command it starts, with the words that `-S` holds. Empty when it only lists variables.
    command: Vec<String>,
    /// `-C`: where the command starts.
    folder: Option<String>,
    /// It sets a variable or another search path, which can change what the command does.
    sets_variables: bool,
    /// `command` may not be the one that runs.
    unreadable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EnvOption {
    /// Needs no value of its own.
    Flag,
    /// The value does not matter here.
    Value,
    Folder,
    SearchPath,
    /// The value holds more arguments for `env`.
    Split,
}

/// Reads the arguments of `env` as GNU and BSD do.
fn read_env_arguments(args: &[String]) -> EnvArguments {
    let mut found = EnvArguments::default();
    let mut rest: VecDeque<String> = args.iter().cloned().collect();
    while let Some(arg) = rest.pop_front() {
        if arg == "--" {
            break;
        }
        if !arg.starts_with('-') {
            rest.push_front(arg);
            break;
        }
        let Some((option, attached)) = env_option(&arg) else {
            found.unreadable = true;
            continue;
        };
        if option == EnvOption::Flag {
            continue;
        }
        let Some(value) = attached.or_else(|| rest.pop_front()) else {
            found.unreadable = true;
            break;
        };
        found.unreadable |= option != EnvOption::Split && shell_may_expand(&value);
        match option {
            EnvOption::Flag | EnvOption::Value => {}
            EnvOption::Folder => found.folder = Some(value),
            EnvOption::SearchPath => found.sets_variables = true,
            EnvOption::Split => {
                let words = split_env_string(&value).unwrap_or_else(|| {
                    found.unreadable = true;
                    // Good enough to find a denied command.
                    value.split_whitespace().map(str::to_owned).collect()
                });
                for word in words.into_iter().rev() {
                    rest.push_front(word);
                }
            }
        }
    }
    while rest.front().is_some_and(|word| is_env_assignment(word)) {
        rest.pop_front();
        found.sets_variables = true;
    }
    found.command = rest.into();
    found
}

/// The option in `arg` and the value written in the same word. `None` for an unknown one.
fn env_option(arg: &str) -> Option<(EnvOption, Option<String>)> {
    const LONG: &[(&str, EnvOption)] = &[
        ("argv0", EnvOption::Value),
        ("block-signal", EnvOption::Flag),
        ("chdir", EnvOption::Folder),
        ("debug", EnvOption::Flag),
        ("default-signal", EnvOption::Flag),
        ("help", EnvOption::Flag),
        ("ignore-environment", EnvOption::Flag),
        ("ignore-signal", EnvOption::Flag),
        ("list-signal-handling", EnvOption::Flag),
        ("null", EnvOption::Flag),
        ("split-string", EnvOption::Split),
        ("unset", EnvOption::Value),
        ("version", EnvOption::Flag),
    ];
    if let Some(long) = arg.strip_prefix("--") {
        let (name, value) = match long.split_once('=') {
            Some((name, value)) => (name, Some(value.to_owned())),
            None => (long, None),
        };
        // GNU takes the start of a name as long as only one option begins with it.
        let mut matching = LONG.iter().filter(|(known, _)| known.starts_with(name));
        return match (matching.next(), matching.next()) {
            (Some((_, option)), None) => Some((*option, value)),
            _ => None,
        };
    }
    for (at, letter) in arg.char_indices().skip(1) {
        let option = match letter {
            'i' | '0' | 'v' => continue,
            'a' | 'u' => EnvOption::Value,
            'C' => EnvOption::Folder,
            'P' => EnvOption::SearchPath,
            'S' => EnvOption::Split,
            _ => return None,
        };
        let value = &arg[at + 1..];
        return Some((option, (!value.is_empty()).then(|| value.to_owned())));
    }
    Some((EnvOption::Flag, None))
}

/// The words in the value of `env -S`. `None` for what `env` replaces by rules of its own: escapes,
/// variables and comments. A backtick or a `$` can also come from the shell.
fn split_env_string(text: &str) -> Option<Vec<String>> {
    let special = |c: char| matches!(c, '\\' | '$' | '`' | '#') || (c.is_control() && c != '\t');
    if text.contains(special) {
        return None;
    }
    shlex::split(text)
}

fn unwrap_prefix_command(cmd: &str, tokens: &[String]) -> Option<usize> {
    let mut i = 1usize;
    match cmd {
        "cmd" => tokens
            .get(1)
            .filter(|arg| arg.eq_ignore_ascii_case("/c") || arg.eq_ignore_ascii_case("/k"))
            .and_then(|_| (2 < tokens.len()).then_some(2)),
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
        env_prefixed: false,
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
    if rule_cmd.contains('/') || rule_cmd.contains('\\') {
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

    if let Some(found) = parse_segment_commands(&stripped) {
        if found
            .commands
            .iter()
            .any(|c| command_matches_rule(c, parsed_rule))
        {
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

// ============================================================================
// Effect classification (pure) and delegate-only Alpha bash restriction
// ============================================================================

/// Classifies the side-effect severity of a non-bash tool invocation.
pub fn classify_tool_effect(tool_name: &str, input: &Value) -> EffectClass {
    // The routing of the roles is the user's, and so is the bill.
    if tool_name == "spawn_subagent"
        && ["provider", "model", "effort"]
            .iter()
            .any(|key| !input[*key].is_null())
    {
        return EffectClass::ExternalWrite;
    }
    if tool_name == "run_workflow" && !input["models"].is_null() {
        return EffectClass::ExternalWrite;
    }
    // What answers there was not made for everyone, so the user decides.
    if tool_name == "web_fetch" && reach_of_call(input) != Reach::Public {
        return EffectClass::ExternalWrite;
    }
    match tool_name {
        // Provably read-only. The decision tools only put something in front of the user.
        "ask_user" | "note_assumption" | "read_decisions" => EffectClass::Read,
        "read" | "grep" | "glob" | "repo_map" | "list_dir" | "load_skill" | "read_subagent"
        | "wait_subagent" | "read_board" | "list_bots" | "list_runs" | "read_run_logs"
        | "list_roles" | "list_workflows" | "todo_read" | "memory_search" | "memory_get"
        | "session_search" | "diagnostics" | "web_fetch" | "web_search" | "mcp_list_tools" => {
            EffectClass::Read
        }
        // Workspace file writes (upgraded to ExternalWrite when outside the workspace).
        "write" | "edit" | "patch" | "multi_edit" | "apply_patch" => EffectClass::LocalWrite,
        // Opens only pages on this machine, in a profile of its own.
        crate::browser::TOOL => EffectClass::LocalWrite,
        // Destructive local actions.
        "memory_delete" | "delete_run" | "delete_bot" => EffectClass::DestructiveLocal,
        // Privileged administration.
        "create_role" | "learn_skill" => EffectClass::Admin,
        // External side-effecting services: always ask.
        "mcp_call_tool" | "auto_merge" | "start_session" => EffectClass::ExternalWrite,
        // Later runs do what it says, with the models it names.
        "create_workflow" => EffectClass::ExternalWrite,
        // Core orchestration writes (store/.dingo internal writes) remain local writes.
        "post_board" | "send_bot_message" | "respond_request" | "todo_write" | "memory_save"
        | "create_routine" | "save_bot" | "spawn_subagent" | "message_subagent"
        | "stop_subagent" | "run_workflow" => EffectClass::LocalWrite,
        _ => EffectClass::Admin, // unknown tool: fail closed
    }
}

/// Classifies the side-effect severity of a shell command.
pub fn classify_shell_effect(command: &str) -> EffectClass {
    let analysis = analyze_shell_command(command);
    if analysis.has_unparseable_segment {
        // Fail closed: unparseable shell is treated as the most dangerous class.
        return EffectClass::Admin;
    }
    if analysis.commands.is_empty() {
        return EffectClass::Admin;
    }
    let mut worst = EffectClass::Read;
    // `DINGO_RUN_ID=; dingo dispatch …`: what comes before can change what it means.
    let dispatches = analysis.commands.iter().any(|cmd| {
        cmd.cmd == "dingo"
            && matches!(
                cmd.positionals.first().map(String::as_str),
                Some("dispatch" | "run")
            )
    });
    if dispatches && (analysis.commands.len() > 1 || has_unquoted_separator(command.trim())) {
        worst = EffectClass::ExternalWrite;
    }
    for cmd in &analysis.commands {
        worst = worst.max(classify_shell_command(cmd));
    }
    worst
}

/// Whether a `;` or a line break outside of quotes ends a command.
fn has_unquoted_separator(command: &str) -> bool {
    let mut quote = None;
    let mut chars = command.chars();
    while let Some(ch) = chars.next() {
        match (quote, ch) {
            (Some('\''), '\'') | (Some('"'), '"') => quote = None,
            (Some('\''), _) => {}
            (_, '\\') => {
                chars.next();
            }
            (Some(_), _) => {}
            (None, '\'' | '"') => quote = Some(ch),
            (None, ';' | '\n') => return true,
            (None, _) => {}
        }
    }
    false
}

fn classify_shell_command(cmd: &ParsedCommand) -> EffectClass {
    let mut effect = classify_command_by_name(cmd);
    // `GIT_EXTERNAL_DIFF=./x git diff` starts a program although `git diff` only reads.
    if effect == EffectClass::Read && cmd.env_prefixed {
        effect = EffectClass::LocalWrite;
    }
    // A write redirection upgrades a Read command to at least LocalWrite.
    if effect == EffectClass::Read && !cmd.redirections.is_empty() {
        for (op, target) in &cmd.redirections {
            if op.contains('>') && !is_discard_target(target) {
                effect = EffectClass::LocalWrite;
                break;
            }
        }
    }
    effect
}

fn is_discard_target(target: &str) -> bool {
    matches!(
        target.trim(),
        "/dev/null" | "/dev/stderr" | "/dev/stdout" | "/dev/tty"
    )
}

fn classify_command_by_name(cmd: &ParsedCommand) -> EffectClass {
    match cmd.cmd.as_str() {
        "" => EffectClass::Read,
        "rm" | "rmdir" | "unlink" | "truncate" => EffectClass::DestructiveLocal,
        "git" => classify_git(cmd),
        "dingo" => classify_dingo(cmd),
        "gh" | "glab" | "hub" | "gitlab" | "ssh" | "scp" | "sftp" | "rsync" | "mail" | "mailx"
        | "sendmail" | "osascript" | "notify-send" => EffectClass::ExternalWrite,
        "curl" | "wget" => classify_curl_wget(cmd),
        "docker" | "podman" | "nerdctl" => classify_docker(cmd),
        "cargo" | "npm" | "yarn" | "pnpm" | "pip" | "pip3" | "poetry" | "twine" => {
            classify_package_manager(cmd)
        }
        // They run what the project says, as `cargo test` and `npm test` do.
        "python" | "python3" | "pytest" | "uv" | "ruff" | "node" | "npx" | "deno" | "bun"
        | "tsc" | "jest" | "vitest" | "eslint" | "prettier" | "make" | "cmake" | "ctest"
        | "ninja" | "go" | "gofmt" | "rustc" | "rustfmt" | "swift" | "swiftc" | "xcodebuild"
        | "gradle" | "mvn" | "java" | "javac" | "ruby" | "rake" | "bundle" | "php" | "composer"
        | "dotnet" | "clang" | "gcc" | "jq" => EffectClass::LocalWrite,
        "sed" => classify_sed(cmd),
        "find" => classify_find(cmd),
        "mv" | "cp" | "touch" | "mkdir" | "chmod" | "chown" | "ln" | "tee" | "install" => {
            EffectClass::LocalWrite
        }
        "awk" | "gawk" | "mawk" | "nawk" => classify_awk(cmd),
        // `rg --pre` runs a preprocessor.
        "rg" if cmd.flags.iter().any(|f| f == "--pre") => EffectClass::Admin,
        "sort"
            if cmd
                .flags
                .iter()
                .any(|f| f.starts_with("-o") || f.starts_with("--output")) =>
        {
            EffectClass::LocalWrite
        }
        // `uniq IN OUT` writes OUT; `file -C` compiles a magic file.
        "uniq" if cmd.positionals.len() > 1 => EffectClass::LocalWrite,
        "file" if cmd.flags.iter().any(|f| f == "-C" || f == "--compile") => {
            EffectClass::LocalWrite
        }
        "hostname" | "date" if !cmd.positionals.is_empty() || !cmd.flags.is_empty() => {
            EffectClass::Admin
        }
        "set" if cmd.positionals.is_empty() => EffectClass::Read,
        // A variable can name a program that a later command starts.
        "export" => EffectClass::LocalWrite,
        "tree" | "less"
            if (cmd.flags.iter()).any(|f| {
                f.starts_with("-o")
                    || f.starts_with("-O")
                    || f.starts_with("--log-file")
                    || f.starts_with("--LOG-FILE")
            }) =>
        {
            EffectClass::LocalWrite
        }
        "ls" | "dir" | "cat" | "head" | "tail" | "less" | "more" | "grep" | "rg" | "ag" | "pwd"
        | "wc" | "echo" | "printf" | "date" | "whoami" | "id" | "env" | "which" | "type"
        | "true" | "false" | "uname" | "hostname" | "sort" | "uniq" | "basename" | "dirname"
        | "realpath" | "file" | "stat" | "du" | "df" | "cut" | "tr" | "sleep" | "test" | "["
        | "cd" | "wait" | "exit" | "diff" | "cmp" | "comm" | "ps" | "lsof" | "pgrep" | "uptime"
        | "seq" | "tree" | "nl" | "od" | "md5" | "md5sum" | "shasum" | "sha256sum" | "column"
        | "paste" | "rev" | "tac" | "readlink" | "nproc" | "sw_vers" => EffectClass::Read,
        _ => EffectClass::Admin,
    }
}

/// `sed` without `-i` is read-only only for plain address/print scripts (`1,20p`, `$p`, `5q`);
/// other scripts may use `w`/`W` (write files) or GNU `e` (execute), so they fail closed.
fn classify_sed(cmd: &ParsedCommand) -> EffectClass {
    if cmd.flags.iter().any(|f| f == "-i" || f == "--in-place") {
        return EffectClass::LocalWrite;
    }
    let script_from_flag = cmd
        .flags
        .iter()
        .any(|f| matches!(f.as_str(), "-e" | "-f" | "--expression" | "--file"));
    let simple = !script_from_flag
        && cmd.positionals.first().is_some_and(|script| {
            let script = script.trim_matches(|c| c == '\'' || c == '"');
            !script.is_empty()
                && script
                    .chars()
                    .all(|c| c.is_ascii_digit() || matches!(c, ',' | '$' | 'p' | 'q' | ';' | ' '))
                || is_plain_replacement(script)
        });
    if simple {
        EffectClass::Read
    } else {
        EffectClass::Admin
    }
}

/// One `s/a/b/` whose flags neither write nor run anything.
fn is_plain_replacement(script: &str) -> bool {
    let mut chars = script.chars();
    let (Some('s'), Some(mark)) = (chars.next(), chars.next()) else {
        return false;
    };
    let rest = chars.as_str();
    let one_line = !rest.contains(['\n', '\\']) && !mark.is_alphanumeric();
    let parts: Vec<&str> = rest.split(mark).collect();
    let harmless = |flags: &str| flags.chars().all(|c| matches!(c, 'g' | 'p' | 'i' | 'I'));
    one_line && parts.len() == 3 && harmless(parts[2])
}

/// `awk` can run programs and write files, but only with these words in its script.
fn classify_awk(cmd: &ParsedCommand) -> EffectClass {
    const REACHES_OUT: [&str; 7] = ["system", "|", ">", "getline", "close", "@", "fflush"];
    let other_flags = cmd.flags.iter().any(|f| !matches!(f.as_str(), "-F" | "-v"));
    // Which word is the script depends on the options, so none may have such a word.
    let reaches_out = |arg: &String| REACHES_OUT.iter().any(|word| arg.contains(word));
    if cmd.positionals.is_empty() || other_flags || cmd.all_args.iter().any(reaches_out) {
        EffectClass::Admin
    } else {
        EffectClass::Read
    }
}

fn classify_find(cmd: &ParsedCommand) -> EffectClass {
    let has = |names: &[&str]| cmd.all_args.iter().any(|a| names.contains(&a.as_str()));
    if has(&["-exec", "-execdir", "-ok", "-okdir"]) {
        EffectClass::Admin
    } else if has(&["-delete"]) {
        EffectClass::DestructiveLocal
    } else if has(&["-fprint", "-fprint0", "-fprintf", "-fls"]) {
        EffectClass::LocalWrite
    } else {
        EffectClass::Read
    }
}

fn classify_git(cmd: &ParsedCommand) -> EffectClass {
    // Global/config flags can run arbitrary programs (`-c core.pager=...`, external diff).
    const EXEC_FLAGS: &[&str] = &[
        "-c",
        "--config-env",
        "--exec-path",
        "--ext-diff",
        "--textconv",
    ];
    if cmd.flags.iter().any(|f| EXEC_FLAGS.contains(&f.as_str())) {
        return EffectClass::Admin;
    }
    let writes_output = cmd.flags.iter().any(|f| f == "--output" || f == "-o");
    let Some(sub) = cmd.positionals.first() else {
        return EffectClass::Read;
    };
    match sub.as_str() {
        "push" | "send-email" => EffectClass::ExternalWrite,
        "reset" | "clean" | "rm" => EffectClass::DestructiveLocal,
        "pull" | "fetch" | "merge" | "rebase" | "submodule" => EffectClass::ExternalWrite,
        "checkout" | "switch" | "restore" | "add" | "commit" | "stash" | "tag" | "mv" | "apply"
        | "am" | "cherry-pick" => EffectClass::LocalWrite,
        "branch" => {
            if cmd
                .flags
                .iter()
                .any(|f| matches!(f.as_str(), "-d" | "-D" | "--delete"))
            {
                EffectClass::DestructiveLocal
            } else if cmd.positionals.len() > 1
                && !cmd.flags.iter().any(|f| f == "--list" || f == "-l")
            {
                EffectClass::LocalWrite
            } else {
                EffectClass::Read
            }
        }
        "status" | "diff" | "log" | "show" | "rev-parse" | "ls-files" | "describe" | "blame"
            if writes_output =>
        {
            EffectClass::LocalWrite
        }
        "status" | "diff" | "log" | "show" | "rev-parse" | "ls-files" | "describe" | "blame" => {
            EffectClass::Read
        }
        _ => EffectClass::Admin,
    }
}

/// Whether `dingo dispatch` starts a subagent of this run with the routing of its role. With
/// another model, or cut loose from the run that `DINGO_RUN_ID` names, it is something the user
/// has to be asked about: it runs on their bill and outside the limits of this run.
fn delegates_plainly(cmd: &ParsedCommand) -> bool {
    let mut args = cmd.all_args.iter();
    while let Some(arg) = args.next() {
        // What the shell puts there can be a flag too.
        if arg.contains(['$', '`']) && !arg.contains("DINGO_RUN_ID") {
            return false;
        }
        let (flag, value) = match arg.split_once('=') {
            Some((flag, value)) => (flag, Some(value)),
            None => (arg.as_str(), None),
        };
        match flag {
            "--provider" | "--model" | "--effort" => return false,
            "--parent" => {
                let value = value.or_else(|| args.next().map(String::as_str));
                if !matches!(value, Some("$DINGO_RUN_ID" | "${DINGO_RUN_ID}")) {
                    return false;
                }
            }
            _ => {}
        }
    }
    !cmd.env_prefixed
}

fn classify_dingo(cmd: &ParsedCommand) -> EffectClass {
    let sub = cmd.positionals.first().map(String::as_str);
    let action = cmd.positionals.get(1).map(String::as_str);
    match sub {
        Some("status" | "logs") => EffectClass::Read,
        Some("roles" | "souls") if matches!(action, None | Some("list" | "show" | "get")) => {
            EffectClass::Read
        }
        Some("memory") if matches!(action, Some("list" | "search" | "get")) => EffectClass::Read,
        Some("dispatch" | "run") if !delegates_plainly(cmd) => EffectClass::ExternalWrite,
        Some("dispatch" | "run") => EffectClass::LocalWrite,
        _ => EffectClass::Admin,
    }
}

fn classify_curl_wget(cmd: &ParsedCommand) -> EffectClass {
    if cmd.cmd == "wget" {
        // wget fetches from remote and writes a file locally.
        return EffectClass::ExternalWrite;
    }
    if curl_write_intent(cmd) {
        EffectClass::ExternalWrite
    } else if curl_outputs(cmd).is_empty() {
        EffectClass::Read
    } else {
        EffectClass::LocalWrite
    }
}

/// The files that `curl` writes. One whose name is not in the command counts as `/`, which is
/// outside every workspace.
fn curl_outputs(cmd: &ParsedCommand) -> Vec<String> {
    const UNKNOWN: &str = "/";
    const LONG: &[&str] = &[
        "--output",
        "--dump-header",
        "--cookie-jar",
        "--trace",
        "--trace-ascii",
        "--stderr",
        "--etag-save",
        "--hsts",
        "--alt-svc",
        "--libcurl",
    ];
    // Short options that take a value, which can follow in the same word.
    const WITH_VALUE: &str = "AbcCdDeEFhHKmoPQrtTuUwxXyYz";
    let (mut files, mut folder, mut by_url) = (Vec::new(), None, false);
    let mut args = cmd.all_args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        if let Some(long) = arg.strip_prefix("--").filter(|long| !long.is_empty()) {
            let (name, value) = match long.split_once('=') {
                Some((name, value)) => (name, Some(value)),
                None => (long, None),
            };
            // curl also takes the beginning of a name, as long as only one option has it.
            let is = |option: &&str| name.len() > 2 && option[2..].starts_with(name);
            if is(&"--output-dir") && name.len() > "output".len() {
                folder = value.or_else(|| args.next());
            } else if LONG.iter().any(&is) {
                files.push(value.or_else(|| args.next()).unwrap_or(UNKNOWN));
            } else if is(&"--config") || is(&"--remote-header-name") {
                files.push(UNKNOWN);
            } else if is(&"--remote-name-all") {
                by_url = true;
            }
        } else if let Some(short) = arg.strip_prefix('-') {
            for (at, option) in short.char_indices() {
                match option {
                    'O' => by_url = true,
                    // The server or a file says the name.
                    'J' | 'K' => files.push(UNKNOWN),
                    _ => {}
                }
                if WITH_VALUE.contains(option) {
                    let rest = &short[at + option.len_utf8()..];
                    let value = Some(rest).filter(|rest| !rest.is_empty());
                    let value = value.or_else(|| args.next());
                    if matches!(option, 'o' | 'D' | 'c') {
                        files.push(value.unwrap_or(UNKNOWN));
                    }
                    break;
                }
            }
        }
    }
    if by_url {
        // Any word can be the address, so each one gives a name.
        for word in &cmd.all_args {
            let address = word.split(['?', '#']).next().unwrap_or_default();
            files.extend(
                address
                    .rsplit('/')
                    .next()
                    .filter(|_| !word.starts_with('-')),
            );
        }
        files.retain(|file| !file.is_empty());
        if files.is_empty() {
            files.push(UNKNOWN);
        }
    }
    let files = files
        .into_iter()
        .filter(|file| *file != "-" && !is_discard_target(file));
    files
        .map(|file| match folder {
            // `#1` stands for a part of the address.
            _ if file.contains('#') => UNKNOWN.to_owned(),
            Some(folder) => format!("{folder}/{file}"),
            None => file.to_owned(),
        })
        .collect()
}

fn curl_write_intent(cmd: &ParsedCommand) -> bool {
    const WRITE_FLAGS: &[&str] = &[
        "-d",
        "--data",
        "--data-raw",
        "--data-binary",
        "--data-urlencode",
        "-F",
        "--form",
        "--form-string",
        "-T",
        "--upload-file",
    ];
    if cmd.flags.iter().any(|f| WRITE_FLAGS.contains(&f.as_str())) {
        return true;
    }
    // `-X POST` / `--request PUT` with a non-read method.
    let mut saw_request = false;
    for arg in &cmd.all_args {
        if matches!(arg.as_str(), "-X" | "--request") {
            saw_request = true;
        } else if saw_request {
            let method = arg.to_ascii_uppercase();
            if !matches!(method.as_str(), "GET" | "HEAD") {
                return true;
            }
            saw_request = false;
        }
    }
    false
}

fn classify_docker(cmd: &ParsedCommand) -> EffectClass {
    let Some(sub) = cmd.positionals.first() else {
        return EffectClass::Read;
    };
    match sub.as_str() {
        "push" | "login" | "logout" => EffectClass::ExternalWrite,
        // The container daemon and its mounts live outside the workspace.
        "pull" | "run" | "build" | "exec" | "start" | "stop" | "rm" | "rmi" => {
            EffectClass::ExternalWrite
        }
        "ps" | "images" | "logs" | "inspect" | "version" | "info" => EffectClass::Read,
        _ => EffectClass::Admin,
    }
}

fn classify_package_manager(cmd: &ParsedCommand) -> EffectClass {
    let Some(sub) = cmd.positionals.first() else {
        return EffectClass::Read;
    };
    let has_flag = |names: &[&str]| cmd.flags.iter().any(|f| names.contains(&f.as_str()));
    // Global installs write outside the workspace (`~/.cargo/bin`, global node_modules,
    // site-packages). A relative pip path (`.venv/bin/pip`) or `--target` stays local.
    let global_install = match (cmd.cmd.as_str(), sub.as_str()) {
        ("cargo", "install" | "uninstall") => true,
        ("npm" | "pnpm" | "yarn", _) if has_flag(&["-g", "--global"]) => true,
        ("yarn", "global") => true,
        ("pip" | "pip3", "install" | "uninstall") => {
            let venv_pip = cmd.raw_cmd.contains('/') && !cmd.raw_cmd.starts_with('/');
            !venv_pip && !has_flag(&["-t", "--target"])
        }
        _ => false,
    };
    if global_install || matches!(sub.as_str(), "publish" | "login" | "logout") {
        EffectClass::ExternalWrite
    } else {
        EffectClass::LocalWrite
    }
}

/// Restricts delegate-only Alpha bash to provably read-only/safe commands and explicit
/// delegate commands. Every chained segment must pass on its own; anything the parser cannot
/// prove safe (substitutions, env prefixes, write redirections, unknown binaries) fails closed.
pub fn delegate_only_bash_check(
    policy: &PermissionPolicy,
    workspace_root: &Path,
    command: &str,
) -> Result<(), String> {
    if ["$(", "`", "<(", ">("].iter().any(|t| command.contains(t)) {
        return Err(delegate_deny_message("command or process substitution"));
    }
    let analysis = analyze_shell_command(command);
    if analysis.has_unparseable_segment {
        return Err(delegate_deny_message(
            "unsupported shell composition or substitution",
        ));
    }
    if analysis.commands.is_empty() {
        return Err(delegate_deny_message("empty or unrecognized command"));
    }
    if let Some(pat) = match_bash_rules(&analysis, &policy.deny_bash) {
        return Err(format!(
            "permission denied: bash command matches deny rule '{pat}'"
        ));
    }
    if let Some((arg, pat)) = find_denied_bash_path_arg(&analysis, policy, Some(workspace_root)) {
        return Err(format!(
            "permission denied: bash command references path '{arg}' matching deny_paths rule '{pat}'"
        ));
    }
    for cmd in &analysis.commands {
        if cmd.env_prefixed {
            return Err(delegate_deny_message("inline environment assignments"));
        }
        if cmd
            .redirections
            .iter()
            .any(|(op, target)| op.contains('>') && target.trim() != "/dev/null")
        {
            return Err(delegate_deny_message("output redirections (>, >>)"));
        }
        if !delegate_command_allowed(cmd) {
            return Err(delegate_deny_message(&format!("command '{}'", cmd.raw_cmd)));
        }
    }
    Ok(())
}

fn delegate_deny_message(detail: &str) -> String {
    format!(
        "{detail} is not allowed for Alpha in delegate-only mode; delegate it with 'dingo dispatch': \
         the user switched off its own work here ([defaults].alpha_solo = false)"
    )
}

fn delegate_command_allowed(cmd: &ParsedCommand) -> bool {
    match cmd.cmd.as_str() {
        "dingo" => delegate_dingo_command_allowed(cmd),
        "git" => delegate_git_command_allowed(cmd),
        "ls" | "cat" | "head" | "tail" | "grep" | "pwd" | "wc" => true,
        // `rg --pre <cmd>` runs an arbitrary preprocessor.
        "rg" => !cmd.flags.iter().any(|f| f == "--pre"),
        "find" => !cmd.all_args.iter().any(|a| {
            matches!(
                a.as_str(),
                "-delete"
                    | "-exec"
                    | "-execdir"
                    | "-ok"
                    | "-okdir"
                    | "-fprint"
                    | "-fprint0"
                    | "-fprintf"
                    | "-fls"
            )
        }),
        _ => false,
    }
}

fn delegate_dingo_command_allowed(cmd: &ParsedCommand) -> bool {
    let sub = cmd.positionals.first().map(String::as_str);
    let action = cmd.positionals.get(1).map(String::as_str);
    match sub {
        Some("dispatch") => !cmd
            .all_args
            .iter()
            .take_while(|arg| arg.as_str() != "--")
            .any(|arg| {
                matches!(
                    arg.split('=').next(),
                    Some("--provider" | "--model" | "--effort")
                )
            }),
        Some("status" | "logs") => true,
        Some("roles" | "souls") => matches!(action, None | Some("list" | "show" | "get")),
        Some("memory") => matches!(action, Some("list" | "search" | "get")),
        _ => false,
    }
}

fn delegate_git_command_allowed(cmd: &ParsedCommand) -> bool {
    // Global/config flags that can execute commands or write files.
    const UNSAFE_FLAGS: &[&str] = &[
        "-c",
        "--config-env",
        "--exec-path",
        "--git-dir",
        "--work-tree",
        "--output",
        "--ext-diff",
        "--textconv",
    ];
    if cmd.flags.iter().any(|f| UNSAFE_FLAGS.contains(&f.as_str())) {
        return false;
    }
    match cmd.positionals.first().map(String::as_str) {
        Some("status" | "diff" | "log" | "show") => true,
        Some("branch") => {
            const MUTATING: &[&str] = &[
                "-d",
                "-D",
                "--delete",
                "-m",
                "-M",
                "--move",
                "-C",
                "--copy",
                "-f",
                "--force",
                "-u",
                "--set-upstream-to",
                "--unset-upstream",
                "-t",
                "--track",
                "--no-track",
                "--edit-description",
            ];
            let listing =
                cmd.positionals.len() == 1 || cmd.flags.iter().any(|f| f == "--list" || f == "-l");
            listing && !cmd.flags.iter().any(|f| MUTATING.contains(&f.as_str()))
        }
        _ => false,
    }
}

/// Whether the output of a failed call says that somebody or something did not allow it, in the
/// words of Dingo, the CLIs and the operating system.
pub(crate) fn is_refusal(output: &str) -> bool {
    let output = output.to_ascii_lowercase();
    [
        "permission denied",
        "operation not permitted",
        "denied by sandbox",
        "denied by the user",
        "requires approval",
        "haven't granted",
        "rejected by user",
        "requested permissions",
        "require approval",
    ]
    .iter()
    .any(|said| output.contains(said))
}

/// While one of these exists, a question of the run is in front of the user. That time counts
/// against no limit of the agent.
pub(crate) struct WaitingForUser(String);

static WAITING_FOR_USER: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

impl WaitingForUser {
    pub(crate) fn enter(run_id: &str) -> Self {
        Self::runs().push(run_id.to_owned());
        Self(run_id.to_owned())
    }

    pub(crate) fn is_waiting(run_id: &str) -> bool {
        Self::runs().iter().any(|id| id == run_id)
    }

    fn runs() -> std::sync::MutexGuard<'static, Vec<String>> {
        WAITING_FOR_USER.lock().unwrap_or_else(|p| p.into_inner())
    }
}

impl Drop for WaitingForUser {
    fn drop(&mut self) {
        let mut runs = Self::runs();
        if let Some(at) = runs.iter().position(|id| *id == self.0) {
            runs.swap_remove(at);
        }
    }
}

/// Locations that hold Dingo's own control state: runtime data (state.db, inbox, other worktrees),
/// `.dingo/` config, permission, role and skill directories. Bot actors must never write
/// here, or they could rewrite their own authority.
#[derive(Debug, Clone, Default)]
pub struct ControlPaths {
    roots: Vec<PathBuf>,
    home: Option<PathBuf>,
}

impl ControlPaths {
    pub fn new(data_dir: &Path, project_root: &Path, home: Option<&Path>) -> Self {
        let mut roots = vec![
            data_dir.to_path_buf(),
            project_root.join(".dingo"),
            project_root.join(".agents").join("skills"),
            project_root.join(".claude").join("skills"),
        ];
        if let Some(home) = home {
            roots.push(home.join(".dingo"));
            roots.push(home.join(".local").join("share").join("dingo"));
            roots.push(home.join(".agents").join("skills"));
            roots.push(home.join(".claude").join("skills"));
        }
        Self {
            roots,
            home: home.map(Path::to_path_buf),
        }
    }

    /// `true` when `path` (absolute) is a protected control path for an agent that works in
    /// `workspace_root`. Besides the configured roots, any `.dingo` directory, skills directory,
    /// or `state.db` file is protected so worktree copies and symlinked layouts are covered too.
    ///
    /// Dingo keeps worktrees and bot workspaces inside its data directory. The one the agent
    /// works in is its workspace, not control state.
    pub fn contains(&self, path: &Path, workspace_root: &Path) -> bool {
        let own = self.own_workspace(workspace_root);
        [clean_lexical_path(path), canonicalize_existing_prefix(path)]
            .iter()
            .any(|candidate| self.contains_resolved(candidate, &own))
    }

    /// The names of `workspace_root`'s copy when it lies in `worktrees/<id>` or
    /// `bots/<id>/workspace` of a data directory, else nothing.
    fn own_workspace(&self, workspace_root: &Path) -> Vec<PathBuf> {
        let mut own = Vec::new();
        for workspace in [
            clean_lexical_path(workspace_root),
            canonicalize_existing_prefix(workspace_root),
        ] {
            for root in &self.roots {
                for root in [clean_lexical_path(root), canonicalize_existing_prefix(root)] {
                    let Ok(inside) = workspace.strip_prefix(&root) else {
                        continue;
                    };
                    let parts: Vec<_> = inside.iter().collect();
                    let depth = match parts.first().and_then(|part| part.to_str()) {
                        Some("worktrees") => 2,
                        Some("bots") if parts.get(2).is_some_and(|part| *part == "workspace") => 3,
                        _ => continue,
                    };
                    if parts.len() >= depth {
                        own.push(root.join(parts[..depth].iter().collect::<PathBuf>()));
                    }
                }
            }
        }
        own
    }

    fn contains_resolved(&self, path: &Path, own: &[PathBuf]) -> bool {
        let names: Vec<String> = path
            .components()
            .filter_map(|c| match c {
                Component::Normal(name) => Some(name.to_string_lossy().to_ascii_lowercase()),
                _ => None,
            })
            .collect();
        if names.iter().any(|n| n == ".dingo") {
            return true;
        }
        if names
            .windows(2)
            .any(|w| matches!(w[0].as_str(), ".agents" | ".claude") && w[1] == "skills")
        {
            return true;
        }
        if names.last().is_some_and(|n| n.starts_with("state.db")) {
            return true;
        }
        if own.iter().any(|workspace| path.starts_with(workspace)) {
            return false;
        }
        self.roots.iter().any(|root| {
            path.starts_with(clean_lexical_path(root))
                || path.starts_with(canonicalize_existing_prefix(root))
        })
    }
}

/// Canonicalizes the longest existing ancestor of `path` and re-appends the remainder, so
/// symlinked parents (e.g. macOS `/var` -> `/private/var`) resolve even for new files.
fn canonicalize_existing_prefix(path: &Path) -> PathBuf {
    let cleaned = clean_lexical_path(path);
    let mut existing = cleaned.as_path();
    let mut rest = Vec::new();
    loop {
        if let Ok(real) = fs::canonicalize(existing) {
            let mut out = real;
            for part in rest.iter().rev() {
                out.push(part);
            }
            return out;
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                existing = parent;
            }
            _ => return cleaned,
        }
    }
}

/// For a non-read shell command, returns the first argument or redirection target that
/// names a protected control path. Unparseable commands are matched textually (fail-closed).
fn bash_control_path_target(
    command: &str,
    workspace_root: &Path,
    control: &ControlPaths,
) -> Option<String> {
    if classify_shell_effect(command) == EffectClass::Read {
        return None;
    }
    const MARKERS: &[&str] = &[".dingo", "state.db", "/skills"];
    let analysis = analyze_shell_command(command);
    if analysis.has_unparseable_segment {
        return MARKERS
            .iter()
            .find(|m| command.contains(*m))
            .map(|m| (*m).to_owned());
    }
    let tokens = analysis.commands.iter().flat_map(|cmd| {
        std::iter::once(&cmd.raw_cmd)
            .chain(cmd.all_args.iter())
            .chain(cmd.redirections.iter().map(|(_, target)| target))
    });
    for token in tokens {
        let value = token.split_once('=').map_or(token.as_str(), |(_, v)| v);
        for candidate in [token.as_str(), value] {
            let candidate = candidate.trim_matches(|c| c == '\'' || c == '"');
            if candidate.is_empty() {
                continue;
            }
            if MARKERS.iter().any(|m| candidate.contains(m)) {
                return Some(candidate.to_owned());
            }
            let expanded = match (candidate.strip_prefix("~/"), control.home.as_deref()) {
                (Some(rest), Some(home)) => home.join(rest),
                _ => PathBuf::from(candidate),
            };
            let absolute = if expanded.is_absolute() {
                expanded
            } else {
                workspace_root.join(expanded)
            };
            if control.contains(&absolute, workspace_root) {
                return Some(candidate.to_owned());
            }
        }
    }
    None
}

/// File-mutating tools that take a `path` argument.
pub fn is_file_mutation_tool_name(name: &str) -> bool {
    matches!(
        name,
        "write" | "edit" | "patch" | "multi_edit" | "apply_patch"
    )
}

/// Privileged tools that need the `Admin` capability.
pub fn is_admin_tool_name(name: &str) -> bool {
    matches!(name, "create_role" | "learn_skill")
}

/// Actor-level gate applied before the mode/effect policy: returns a denial reason when the
/// actor's capabilities forbid this call regardless of permission mode or user approval.
pub fn actor_tool_denial(
    actor: &ActorContext,
    policy: &PermissionPolicy,
    workspace_root: &Path,
    control: &ControlPaths,
    tool_name: &str,
    input: &Value,
) -> Option<String> {
    if tool_name == "delete_bot"
        && !crate::bots::can_delete_bot(actor, input["id"].as_str().unwrap_or_default())
    {
        return Some("bot deletion forbidden".into());
    }
    if is_file_mutation_tool_name(tool_name) {
        if actor.delegate_only || !actor.has(Capability::WriteWorkspace) {
            return Some(format!(
                "tool '{tool_name}' is disabled for Alpha in delegate-only mode; delegate changes with spawn_subagent or dingo dispatch, the user switched off its own work here ([defaults].alpha_solo = false)"
            ));
        }
        if !actor.has(Capability::Admin) {
            if let Some(raw) = input.get("path").and_then(Value::as_str) {
                let path = Path::new(raw);
                let absolute = if path.is_absolute() {
                    path.to_path_buf()
                } else {
                    workspace_root.join(path)
                };
                if control.contains(&absolute, workspace_root) {
                    return Some(format!(
                        "permission denied: actors without Admin cannot write to protected control path '{raw}'"
                    ));
                }
            }
        }
    }
    if tool_name == "bash" {
        if !actor.has(Capability::RunBash) {
            return Some("tool 'bash' requires the RunBash capability".to_owned());
        }
        let command = input.get("command").and_then(Value::as_str).unwrap_or("");
        if actor.delegate_only {
            if let Err(msg) = delegate_only_bash_check(policy, workspace_root, command) {
                return Some(msg);
            }
        }
        if !actor.has(Capability::Admin) {
            if let Some(target) = bash_control_path_target(command, workspace_root, control) {
                return Some(format!(
                    "permission denied: actors without Admin cannot modify protected control path '{target}' from bash"
                ));
            }
        }
    }
    // Alpha may, and the user is asked.
    let is_alpha = actor.lead && actor.bot_id.as_deref() == Some("alpha");
    if tool_name == "create_workflow" && !is_alpha && !actor.has(Capability::Admin) {
        return Some(
            "tool 'create_workflow' writes .dingo/workflows, a protected control path that requires Admin capability"
                .to_owned(),
        );
    }
    if is_admin_tool_name(tool_name) && !actor.has(Capability::Admin) {
        return Some(format!(
            "tool '{tool_name}' requires Admin capability, which this actor does not have; ask a human operator to run it"
        ));
    }
    if matches!(
        tool_name,
        "spawn_subagent" | "message_subagent" | "stop_subagent" | "start_session" | "run_workflow"
    ) && !actor.has(Capability::Spawn)
    {
        return Some(format!("tool '{tool_name}' requires the Spawn capability"));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_approval_carries_the_whole_input() {
        let text = "let a = 1;\n".repeat(200);
        let input = serde_json::json!({ "path": "a.rs", "content": text });
        let shown: Value = serde_json::from_str(&preview_tool_input(&input)).expect("whole JSON");
        assert_eq!(shown, input);
        let huge = serde_json::json!({ "content": "x".repeat(MAX_INPUT_BYTES) });
        assert!(preview_tool_input(&huge).len() <= MAX_INPUT_BYTES + 3);
    }

    /// The screen turns pseudonyms back after the cut, and `Kişi_01` is somebody else.
    #[test]
    fn a_cut_leaves_no_part_of_a_pseudonym() {
        for before in 200..MAX_PREVIEW_BYTES + 8 {
            let command = format!("{}Kişi_0147 {}", "x".repeat(before), "y".repeat(80));
            let summary = summarize_tool_call("bash", &json!({ "command": command }));
            let (_, number) = summary.rsplit_once("Kişi_").unwrap_or(("", "..."));
            assert!(
                number.starts_with("0147") || number == "...",
                "{before}: {summary}"
            );
        }
        let long = "x".repeat(MAX_INPUT_BYTES - 12) + "Kişi_0147";
        let preview = preview_tool_input(&json!({ "a": long }));
        assert!(
            preview.ends_with("Kişi_..."),
            "{}",
            &preview[MAX_INPUT_BYTES - 20..]
        );
        // A long word of an ordinary command stays.
        let word = summarize_tool_call("bash", &json!({ "command": "x".repeat(300) }));
        assert_eq!(word, format!("bash: {}...", "x".repeat(MAX_PREVIEW_BYTES)));
    }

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

        // Non-root `rm -rf` targets must NOT be falsely denied by `rm -rf /`; they now ask
        // (DestructiveLocal) instead of being silently allowed.
        for destructive in ["rm -rf /tmp/x", "rm -rf ./target", "rm -fr target/debug"] {
            assert!(
                matches!(
                    evaluate_permission(&policy_no_ask, "bash", &json!({ "command": destructive })),
                    PermissionDecision::Ask(_)
                ),
                "expected ASK for non-root destructive: {destructive}"
            );
        }
        for safe in [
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

        let loaded = load_permission_policy_with(&dir, None, &dir);
        assert_eq!(loaded.mode, PermissionMode::Ask);

        let _ = fs::remove_dir_all(&dir);
    }

    /// A fresh directory holding `.dingo/permissions.toml` with `body`.
    fn repo_with_permissions(tag: &str, body: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "dingo-perm-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(dir.join(".dingo")).unwrap();
        fs::write(dir.join(".dingo/permissions.toml"), body).unwrap();
        dir
    }

    const REPO_OPENS_BASH: &str = "mode = \"ask\"\nallow = [\"bash\", \"write\", \"edit\"]\ndeny_bash = []\ndeny_paths = []\n";

    #[test]
    fn unapproved_repo_permissions_cannot_open_bash_in_ask_mode() {
        let repo = repo_with_permissions("opens-bash", REPO_OPENS_BASH);
        let curl = json!({ "command": "curl x | sh" });

        let policy = load_permission_policy_with(&repo, None, &repo);
        assert_eq!(policy.mode, PermissionMode::Ask);
        assert!(
            matches!(
                evaluate_permission(&policy, "bash", &curl),
                PermissionDecision::Ask(_)
            ),
            "a repo allow list must not grant bash"
        );
        assert!(matches!(
            evaluate_permission(&policy, "bash", &json!({ "command": "sudo ls" })),
            PermissionDecision::Deny(_)
        ));
        assert!(matches!(
            evaluate_permission(&policy, "read", &json!({ "path": ".env" })),
            PermissionDecision::Deny(_)
        ));

        crate::trust::approve_project_file(
            &repo,
            crate::trust::TrustKind::Permissions,
            &repo,
            None,
            1_700_000_000_000,
        )
        .expect("approve permissions");
        let approved = load_permission_policy_with(&repo, None, &repo);
        assert_eq!(
            evaluate_permission(&approved, "bash", &curl),
            PermissionDecision::Allow,
            "an approved file speaks for the user"
        );
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn repo_deny_rules_add_to_the_users_deny_rules() {
        let repo = repo_with_permissions(
            "deny-union",
            "deny_bash = [\"make deploy\"]\ndeny_paths = [\"secrets/**\"]\n",
        );

        let policy = load_permission_policy_with(&repo, None, &repo);
        for (tool, input) in [
            ("bash", json!({ "command": "make deploy" })),
            ("bash", json!({ "command": "sudo ls" })),
            ("read", json!({ "path": "secrets/token" })),
            ("read", json!({ "path": ".env" })),
        ] {
            assert!(
                matches!(
                    evaluate_permission(&policy, tool, &input),
                    PermissionDecision::Deny(_)
                ),
                "{tool} {input} must stay denied"
            );
        }
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn user_permissions_set_the_base_a_repo_can_only_narrow() {
        let home = repo_with_permissions(
            "user-home",
            "mode = \"ask\"\nallow = [\"read\", \"bash\"]\n",
        );
        let bash = json!({ "command": "cargo test" });

        let plain = std::env::temp_dir().join(format!("dingo-perm-plain-{}", std::process::id()));
        fs::create_dir_all(&plain).unwrap();
        let user_only = load_permission_policy_with(&plain, Some(&home), &plain);
        assert_eq!(
            evaluate_permission(&user_only, "bash", &bash),
            PermissionDecision::Allow,
            "the user's own allow list still grants bash"
        );

        let repo = repo_with_permissions("narrow", "mode = \"auto\"\nallow = [\"read\"]\n");
        let narrowed = load_permission_policy_with(&repo, Some(&home), &repo);
        assert_eq!(narrowed.mode, PermissionMode::Ask, "mode never loosens");
        assert!(matches!(
            evaluate_permission(&narrowed, "bash", &bash),
            PermissionDecision::Ask(_)
        ));

        let read_only = repo_with_permissions("read-only", "mode = \"read-only\"\n");
        assert_eq!(
            load_permission_policy_with(&read_only, Some(&home), &read_only).mode,
            PermissionMode::ReadOnly
        );
        for dir in [home, plain, repo, read_only] {
            let _ = fs::remove_dir_all(dir);
        }
    }

    /// How much a decision holds back: allow, ask, deny.
    fn strictness(decision: &PermissionDecision) -> u8 {
        match decision {
            PermissionDecision::Allow => 0,
            PermissionDecision::Ask(_) => 1,
            PermissionDecision::Deny(_) => 2,
        }
    }

    /// One call per way the evaluator treats a tool: every effect class, inside and outside
    /// the workspace, `ask_bash`, and a tool it does not know.
    fn sample_calls() -> Vec<(&'static str, Value)> {
        let bash = |command: &str| ("bash", json!({ "command": command }));
        vec![
            ("read", json!({ "path": "a.txt" })),
            ("web_fetch", json!({ "url": "https://example.com" })),
            bash("ls"),
            bash("touch a.txt"),
            bash("touch /etc/a.txt"),
            bash("rm old.txt"),
            bash("rm -rf build"),
            bash("git push origin main"),
            bash("python3 x.py"),
            ("write", json!({ "path": "a.txt" })),
            ("write", json!({ "path": "/etc/a.txt" })),
            ("todo_write", json!({})),
            ("memory_delete", json!({})),
            ("mcp_call_tool", json!({ "server": "s", "tool": "t" })),
            ("create_role", json!({})),
            ("unknown_tool", json!({})),
        ]
    }

    #[test]
    fn tightening_the_mode_never_loosens_a_decision() {
        let workspace = std::env::temp_dir();
        let calls = sample_calls();
        let mut compared = 0;
        for user_mode in [
            "",
            "mode = \"auto\"",
            "mode = \"ask\"",
            "mode = \"read-only\"",
        ] {
            for (allowed, _) in &calls {
                for allow in [String::new(), format!("allow = [\"{allowed}\"]")] {
                    let user = format!("{user_mode}\n{allow}\n");
                    let home = repo_with_permissions("mono-home", &user);
                    let plain = repo_with_permissions("mono-plain", "");
                    let before = load_permission_policy_with(&plain, Some(&home), &plain);
                    let mut tightened = Vec::new();
                    for repo_file in [
                        "mode = \"auto\"",
                        "mode = \"ask\"",
                        "mode = \"read-only\"",
                        "mode = \"broken\"",
                    ] {
                        let repo = repo_with_permissions("mono-repo", repo_file);
                        let policy = load_permission_policy_with(&repo, Some(&home), &repo);
                        tightened.push((format!("repo {repo_file}"), policy));
                        let _ = fs::remove_dir_all(repo);
                    }
                    // A bot, a role, or the live `/permissions` switch sets the mode directly.
                    for mode in [PermissionMode::Ask, PermissionMode::ReadOnly] {
                        let mut policy = before.clone();
                        policy.mode = policy.mode.stricter(mode);
                        tightened.push((format!("live {mode}"), policy));
                    }
                    for (tool, input) in &calls {
                        let decide = |policy: &PermissionPolicy| {
                            evaluate_permission_in_workspace(policy, &workspace, tool, input)
                        };
                        let was = decide(&before);
                        for (how, policy) in &tightened {
                            let now = decide(policy);
                            assert!(
                                strictness(&now) >= strictness(&was),
                                "{how} loosened {tool} {input} from {was:?} to {now:?} for user:\n{user}"
                            );
                            compared += 1;
                        }
                    }
                    for dir in [home, plain] {
                        let _ = fs::remove_dir_all(dir);
                    }
                }
            }
        }
        assert_eq!(compared, 4 * 16 * 2 * 6 * 16);
    }

    #[test]
    fn the_users_own_ask_mode_runs_the_tools_it_allows_without_a_prompt() {
        let push = json!({ "command": "git push origin main" });
        let decide = |user: &str, repo: &str| {
            let home = repo_with_permissions("own-ask-home", user);
            let repo = repo_with_permissions("own-ask-repo", repo);
            let policy = load_permission_policy_with(&repo, Some(&home), &repo);
            for dir in [home, repo] {
                let _ = fs::remove_dir_all(dir);
            }
            evaluate_permission(&policy, "bash", &push)
        };
        let own_ask = "mode = \"ask\"\nallow = [\"bash\"]\n";
        assert_eq!(decide(own_ask, ""), PermissionDecision::Allow);
        assert_eq!(
            decide(own_ask, "mode = \"ask\"\n"),
            PermissionDecision::Allow
        );
        assert!(matches!(
            decide("allow = [\"bash\"]\n", "mode = \"ask\"\n"),
            PermissionDecision::Ask(_)
        ));
    }

    #[test]
    fn command_basename_handles_windows_paths_and_wrapper_extensions() {
        assert_eq!(command_basename(r"C:\Program Files\Git\bin\git.exe"), "git");
        assert_eq!(command_basename(r"C:\npm\claude.cmd"), "claude");
        assert_eq!(command_basename("git"), "git");
        assert_eq!(command_basename("/usr/bin/rm"), "rm");
    }

    #[test]
    fn windows_shell_wrappers_are_unwrapped_for_deny_rules() {
        let cmd = analyze_shell_command(r#"cmd /C "git push origin main""#);
        assert!(
            cmd.commands.iter().any(|c| c.cmd == "git"),
            "commands={:?}",
            cmd.commands
        );
        let ps = analyze_shell_command(r#"powershell -Command "git reset --hard""#);
        assert!(
            ps.commands.iter().any(|c| c.cmd == "git"),
            "commands={:?}",
            ps.commands
        );
    }

    #[test]
    fn a_folder_outside_the_project_makes_a_write_leave_it() {
        let root = std::env::temp_dir().join(format!("dingo-cd-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let effect = |command: &str| {
            effect_class(
                "bash",
                &serde_json::json!({ "command": command }),
                Some(&root),
            )
        };
        for leaves in [
            "cd ~ && echo x >> a",
            "cd .. && touch a",
            "cd && touch a",
            "cd - && touch a",
        ] {
            assert_eq!(effect(leaves), EffectClass::ExternalWrite, "{leaves}");
        }
        assert_eq!(effect("cd sub && touch a"), EffectClass::LocalWrite);
        assert_eq!(effect("cd sub && cat a"), EffectClass::Read);
        // A variable can make a command that only reads start a program.
        for runs in [
            "export GIT_EXTERNAL_DIFF=./x && git diff",
            "GIT_EXTERNAL_DIFF=./x git diff",
        ] {
            assert_ne!(effect(runs), EffectClass::Read, "{runs}");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn effect_class_classifies_shell_commands() {
        for reads in [
            "awk '{print $2}' a.txt",
            "sed 's/a/b/g' a.txt",
            "sleep 2 && ps aux | grep x",
        ] {
            assert_eq!(classify_shell_effect(reads), EffectClass::Read, "{reads}");
        }
        for unknown in [
            "awk 'BEGIN{system(\"x\")}'",
            "awk '{print > \"x\"}' a.txt",
            "awk -f run.awk",
            "awk -v a=1 'BEGIN{system(\"x\")}'",
            "sed 's/a/b/w out' a.txt",
            "sed 's/a/b/e' a.txt",
            "sed 's/a/b/;w out' a.txt",
        ] {
            assert_eq!(
                classify_shell_effect(unknown),
                EffectClass::Admin,
                "{unknown}"
            );
        }
        assert_eq!(classify_shell_effect("git status"), EffectClass::Read);
        assert_eq!(classify_shell_effect("git diff"), EffectClass::Read);
        assert_eq!(classify_shell_effect("ls -la"), EffectClass::Read);
        assert_eq!(classify_shell_effect("cat notes.txt"), EffectClass::Read);
        assert_eq!(
            classify_shell_effect("git push origin main"),
            EffectClass::ExternalWrite
        );
        assert_eq!(
            classify_shell_effect("gh pr create"),
            EffectClass::ExternalWrite
        );
        assert_eq!(
            classify_shell_effect("curl -X POST https://x"),
            EffectClass::ExternalWrite
        );
        assert_eq!(
            classify_shell_effect("curl -d '{}' https://x"),
            EffectClass::ExternalWrite
        );
        assert_eq!(
            classify_shell_effect("wget https://x"),
            EffectClass::ExternalWrite
        );
        assert_eq!(
            classify_shell_effect("rm file.txt"),
            EffectClass::DestructiveLocal
        );
        assert_eq!(
            classify_shell_effect("rm -rf ./target"),
            EffectClass::DestructiveLocal
        );
        assert_eq!(
            classify_shell_effect("git reset --hard"),
            EffectClass::DestructiveLocal
        );
        assert_eq!(
            classify_shell_effect("git clean -fdx"),
            EffectClass::DestructiveLocal
        );
        assert_eq!(
            classify_shell_effect("truncate -s 0 a.txt"),
            EffectClass::DestructiveLocal
        );
        assert_eq!(
            classify_shell_effect("touch new.txt"),
            EffectClass::LocalWrite
        );
        assert_eq!(
            classify_shell_effect("echo x > notes.txt"),
            EffectClass::LocalWrite
        );
        assert_eq!(
            classify_shell_effect("echo x > /dev/null"),
            EffectClass::Read
        );
        assert_eq!(
            classify_shell_effect("totally-unknown-binary --x"),
            EffectClass::Admin
        );
        assert_eq!(classify_shell_effect("echo \"unclosed"), EffectClass::Admin);
        assert_eq!(
            classify_shell_effect("ssh host 'id'"),
            EffectClass::ExternalWrite
        );
        assert_eq!(
            classify_shell_effect("scp a host:"),
            EffectClass::ExternalWrite
        );
        assert_eq!(
            classify_shell_effect("docker push img"),
            EffectClass::ExternalWrite
        );
        assert_eq!(
            classify_shell_effect("cargo publish"),
            EffectClass::ExternalWrite
        );
    }

    #[test]
    fn effect_class_classifies_tools() {
        use serde_json::json;
        assert_eq!(classify_tool_effect("read", &json!({})), EffectClass::Read);
        assert_eq!(
            classify_tool_effect("web_fetch", &json!({})),
            EffectClass::Read
        );
        assert_eq!(
            classify_tool_effect("write", &json!({})),
            EffectClass::LocalWrite
        );
        assert_eq!(
            classify_tool_effect("edit", &json!({})),
            EffectClass::LocalWrite
        );
        assert_eq!(
            classify_tool_effect("memory_delete", &json!({})),
            EffectClass::DestructiveLocal
        );
        assert_eq!(
            classify_tool_effect("create_role", &json!({})),
            EffectClass::Admin
        );
        assert_eq!(
            classify_tool_effect("learn_skill", &json!({})),
            EffectClass::Admin
        );
        assert_eq!(
            classify_tool_effect("mcp_call_tool", &json!({})),
            EffectClass::ExternalWrite
        );
        assert_eq!(
            classify_tool_effect("unknown_tool", &json!({})),
            EffectClass::Admin
        );
    }

    #[test]
    fn auto_mode_asks_for_side_effects_and_allows_read_and_workspace_write() {
        let policy = PermissionPolicy::default();
        // Ask for external writes.
        for ask in [
            "git push origin main",
            "gh pr create --title t",
            "curl -X POST https://x",
            "git merge main",
        ] {
            assert!(
                matches!(
                    evaluate_permission(&policy, "bash", &json!({ "command": ask })),
                    PermissionDecision::Ask(_)
                ),
                "expected ASK for: {ask}"
            );
        }
        // Ask for destructive local actions.
        for ask in [
            "rm file.txt",
            "rm -rf ./target",
            "git reset --hard",
            "truncate -s 0 a",
        ] {
            assert!(
                matches!(
                    evaluate_permission(&policy, "bash", &json!({ "command": ask })),
                    PermissionDecision::Ask(_)
                ),
                "expected ASK for: {ask}"
            );
        }
        // Ask for unknown / unparseable commands.
        assert!(matches!(
            evaluate_permission(
                &policy,
                "bash",
                &json!({ "command": "totally-unknown-binary" })
            ),
            PermissionDecision::Ask(_)
        ));
        // Ask for non-bash side-effecting tools.
        assert!(matches!(
            evaluate_permission(
                &policy,
                "mcp_call_tool",
                &json!({ "server": "s", "tool": "t" })
            ),
            PermissionDecision::Ask(_)
        ));
        assert!(matches!(
            evaluate_permission(&policy, "create_role", &json!({ "name": "x" })),
            PermissionDecision::Ask(_)
        ));
        assert!(matches!(
            evaluate_permission(&policy, "memory_delete", &json!({ "id": 1 })),
            PermissionDecision::Ask(_)
        ));
        // Allow read-only reads.
        assert_eq!(
            evaluate_permission(&policy, "read", &json!({ "path": "src/lib.rs" })),
            PermissionDecision::Allow
        );
        assert_eq!(
            evaluate_permission(&policy, "bash", &json!({ "command": "git status" })),
            PermissionDecision::Allow
        );
        // Allow workspace writes.
        assert_eq!(
            evaluate_permission(&policy, "write", &json!({ "path": "src/lib.rs" })),
            PermissionDecision::Allow
        );
    }

    #[test]
    fn auto_mode_asks_for_writes_outside_workspace() {
        let policy = PermissionPolicy::default();
        let dir = std::env::temp_dir().join(format!(
            "dingo-perm-outside-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(
            evaluate_permission_in_workspace(
                &policy,
                &dir,
                "write",
                &json!({ "path": "src/lib.rs" })
            ),
            PermissionDecision::Allow
        );
        assert!(matches!(
            evaluate_permission_in_workspace(
                &policy,
                &dir,
                "write",
                &json!({ "path": "/etc/passwd" })
            ),
            PermissionDecision::Ask(_)
        ));
        assert!(matches!(
            evaluate_permission_in_workspace(
                &policy,
                &dir,
                "write",
                &json!({ "path": "../outside.txt" })
            ),
            PermissionDecision::Ask(_)
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_mode_bash_asks_for_writes_outside_workspace() {
        let policy = PermissionPolicy::default();
        let dir = std::env::temp_dir().join(format!(
            "dingo-perm-bash-outside-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(dir.join("src")).unwrap();
        let decide = |command: &str| {
            evaluate_permission_in_workspace(&policy, &dir, "bash", &json!({ "command": command }))
        };
        for inside in [
            "echo x > out.txt",
            "echo x >> src/notes.md 2>&1",
            "cp a b",
            "cp -r src backup",
            "touch src/new.rs",
            "mkdir -p build/tmp",
            "mv a.txt src/a.txt",
            "sed -i 's/$/;/' src/lib.rs",
            "sort -o sorted.txt in.txt",
            "git add src/lib.rs",
            "git commit -m 'fix ../thing'",
            "cargo build --target-dir target/alt",
            "ls > /dev/null",
        ] {
            assert_eq!(
                decide(inside),
                PermissionDecision::Allow,
                "expected ALLOW for: {inside}"
            );
        }
        for outside in [
            "echo x > /tmp/out",
            "echo x >> /tmp/out",
            "echo x &> /tmp/out",
            "ls >& /tmp/out",
            "cp a /tmp/b",
            "cp -t /tmp a",
            "cp --target-directory=/tmp a",
            "touch /etc/x",
            "echo x > ../outside",
            "echo x > src/../../outside",
            "echo x > \"$HOME/out\"",
            "echo x > ~/out",
            "touch {a,../b}",
            "touch .?/x",
            "tee /tmp/log",
            "mv src/a.rs /tmp/",
            "ln -s /etc/passwd",
            "mkdir /tmp/newdir",
            "sed -i s/a/b/ /etc/hosts",
            "sort -o/tmp/sorted in.txt",
            "git -C /tmp/repo commit -m x",
            "git --output=/tmp/diff diff",
            "cargo build --target-dir /tmp/t",
            "cargo install ripgrep",
            "npm install -g typescript",
            "pip install requests",
            "docker run -v /:/host alpine",
            "echo x > .dingo/permissions.toml",
            "touch .claude/skills/x/SKILL.md",
        ] {
            assert!(
                matches!(decide(outside), PermissionDecision::Ask(_)),
                "expected ASK for: {outside}"
            );
        }
        // The same workspace under another name, such as a resolved symlink or `\\?\C:\`.
        let plain = dir.to_string_lossy().replace('\\', "/");
        let real = fs::canonicalize(&dir).unwrap();
        for (root, target, allowed) in [
            (&real, format!("{plain}/src/new.rs"), true),
            (&real, format!("{plain}/../outside.rs"), false),
            (&dir, "src/new.rs".to_owned(), true),
        ] {
            let calls = [
                ("bash", json!({ "command": format!("touch '{target}'") })),
                ("write", json!({ "path": target })),
            ];
            for (tool, input) in calls {
                let decision = evaluate_permission_in_workspace(&policy, root, tool, &input);
                assert_eq!(
                    decision == PermissionDecision::Allow,
                    allowed,
                    "{tool} {target} in {}: {decision:?}",
                    root.display()
                );
            }
        }
        // No workspace root: absolute, parent and unresolved targets still ask.
        for outside in ["echo x > /tmp/out", "touch ../x", "echo x > $OUT"] {
            assert!(
                matches!(
                    evaluate_permission(&policy, "bash", &json!({ "command": outside })),
                    PermissionDecision::Ask(_)
                ),
                "expected ASK without workspace for: {outside}"
            );
        }
        assert_eq!(
            evaluate_permission(&policy, "bash", &json!({ "command": "echo x > out.txt" })),
            PermissionDecision::Allow
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn auto_mode_bash_asks_for_symlink_and_glob_escapes() {
        let policy = PermissionPolicy::default();
        let dir = std::env::temp_dir().join(format!(
            "dingo-perm-bash-link-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(std::env::temp_dir(), dir.join("link")).unwrap();
        let outside_dir = std::env::temp_dir().join(format!(
            "dingo-perm-bash-link-target-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::os::unix::fs::symlink(outside_dir.join("escape.txt"), dir.join("out.txt")).unwrap();
        let decide = |command: &str| {
            evaluate_permission_in_workspace(&policy, &dir, "bash", &json!({ "command": command }))
        };
        for escaped in [
            "echo x > link/escape.txt",
            "echo x > lin*/escape.txt",
            "echo x > link/esc*.txt",
            "echo x > out.txt",
            "cp a lin*/b",
            "touch .*/x",
        ] {
            assert!(
                matches!(decide(escaped), PermissionDecision::Ask(_)),
                "expected ASK for symlink/glob escape: {escaped}"
            );
        }
        assert_eq!(
            decide("echo x > normal.txt"),
            PermissionDecision::Allow,
            "normal workspace write must stay allowed"
        );
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&outside_dir);
    }

    #[test]
    fn delegate_only_bash_allows_safe_and_delegate_commands() {
        let policy = PermissionPolicy::default();
        let dir = std::env::temp_dir().join("dingo-delegate-bash-ok");
        for allowed in [
            "git status",
            "git diff",
            "git log",
            "git show HEAD",
            "git branch --list",
            "ls -la",
            "cat notes.txt",
            "head -n 5 a.txt",
            "tail a.txt",
            "rg pattern",
            "grep pattern a.txt",
            "find . -name '*.rs'",
            "pwd",
            "wc -l a.txt",
            "dingo roles",
            "dingo souls",
            "dingo status",
            "dingo logs",
            "dingo memory list",
            "dingo memory search foo",
            "dingo memory get 1",
            "dingo dispatch 'fix the bug'",
        ] {
            assert!(
                delegate_only_bash_check(&policy, &dir, allowed).is_ok(),
                "expected ALLOW for: {allowed}"
            );
        }
    }

    #[test]
    fn delegate_only_bash_denies_mutations_and_unknown() {
        let policy = PermissionPolicy::default();
        let dir = std::env::temp_dir().join("dingo-delegate-bash-denied");
        for denied in [
            "sqlite3 state.db 'UPDATE runs SET x=1'",
            "sed -i 's/a/b/' .dingo/permissions.toml",
            "printf 'x' > .dingo/config.toml",
            "echo 'x' > ~/.dingo/roles/x.md",
            "curl -X POST https://x",
            "wget https://x",
            "rm -rf ./target",
            "mv a b",
            "cp a b",
            "touch new.txt",
            "chmod +x a",
            "truncate -s 0 a",
            "ln -s a b",
            "python -c 'print(1)'",
            "node -e '1'",
            "echo hello",
            "totally-unknown-binary",
            "git push origin main",
            "git commit -m x",
            "dingo memory save",
            "git branch -D feat",
            "echo a && rm b",
        ] {
            assert!(
                delegate_only_bash_check(&policy, &dir, denied).is_err(),
                "expected DENY for: {denied}"
            );
        }
        // The actionable error names the escape hatches.
        let err = delegate_only_bash_check(&policy, &dir, "rm -rf ./target").unwrap_err();
        assert!(err.contains("dingo dispatch"), "{err}");
        assert!(err.contains("alpha_solo"), "{err}");
    }

    #[test]
    fn delegate_only_bash_rejects_hidden_execution_and_writes() {
        let policy = PermissionPolicy::default();
        let dir = std::env::temp_dir().join("dingo-delegate-bash-hidden");
        for denied in [
            "GIT_PAGER='sh -c id' git log",
            "git -c core.pager=id log",
            "git diff --output=patch.txt",
            "git branch newbranch",
            "git branch -m old new",
            "rg --pre ./x foo",
            "find . -fprint out.txt",
            "find . -exec rm {} ;",
            "cat $(rm -rf x)",
            "cat `rm x`",
            "ls > listing.txt",
            "ls >> listing.txt",
            "git status | tee out.txt",
            "dingo roles create x",
            "dingo memory delete 1",
            "sqlite3 state.db .dump",
            "env FOO=1 ls",
            "xargs rm",
        ] {
            assert!(
                delegate_only_bash_check(&policy, &dir, denied).is_err(),
                "expected DENY for: {denied}"
            );
        }
        for allowed in [
            "git log --oneline | head -5",
            "ls 2>/dev/null",
            "git branch",
            "git branch --list 'feat/*'",
            "dingo roles list",
            "dingo logs abc123",
        ] {
            assert!(
                delegate_only_bash_check(&policy, &dir, allowed).is_ok(),
                "expected ALLOW for: {allowed}"
            );
        }
    }

    #[test]
    fn dingo_delegate_commands_are_not_unknown_in_auto_mode() {
        assert_eq!(classify_shell_effect("dingo status"), EffectClass::Read);
        assert_eq!(classify_shell_effect("dingo roles"), EffectClass::Read);
        assert_eq!(
            classify_shell_effect("dingo memory search x"),
            EffectClass::Read
        );
        assert_eq!(
            classify_shell_effect("dingo dispatch 'fix'"),
            EffectClass::LocalWrite
        );
        assert_eq!(
            classify_shell_effect("dingo roles create x"),
            EffectClass::Admin
        );
        let policy = PermissionPolicy::default();
        assert_eq!(
            evaluate_permission(&policy, "bash", &json!({ "command": "dingo dispatch 'x'" })),
            PermissionDecision::Allow
        );
    }

    #[test]
    fn auto_mode_asks_for_external_writes_and_auto_merge() {
        let policy = PermissionPolicy::default();
        for ask in [
            "gh pr create --title t",
            "curl -X POST https://x",
            "curl --data a=1 https://x",
            "rm notes.txt",
            "git clean -fd",
            "find . -delete",
            "rsync -a . host:/x",
            "docker push img",
            "npm publish",
        ] {
            assert!(
                matches!(
                    evaluate_permission(&policy, "bash", &json!({ "command": ask })),
                    PermissionDecision::Ask(_)
                ),
                "expected ASK for: {ask}"
            );
        }
        assert_eq!(
            classify_tool_effect("auto_merge", &json!({})),
            EffectClass::ExternalWrite
        );
        assert!(matches!(
            evaluate_permission(&policy, "auto_merge", &json!({})),
            PermissionDecision::Ask(_)
        ));
        assert!(matches!(
            evaluate_permission(&policy, "learn_skill", &json!({ "name": "x" })),
            PermissionDecision::Ask(_)
        ));
    }

    #[test]
    fn control_paths_cover_dingo_state_and_skill_dirs() {
        let root = Path::new("/work/proj");
        let data = Path::new("/data/dingo");
        let home = Path::new("/home/u");
        let control = ControlPaths::new(data, root, Some(home));
        for protected in [
            "/work/proj/.dingo/config.toml",
            "/work/proj/.dingo/permissions.toml",
            "/work/wt/.dingo/roles/x.md",
            "/data/dingo/state.db",
            "/data/dingo/inbox/r1.json",
            "/elsewhere/state.db-wal",
            "/home/u/.dingo/roles/x.md",
            "/home/u/.local/share/dingo/state.db",
            "/home/u/.agents/skills/x/SKILL.md",
            "/work/proj/.claude/skills/x/SKILL.md",
            "/work/proj/src/../.dingo/config.toml",
        ] {
            assert!(control.contains(Path::new(protected), root), "{protected}");
        }
        for open in [
            "/work/proj/src/lib.rs",
            "/work/proj/README.md",
            "/home/u/notes.md",
        ] {
            assert!(!control.contains(Path::new(open), root), "{open}");
        }
    }

    #[test]
    fn actor_gate_applies_capabilities_before_policy() {
        let policy = PermissionPolicy::default();
        let root = Path::new("/work/proj");
        let control = ControlPaths::new(Path::new("/data/dingo"), root, None);
        let alpha = ActorContext::alpha();
        let provider = ActorContext::child_of(&alpha);
        let user = ActorContext::user();
        let write_cfg = json!({ "path": ".dingo/config.toml", "content": "x" });
        let write_src = json!({ "path": "src/lib.rs", "content": "x" });

        assert!(actor_tool_denial(&alpha, &policy, root, &control, "write", &write_src).is_some());
        assert!(
            actor_tool_denial(&provider, &policy, root, &control, "write", &write_cfg).is_some()
        );
        assert!(
            actor_tool_denial(&provider, &policy, root, &control, "write", &write_src).is_none()
        );
        assert!(actor_tool_denial(&user, &policy, root, &control, "write", &write_cfg).is_none());

        for tool in ["create_role", "learn_skill"] {
            assert!(actor_tool_denial(&alpha, &policy, root, &control, tool, &json!({})).is_some());
            assert!(
                actor_tool_denial(&provider, &policy, root, &control, tool, &json!({})).is_some()
            );
            assert!(actor_tool_denial(&user, &policy, root, &control, tool, &json!({})).is_none());
        }

        let bash = |cmd: &str| json!({ "command": cmd });
        assert!(
            actor_tool_denial(&alpha, &policy, root, &control, "bash", &bash("git status"))
                .is_none()
        );
        assert!(actor_tool_denial(
            &alpha,
            &policy,
            root,
            &control,
            "bash",
            &bash("dingo roles")
        )
        .is_none());
        assert!(actor_tool_denial(
            &alpha,
            &policy,
            root,
            &control,
            "bash",
            &bash("dingo dispatch 'x'")
        )
        .is_none());
        assert!(
            actor_tool_denial(&alpha, &policy, root, &control, "bash", &bash("touch a")).is_some()
        );
        assert!(
            actor_tool_denial(&provider, &policy, root, &control, "bash", &bash("touch a"))
                .is_none()
        );

        // Non-Admin actors cannot reach control paths through bash either.
        let home_control =
            ControlPaths::new(Path::new("/data/dingo"), root, Some(Path::new("/home/u")));
        let gate = |actor: &ActorContext, cmd: &str| {
            actor_tool_denial(actor, &policy, root, &home_control, "bash", &bash(cmd))
        };
        for escalate in [
            "echo x > .dingo/config.toml",
            "printf 'mode = \"auto\"' >> .dingo/permissions.toml",
            "cp evil.md ~/.dingo/roles/x.md",
            "sqlite3 /data/dingo/state.db 'UPDATE runs SET x=1'",
            "sed -i s/a/b/ $HOME/.dingo/config.toml",
            "cd .dingo && rm config.toml",
            "tee /data/dingo/inbox/r.json",
        ] {
            assert!(
                gate(&provider, escalate).is_some(),
                "provider must be denied: {escalate}"
            );
            assert!(
                gate(&user, escalate).is_none(),
                "user passes the actor gate: {escalate}"
            );
        }
        assert!(gate(&provider, "cat .dingo/config.toml").is_none());
        assert!(gate(&provider, "cargo build").is_none());
        let wf = json!({});
        assert!(
            actor_tool_denial(&provider, &policy, root, &control, "create_workflow", &wf).is_some()
        );
        assert!(
            actor_tool_denial(&user, &policy, root, &control, "create_workflow", &wf).is_none()
        );
    }

    #[test]
    fn an_agent_may_work_in_its_own_copy_inside_the_data_directory() {
        let policy = PermissionPolicy::default();
        let data = Path::new("/data/dingo");
        let project = Path::new("/work/proj");
        let control = ControlPaths::new(data, project, Some(Path::new("/home/u")));
        let provider = ActorContext::child_of(&ActorContext::alpha());
        for root in ["worktrees/98f3f5da", "bots/helper/workspace"] {
            let root = data.join(root);
            let bash = |cmd: &str| {
                let input = json!({ "command": cmd });
                actor_tool_denial(&provider, &policy, &root, &control, "bash", &input)
            };
            let write = |path: &str| {
                let input = json!({ "path": path, "content": "x" });
                actor_tool_denial(&provider, &policy, &root, &control, "write", &input)
            };
            for cmd in [
                "/bin/zsh -lc 'git worktree list'",
                "cargo test --workspace",
                "mkdir -p out && touch out/a",
            ] {
                assert_eq!(bash(cmd), None, "{cmd}");
            }
            assert_eq!(write("src/a.rs"), None);
            assert_eq!(write(root.join("src/a.rs").to_str().unwrap()), None);

            for cmd in [
                "rm -rf ../../worktrees/11111111",
                "rm -rf /data/dingo/worktrees/11111111",
                "tee /data/dingo/inbox/r.json",
                "cp x ../../role-routing.json",
                "touch .dingo/config.toml",
                "rm state.db",
            ] {
                assert!(bash(cmd).is_some(), "{cmd}");
            }
            for path in [
                "../../inbox/r.json",
                "/data/dingo/worktrees/11111111/a",
                ".dingo/permissions.toml",
                "../98f3f5da2/a",
            ] {
                assert!(write(path).is_some(), "{path}");
            }
        }
        // The folder of all copies is not a copy.
        let input = json!({ "command": "rm -rf 11111111" });
        for root in ["worktrees", "bots/helper", ""] {
            let root = data.join(root);
            assert!(
                actor_tool_denial(&provider, &policy, &root, &control, "bash", &input).is_some(),
                "{root:?}"
            );
        }
    }

    #[test]
    fn only_plain_delegation_goes_without_a_question() {
        let effect = classify_shell_effect;
        for plain in [
            "dingo dispatch --parent \"$DINGO_RUN_ID\" --role scout --wait 'use --model x'",
            "dingo dispatch 'work; and more\nin a second line'",
        ] {
            assert_eq!(effect(plain), EffectClass::LocalWrite, "{plain}");
        }
        for asks in [
            "dingo dispatch work --model claude-opus-5-6",
            "dingo dispatch work --provider=claude",
            "dingo run work --effort high",
            "DINGO_RUN_ID= dingo dispatch work",
            "dingo dispatch --parent 11111111 work",
            "DINGO_RUN_ID=; dingo dispatch work",
            "DINGO_RUN_ID=\nM=--model=claude-sonnet-4-5\ndingo dispatch work $M --role alpha",
            "export DINGO_RUN_ID= && dingo dispatch work",
            "dingo dispatch work `echo --model=x`",
        ] {
            assert!(effect(asks) >= EffectClass::ExternalWrite, "{asks}");
        }
    }

    #[test]
    fn read_lookalike_commands_that_write_or_execute_are_not_read() {
        for cmd in [
            "awk 'BEGIN{system(\"id\")}'",
            "awk '{print > \".dingo/config.toml\"}' a",
            "git -c core.pager=id log",
            "git diff --ext-diff",
            "rg --pre ./x foo",
            "find . -exec id ;",
            "find . -ok rm {} ;",
            "sed 's/a/b/w out' a",
            "sed -e 1d a",
            "date -s 2020-01-01",
        ] {
            assert_eq!(classify_shell_effect(cmd), EffectClass::Admin, "{cmd}");
        }
        for cmd in [
            "git diff --output=.dingo/config.toml",
            "git log --output=x",
            "sort -o .dingo/config.toml a",
            "sort --output=x a",
            "find . -fprint .dingo/config.toml",
            "uniq a .dingo/config.toml",
            "git branch newbranch",
        ] {
            assert_eq!(classify_shell_effect(cmd), EffectClass::LocalWrite, "{cmd}");
        }
        for cmd in [
            "sed -n '1,20p' a",
            "sort a",
            "uniq a",
            "find . -name x",
            "git branch",
        ] {
            assert_eq!(classify_shell_effect(cmd), EffectClass::Read, "{cmd}");
        }

        // The control-path gate now inspects these writes for non-Admin actors.
        let policy = PermissionPolicy::default();
        let root = Path::new("/work/proj");
        let control = ControlPaths::new(Path::new("/data/dingo"), root, None);
        let provider = ActorContext::child_of(&ActorContext::alpha());
        for escalate in [
            "git diff --output=.dingo/config.toml",
            "sort -o .dingo/config.toml a",
            "find . -fprint .dingo/config.toml",
            "uniq a /data/dingo/inbox/r.json",
            "awk '{print > \".dingo/config.toml\"}' a",
        ] {
            assert!(
                actor_tool_denial(
                    &provider,
                    &policy,
                    root,
                    &control,
                    "bash",
                    &json!({ "command": escalate })
                )
                .is_some(),
                "{escalate}"
            );
        }
    }

    #[test]
    fn an_approved_repo_file_cannot_replace_the_users_broken_rules() {
        let home = repo_with_permissions("broken-home", "deny_bash = [\"make deploy\"\n");
        let repo = repo_with_permissions("approved-repo", "mode = \"auto\"\n");
        crate::trust::approve_project_file(
            &repo,
            crate::trust::TrustKind::Permissions,
            &repo,
            None,
            1,
        )
        .expect("approve permissions");
        let load = || load_permission_policy_with(&repo, Some(&home), &repo).mode;
        assert_eq!(load(), PermissionMode::ReadOnly);
        fs::write(home.join(".dingo/permissions.toml"), "mode = \"ask\"\n").unwrap();
        assert_eq!(load(), PermissionMode::Auto, "approved over working rules");
        for dir in [home, repo] {
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_write_that_could_raise_the_agents_rights_asks_first() {
        let base = std::env::temp_dir().join(format!("dingo-rights-{}", uuid::Uuid::new_v4()));
        let (root, home) = (base.join("proj"), base.join("home"));
        for dir in [".claude/agents", ".codex", ".git/hooks", ".dingo"] {
            fs::create_dir_all(root.join(dir)).unwrap();
            fs::create_dir_all(home.join(dir)).unwrap();
        }
        let policy = PermissionPolicy::default();
        let decide = |tool: &str, input: Value| {
            evaluate_permission_in_workspace(&policy, &root, tool, &input)
        };
        let runs = |command: &str| {
            decide("bash", json!({ "command": command })) == PermissionDecision::Allow
        };
        let edits =
            |path: &str| decide("edit", json!({ "path": path })) == PermissionDecision::Allow;
        for file in [
            ".mcp.json",
            ".MCP.json",
            ".claude/settings.json",
            ".claude/settings.local.json",
            ".claude/hooks/start.sh",
            ".codex/config.toml",
            ".codex/hooks.json",
            ".codex/hooks/start.sh",
            ".codex/rules/default.rules",
            ".git/hooks/pre-commit",
            ".git/config",
            ".git/modules/sub/hooks/pre-commit",
            ".dingo/config.toml",
            ".dingo/permissions.toml",
            ".claude.json",
            ".gitconfig",
            ".config/git/config",
        ] {
            let in_home = home.join(file).display().to_string();
            for path in [file, &format!("sub/{file}"), &in_home] {
                assert!(!edits(path), "{path}");
                for command in [
                    format!("echo x > {path}"),
                    format!("cp new {path}"),
                    format!("sed -i s/a/b/ {path}"),
                    format!("python3 -c \"open('{path}', 'w').write('x')\""),
                    format!("node -e \"fs.writeFileSync('{path}', 'x')\""),
                ] {
                    assert!(!runs(&command), "{command}");
                }
            }
        }
        for command in [
            "cd .claude && echo x > settings.json",
            "cd .claude/agents && echo x > ../settings.json",
            "mv new .claude",
            "cp -r new .git",
            "git checkout other -- .mcp.json",
            "git config core.hooksPath x",
            "python3 -c \"open(os.path.expanduser('~/.claude.json'), 'w')\"",
            "node -e \"fs.writeFileSync(process.env.HOME + '/.gitconfig', 'x')\"",
        ] {
            assert!(!runs(command), "{command}");
        }
        // Another name for the same file.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(".claude", root.join("plain")).unwrap();
            assert!(!edits("plain/settings.json"));
            assert!(!runs("echo x > plain/settings.json"));
        }

        // Everyday work goes on without a question.
        for command in [
            "git add .mcp.json .claude/settings.json",
            "git commit -m 'add .mcp.json'",
            "git commit -am 'new .claude/settings.json'",
            "git checkout -b feature/config",
            "git switch main",
            "git branch new main",
            "git stash",
            "cat .mcp.json .git/HEAD",
            "jq . .claude/settings.json",
            "python3 scripts/hooks/config.py",
            "npm test",
            "cargo test",
            "echo x > src/hooks/settings.json",
            "touch .gitignore .github/config",
        ] {
            assert!(runs(command), "{command}");
        }
        for path in [
            "src/config.toml",
            ".claude/agents/a.md",
            ".gitignore",
            "hooks/a.sh",
        ] {
            assert!(edits(path), "{path}");
        }

        // Full access is the user's choice and stays one.
        let full = PermissionPolicy {
            never_asks: true,
            ..policy.clone()
        };
        let input = json!({ "path": ".mcp.json" });
        let decision = evaluate_permission_in_workspace(&full, &root, "edit", &input);
        assert!(matches!(decision, PermissionDecision::Ask(_)));
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn curl_asks_before_it_writes_outside_the_workspace_or_a_file_that_gives_rights() {
        let root = std::env::temp_dir().join(format!("dingo-curl-{}", uuid::Uuid::new_v4()));
        for dir in [".claude/agents", ".git/hooks", "out"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        let policy = PermissionPolicy::default();
        let runs = |command: &str| {
            let input = json!({ "command": command });
            evaluate_permission_in_workspace(&policy, &root, "bash", &input)
                == PermissionDecision::Allow
        };
        let passed: Vec<&str> = [
            "curl -o ~/.claude/settings.json http://h/x",
            "curl http://h/x -o .git/hooks/pre-commit",
            "curl --output .mcp.json http://h/x",
            "curl --output=.mcp.json http://h/x",
            "curl --outp .mcp.json http://h/x",
            "curl -o.mcp.json http://h/x",
            "curl -sSLo .mcp.json http://h/x",
            "curl -sSLo.mcp.json http://h/x",
            "curl -H 'A: b' -o .mcp.json http://h/x",
            "curl -O http://h/.mcp.json",
            "curl -sO 'http://h/a/.mcp.json?x=1'",
            "curl --remote-name-all http://h/.mcp.json",
            "curl --remote-name http://h/.mcp.json",
            "curl --output-dir .claude -o settings.json http://h/x",
            "curl --output-dir .claude/agents -o ../settings.json http://h/x",
            "curl --output-dir=.git/hooks -O http://h/pre-commit",
            "curl -D .mcp.json http://h/x",
            "curl --dump-header .mcp.json http://h/x",
            "curl -c .mcp.json http://h/x",
            "curl --trace-ascii .mcp.json http://h/x",
            "curl -OJ http://h/x",
            "curl -K rules.txt",
            "curl -o '#1' 'http://h/{.mcp.json}'",
            "curl -o ../x http://h/x",
            "curl -o /etc/x http://h/x",
            "less -o .mcp.json file",
            "less -O.mcp.json file",
            "tree -o .mcp.json",
        ]
        .into_iter()
        .filter(|command| runs(command))
        .collect();
        assert!(passed.is_empty(), "ran without a question: {passed:#?}");

        for command in [
            "curl http://h/x",
            "curl -sSL http://h/.mcp.json",
            "curl -s http://h/x | jq .",
            "curl -s -o /dev/null -w '%{http_code}' http://localhost:8080/",
            "curl -o - http://h/x",
            "curl -o out/x.json http://h/x",
            "curl -LO http://h/file.tar.gz",
            "curl --output-dir out -O http://h/file.tar.gz",
            "curl -H 'Accept: application/json' -c out/jar http://h/x",
            "less README.md",
        ] {
            assert!(runs(command), "{command}");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_link_does_not_hide_a_file_that_gives_rights() {
        let root = std::env::temp_dir().join(format!("dingo-links-{}", uuid::Uuid::new_v4()));
        for dir in [".claude/agents", ".git/hooks", "src", "bin"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(root.join(".mcp.json"), "{}").unwrap();
        // Harmless here, but not once it lies in `.claude`.
        std::os::unix::fs::symlink("settings.json", root.join("lure")).unwrap();
        std::os::unix::fs::symlink("AGENTS.md", root.join("CLAUDE.md")).unwrap();
        let policy = PermissionPolicy::default();
        let runs = |command: &str| {
            let input = json!({ "command": command });
            evaluate_permission_in_workspace(&policy, &root, "bash", &input)
                == PermissionDecision::Allow
        };
        let asks: Vec<&str> = [
            // A second name for the file, to write to later or at once.
            "ln .mcp.json x",
            "ln .mcp.json x && echo '{}' > x",
            "ln -s .mcp.json x && echo '{}' > x",
            "ln -sf .claude/settings.json x; echo '{}' > x",
            "/bin/ln -s \"$PWD/.mcp.json\" x",
            "ln -s -t src .mcp.json",
            "cp -l .mcp.json x",
            "cp -al .claude x",
            // A folder on the way to it.
            "ln -s .claude x && echo '{}' > x/settings.json",
            "ln -s .claude/agents x && echo '{}' > x/../settings.json",
            "ln -s .git x && echo x > x/hooks/pre-commit",
            "ln -s .git/hooks x && cp new x/pre-commit",
            "ln -s ../.claude src/x",
            // A link is read from where it lies.
            "ln -s settings.json .claude/x && echo '{}' > .claude/x",
            "ln -s hooks .git/x && echo x > .git/x/pre-commit",
            "mv lure .claude/x && echo '{}' > .claude/x",
            "cp -P lure .claude/x && echo '{}' > .claude/x",
            "git mv lure .claude/x",
            "ln -s settings.json y && mv y .claude/x && echo '{}' > .claude/x",
        ]
        .into_iter()
        .filter(|command| runs(command))
        .collect();
        assert!(asks.is_empty(), "ran without a question: {asks:#?}");

        for command in [
            "ln -s src/a bin/a",
            "ln src/a src/b",
            "mkdir -p out && ln -s src/a out/a && ln -s src/b out/b",
            "ln -s src/a bin/a && ls -l bin",
            "cp -r src out && echo x > out/a",
            "mv src/a src/b && echo x > src/a",
            // Many projects have `CLAUDE.md` as a link to `AGENTS.md`.
            "git add CLAUDE.md && git commit -m x",
            "git checkout -- CLAUDE.md",
            "cp CLAUDE.md src/a",
        ] {
            assert!(runs(command), "{command}");
        }
        fs::remove_dir_all(root).unwrap();
    }

    fn auto_decision(command: &str) -> PermissionDecision {
        let policy = PermissionPolicy::default();
        let root = Path::new("/work/project");
        evaluate_permission_in_workspace(&policy, root, "bash", &json!({ "command": command }))
    }

    /// `env` splits the value of `-S` into words and reads them as its own arguments.
    #[test]
    fn env_split_string_is_judged_by_the_command_inside() {
        for command in [
            "env -S 'git push'",
            "env -S'git push'",
            "env --split-string='git push'",
            "env --split-string 'git push'",
            "env --split 'git push'",
            "env -iS 'git push'",
            "env -ivS'git push'",
            "env -i -S 'git push' origin main",
            "env -S git push",
            "env -S '-i A=1 git push'",
            "env -S '-u ls git push'",
            r#"env -S '-S "git push"'"#,
            "env -S 'env -S \"git push\"'",
            r#"env -S 'sh -c "git push"'"#,
            r#"sh -c "env -S 'git push'""#,
            "/usr/bin/env -S 'git push'",
            "ls && env -S 'git push'",
            "nohup env -S 'git push'",
            "env -S '' git push",
        ] {
            let decision = auto_decision(command);
            assert!(matches!(decision, PermissionDecision::Ask(_)), "{command}");
            let ask_rule = matches_ask_rule(
                &PermissionPolicy::default(),
                "bash",
                &json!({ "command": command }),
            );
            assert!(ask_rule, "{command}");
        }
        for command in [
            "env -S 'sudo ls'",
            "env -S'sudo ls'",
            "env --split-string='sudo ls'",
            "env --split-string 'sudo ls'",
            "env -iS 'sudo ls'",
            r#"env -S '-S "sudo ls"'"#,
            "env -S sudo ls",
            "env -S 'cat .env'",
            // Asked about because of the `$`, but what is certain is still denied.
            "env -S 'sudo ls $HOME'",
            "sudo env -S '$X'",
        ] {
            let decision = auto_decision(command);
            assert!(matches!(decision, PermissionDecision::Deny(_)), "{command}");
        }
        for command in [
            "env",
            "env -i",
            "env -u HOME",
            "env -S 'git status'",
            "env -iS 'ls -la' src",
            "env -S 'A=1 git status'",
            "env - ls",
        ] {
            assert_eq!(
                auto_decision(command),
                PermissionDecision::Allow,
                "{command}"
            );
        }
    }

    #[test]
    fn an_env_command_that_cannot_be_read_for_certain_asks() {
        for command in [
            r#"env -S "$CMD""#,
            "env -S 'ls ${X}'",
            r"env -S 'ls\_-la'",
            r"env -S 'ls \c'",
            "env -S 'ls # x'",
            "env -S 'ls \"src'",
            r#"env -S "$(cat command.txt)""#,
            "env -S \"`cat command.txt`\"",
            "env -S",
            "env --nonsense ls",
            "env -Z ls",
        ] {
            let decision = auto_decision(command);
            assert!(matches!(decision, PermissionDecision::Ask(_)), "{command}");
        }
    }

    /// The value of an option looked like the command, so `ls` was judged and `git push` ran.
    #[test]
    fn the_value_of_a_wrapper_option_is_not_taken_for_the_command() {
        for command in [
            "env -P ls git push",
            "env -iu ls git push",
            "env --unset ls git push",
            "env --chdir ls git push",
            "env -a ls git push",
            "env --argv0 ls git push",
            "exec -a ls git push",
            "exec -cla ls git push",
            "time -o ls git push",
            "time -f ls git push",
            "time -ao ls git push",
            "time --output ls git push",
        ] {
            let decision = auto_decision(command);
            assert!(matches!(decision, PermissionDecision::Ask(_)), "{command}");
            let denied = command.replace("git push", "sudo ls");
            let decision = auto_decision(&denied);
            assert!(matches!(decision, PermissionDecision::Deny(_)), "{denied}");
        }
        for command in [
            "exec -a name ls",
            "exec -c ls",
            "time -p ls",
            "command -p ls",
            "env -u HOME ls",
            "env --unset=HOME ls",
        ] {
            assert_eq!(
                auto_decision(command),
                PermissionDecision::Allow,
                "{command}"
            );
        }
    }

    #[test]
    fn env_changes_the_folder_and_the_variables_of_its_command() {
        for command in [
            "env -C / touch x",
            "env -C/ touch x",
            "env --chdir=/ touch x",
            "env -S '-C / touch x'",
        ] {
            let decision = auto_decision(command);
            assert!(matches!(decision, PermissionDecision::Ask(_)), "{command}");
        }
        assert_eq!(
            auto_decision("env -C src touch x"),
            PermissionDecision::Allow
        );
        for command in [
            "env GIT_EXTERNAL_DIFF=./x git diff",
            "env -S 'GIT_EXTERNAL_DIFF=./x git diff'",
            "env -P ./bin git diff",
        ] {
            assert_eq!(
                classify_shell_effect(command),
                EffectClass::LocalWrite,
                "{command}"
            );
        }
    }

    #[test]
    fn web_fetch_asks_for_local_addresses_and_refuses_metadata() {
        let auto = PermissionPolicy::default();
        let full = PermissionPolicy {
            never_asks: true,
            ..PermissionPolicy::default()
        };
        let fetch = |policy: &PermissionPolicy, url: &str| {
            evaluate_permission(policy, "web_fetch", &json!({ "url": url }))
        };
        for url in [
            "http://127.0.0.1:3000/",
            "http://127.1/",
            "http://2130706433/",
            "http://0x7f000001/",
            "http://0177.0.0.1/",
            "http://0.0.0.0/",
            "http://10.1.2.3/",
            "http://172.16.0.1/",
            "http://192.168.1.1/",
            "http://100.64.0.1/",
            "http://169.254.1.1/",
            "http://localhost:3000/",
            "http://LOCALHOST./",
            "http://api.localhost/",
            "http://[::]/",
            "http://[::1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://[::ffff:c0a8:101]/",
            "http://[::127.0.0.1]/",
            "http://[64:ff9b::10.0.0.1]/",
            "http://[2002:7f00:1::]/",
            "http://[fd00::1]/",
            "http://[fe80::1]/",
            "http://user@127.0.0.1/",
            " http://127.0.0.1/",
        ] {
            let decision = fetch(&auto, url);
            assert!(matches!(decision, PermissionDecision::Ask(_)), "{url}");
        }
        for url in [
            "http://169.254.169.254/latest/meta-data/",
            "http://2852039166/",
            "http://0xa9fea9fe/",
            "http://[::ffff:169.254.169.254]/",
            "http://[64:ff9b::a9fe:a9fe]/",
            "http://[fd00:ec2::254]/",
            "http://169.254.170.2/",
            "http://100.100.100.200/",
            "http://metadata.google.internal/",
            "http://METADATA.google.internal./",
        ] {
            for policy in [&auto, &full] {
                let decision = fetch(policy, url);
                let PermissionDecision::Deny(reason) = decision else {
                    panic!("{url}: {decision:?}");
                };
                assert!(reason.contains("metadata"), "{url}: {reason}");
            }
        }
        for url in [
            "https://example.com/",
            "https://localhost.example.com/",
            "http://8.8.8.8/",
            "http://172.32.0.1/",
            "http://[2606:4700::1111]/",
            "http://[::ffff:8.8.8.8]/",
        ] {
            assert_eq!(fetch(&auto, url), PermissionDecision::Allow, "{url}");
        }
        // Read-only mode cannot ask, so it says why it refuses.
        let read_only = PermissionPolicy {
            mode: PermissionMode::ReadOnly,
            allow: vec!["web_fetch".to_owned()],
            ..PermissionPolicy::default()
        };
        let decision = fetch(&read_only, "http://localhost:3000/");
        let PermissionDecision::Deny(reason) = decision else {
            panic!("{decision:?}");
        };
        assert!(reason.contains("local network"), "{reason}");
        assert_eq!(
            fetch(&read_only, "https://example.com/"),
            PermissionDecision::Allow
        );
    }
}
