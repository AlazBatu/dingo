//! Project configuration (`.dingo/config.toml`) and runtime data path resolution.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::adapter::CliKind;
use crate::sandbox::{SandboxMode, SandboxNetwork};

const DEFAULT_WORKER_ROLE: &str = r#"---
name: worker
description: Implements the assigned task cleanly inside the workspace and ensures tests pass.
---

You are the Worker agent. Make focused, minimal changes that satisfy the prompt and verify your edits with tests before finishing.
"#;

const DEFAULT_REVIEWER_ROLE: &str = r#"---
name: reviewer
description: Independently reviews diffs and verification results before merge.
---

You are the Reviewer agent. Inspect the changes for correctness, edge cases, regressions, and adherence to project conventions.
"#;

/// Errors returned when loading configuration or resolving runtime directories.
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("I/O error while accessing configuration: {0}")]
    Io(#[from] std::io::Error),

    #[error("project already initialized at {0} (pass --force to overwrite)")]
    AlreadyInitialized(PathBuf),

    #[error("failed to parse TOML configuration: {0}")]
    TomlParse(#[from] toml::de::Error),

    #[error("cannot resolve runtime data directory: neither DINGO_HOME nor HOME is set")]
    MissingHomeDir,

    #[error("invalid role name '{0}': use ASCII letters, digits, '-' or '_'")]
    InvalidRoleName(String),
}

const MAX_PROJECT_CONTEXT_BYTES: usize = 16 * 1024;
const PROJECT_CONTEXT_FILES: &[&str] = &["AGENTS.md", "CLAUDE.md", ".dingo/CONTEXT.md"];

fn default_max_tool_calls() -> u32 {
    80
}

fn default_context_window_tokens() -> u64 {
    200_000
}

fn default_auto_compact_threshold_pct() -> u8 {
    80
}

fn default_max_parallel() -> usize {
    16
}

fn default_max_concurrent_runs() -> usize {
    8
}

fn default_agent_wall_secs() -> u64 {
    1800
}

fn default_agent_idle_secs() -> u64 {
    300
}

fn default_verify_secs() -> u64 {
    300
}

fn default_hook_secs() -> u64 {
    60
}

fn default_mcp_secs() -> u64 {
    30
}

fn default_http_connect_secs() -> u64 {
    10
}

fn default_http_read_secs() -> u64 {
    300
}

/// Configurable subprocess and HTTP timeouts under `[timeouts]` in `.dingo/config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TimeoutsConfig {
    #[serde(default = "default_agent_wall_secs")]
    pub agent_wall_secs: u64,
    #[serde(default = "default_agent_idle_secs")]
    pub agent_idle_secs: u64,
    #[serde(default = "default_verify_secs")]
    pub verify_secs: u64,
    #[serde(default = "default_hook_secs")]
    pub hook_secs: u64,
    #[serde(default = "default_mcp_secs")]
    pub mcp_secs: u64,
    #[serde(default = "default_http_connect_secs")]
    pub http_connect_secs: u64,
    #[serde(default = "default_http_read_secs")]
    pub http_read_secs: u64,
}

impl Default for TimeoutsConfig {
    fn default() -> Self {
        Self {
            agent_wall_secs: default_agent_wall_secs(),
            agent_idle_secs: default_agent_idle_secs(),
            verify_secs: default_verify_secs(),
            hook_secs: default_hook_secs(),
            mcp_secs: default_mcp_secs(),
            http_connect_secs: default_http_connect_secs(),
            http_read_secs: default_http_read_secs(),
        }
    }
}

/// Returns the known context window size (in tokens) for `model`, falling back to `fallback_default`.
pub fn context_window_for_model(model: &str, fallback_default: u64) -> u64 {
    let lower = model.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return fallback_default;
    }

    if lower.contains("claude")
        || lower.contains("opus")
        || lower.contains("sonnet")
        || lower.contains("haiku")
    {
        if lower.contains("[1m]") || lower.contains("-1m") || lower.ends_with("1m") {
            return 1_000_000;
        }
        return 200_000;
    }

    if lower.contains("gemini-2")
        || lower.contains("gemini-3")
        || lower.contains("gemini-4")
        || lower.contains("gemini 2")
        || lower.contains("gemini 3")
        || lower.contains("gemini 4")
        || lower.contains("neon")
    {
        return 1_000_000;
    }

    if lower.contains("gpt-5")
        || lower.contains("codex")
        || lower.starts_with("o3")
        || lower.contains("/o3")
        || lower.contains("-o3")
        || lower.starts_with("o4")
        || lower.contains("/o4")
        || lower.contains("-o4")
    {
        return 200_000;
    }

    if lower.contains("deepseek") {
        return 128_000;
    }

    fallback_default
}

/// Clamps auto-compact threshold percentage into the safe `10..=95` range.
pub fn clamp_auto_compact_threshold_pct(pct: u8) -> u8 {
    pct.clamp(10, 95)
}

fn default_mcp_tool_token_threshold() -> usize {
    2000
}

/// Reasoning / thinking effort level for supported backends (`/effort`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum EffortLevel {
    Low,
    #[default]
    Medium,
    High,
    XHigh,
}

impl EffortLevel {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
        }
    }

    /// Suggested thinking token budget for API providers supporting explicit budgets.
    pub const fn thinking_budget_tokens(self) -> u32 {
        match self {
            Self::Low => 2048,
            Self::Medium => 8192,
            Self::High => 16_384,
            Self::XHigh => 32_768,
        }
    }
}

impl std::fmt::Display for EffortLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for EffortLevel {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "low" | "fast" => Ok(Self::Low),
            "medium" | "med" | "default" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            "xhigh" | "max" | "ultra" => Ok(Self::XHigh),
            other => Err(format!(
                "invalid effort level '{other}'; expected one of: low, medium, high, xhigh"
            )),
        }
    }
}

/// Optional per-role provider/model override defined under `[roles.<name>]` in `.dingo/config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct RoleModelConfig {
    pub worker: Option<CliKind>,
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<EffortLevel>,
}

/// Effort configured for `role_name` in `project_root`'s `.dingo/config.toml`
/// (`[roles.<name>].effort`, then `[defaults].effort`); `None` when unset or unreadable.
pub fn effort_for_role(project_root: &Path, role_name: &str) -> Option<EffortLevel> {
    ProjectConfig::load_from_dir(project_root)
        .ok()
        .flatten()
        .and_then(|cfg| cfg.resolve_effort(role_name))
}

/// Resolves the effort for `role_name` including live (daemon) overrides, most specific first:
/// a live per-role override, then the global live `/effort` override, then `.dingo/config.toml`
/// (`[roles.<name>].effort`, `[defaults].effort`). `None` leaves the backend default in place.
pub fn resolve_effort_with_overrides(
    config: &ProjectConfig,
    role_overrides: &std::collections::HashMap<String, RoleModelConfig>,
    live: Option<EffortLevel>,
    role_name: &str,
) -> Option<EffortLevel> {
    role_overrides
        .get(&role_name.to_ascii_lowercase())
        .and_then(|ov| ov.effort)
        .or(live)
        .or_else(|| config.resolve_effort(role_name))
}

/// Optional lifecycle hooks and diagnostics configured under `[hooks]` in `.dingo/config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct HooksConfig {
    pub post_edit: Vec<String>,
    pub on_finish: Vec<String>,
    pub diagnostics: Option<String>,
}

fn default_true() -> bool {
    true
}

fn default_memory_inject_limit() -> usize {
    12
}

fn default_wiki_dir() -> String {
    "docs/wiki".to_owned()
}

/// Optional persistent project memory settings under `[memory]` in `.dingo/config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MemoryConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub auto_capture: bool,
    #[serde(default)]
    pub sync_now_md: bool,
    #[serde(default = "default_memory_inject_limit")]
    pub inject_limit: usize,
    /// Character budget for curated (`non-handoff`) project memories saved via `memory_save`.
    /// When exceeded, `memory_save` returns an overflow error prompting consolidation instead
    /// of silently truncating. Set to `0` to disable the cap.
    #[serde(default = "default_memory_curated_budget_chars")]
    pub curated_budget_chars: usize,
}

fn default_memory_curated_budget_chars() -> usize {
    6_000
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            auto_capture: true,
            sync_now_md: false,
            inject_limit: default_memory_inject_limit(),
            curated_budget_chars: default_memory_curated_budget_chars(),
        }
    }
}

/// Optional structured project wiki / docs layout settings under `[docs]` in `.dingo/config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DocsConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_wiki_dir")]
    pub wiki_dir: String,
    #[serde(default = "default_true")]
    pub auto_gate: bool,
    #[serde(default = "default_true")]
    pub install_git_hook: bool,
}

impl Default for DocsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            wiki_dir: default_wiki_dir(),
            auto_gate: true,
            install_git_hook: true,
        }
    }
}

/// Metadata summary for a discovered agent role markdown definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleSummary {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    pub worker: Option<CliKind>,
    pub model: Option<String>,
}

/// Shareable project configuration stored in `.dingo/config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ProjectConfig {
    pub defaults: DefaultsConfig,
    pub verify: VerifyConfig,
    #[serde(default)]
    pub roles: BTreeMap<String, RoleModelConfig>,
    #[serde(default)]
    pub hooks: HooksConfig,
    #[serde(default)]
    pub memory: MemoryConfig,
    #[serde(default)]
    pub docs: DocsConfig,
    #[serde(default)]
    pub timeouts: TimeoutsConfig,
    #[serde(default)]
    pub skills: SkillsConfig,
}

/// Optional per-project skill prioritization and exclusion under `[skills]` in `.dingo/config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SkillsConfig {
    /// Ordered list of skill names prioritized and highlighted in the system prompt.
    pub pinned: Vec<String>,
    /// Skill names excluded from the system prompt catalog for this project.
    pub disabled: Vec<String>,
}

impl ProjectConfig {
    /// Resolves `(worker, optional_model)` for `role_name`, merging `[roles.<name>]` over defaults.
    pub fn resolve_role(&self, role_name: &str) -> (CliKind, Option<String>) {
        let fallback_worker = if role_name == "reviewer" {
            self.defaults.reviewer.unwrap_or(self.defaults.worker)
        } else {
            self.defaults.worker
        };

        let Some(cfg) = self.roles.get(role_name) else {
            return (fallback_worker, None);
        };

        let worker = cfg.worker.unwrap_or(fallback_worker);
        let model = cfg
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        (worker, model)
    }

    /// Like [`resolve_role`](Self::resolve_role) but also honors the `worker:` / `model:`
    /// frontmatter of the role's markdown file (`.dingo/roles/<name>.md`).
    ///
    /// Precedence: `[roles.<name>]` in `config.toml`, then the role file, then `[defaults]`.
    pub fn resolve_role_with_file(
        &self,
        project_root: &Path,
        role_name: &str,
    ) -> (CliKind, Option<String>) {
        let (mut worker, mut model) = self.resolve_role(role_name);
        if !self.roles.contains_key(role_name) {
            if let Some(md) = load_role_summary(project_root, role_name) {
                if let Some(w) = md.worker {
                    worker = w;
                }
                if md.model.is_some() {
                    model = md.model;
                }
            }
        }
        (worker, model)
    }

    /// Resolves the configured reasoning effort for `role_name`: `[roles.<name>].effort`
    /// wins over `[defaults].effort`. `None` leaves the backend's own default in place.
    /// A live `/effort` or `--effort` override still beats this; see [`resolve_effort_with_overrides`].
    pub fn resolve_effort(&self, role_name: &str) -> Option<EffortLevel> {
        self.roles
            .get(role_name)
            .and_then(|cfg| cfg.effort)
            .or(self.defaults.effort)
    }

    /// Returns the configured default workflow name, falling back to built-in `"egm"`.
    pub fn default_workflow_name(&self) -> &str {
        self.defaults
            .default_workflow
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("egm")
    }
}

/// Default CLI roles and retry limits for a project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DefaultsConfig {
    pub worker: CliKind,
    pub reviewer: Option<CliKind>,
    pub max_retries: u32,
    #[serde(default = "default_max_tool_calls")]
    pub max_tool_calls: u32,
    #[serde(default = "default_context_window_tokens")]
    pub context_window_tokens: u64,
    #[serde(default = "default_auto_compact_threshold_pct")]
    pub auto_compact_threshold_pct: u8,
    #[serde(default = "default_max_parallel")]
    pub max_parallel: usize,
    /// Daemon-wide cap on simultaneously active runs (`0` is treated as `1`).
    #[serde(default = "default_max_concurrent_runs")]
    pub max_concurrent_runs: usize,
    #[serde(default)]
    pub default_workflow: Option<String>,
    #[serde(default)]
    pub fallback_workers: Vec<String>,
    #[serde(default)]
    pub effort: Option<EffortLevel>,
    #[serde(default = "default_mcp_tool_token_threshold")]
    pub mcp_tool_token_threshold: usize,
    #[serde(default)]
    pub sandbox: SandboxMode,
    #[serde(default)]
    pub sandbox_extra_writable: Vec<String>,
    #[serde(default)]
    pub sandbox_network: SandboxNetwork,
}

impl Default for DefaultsConfig {
    fn default() -> Self {
        Self {
            worker: CliKind::OpenCode,
            reviewer: Some(CliKind::Claude),
            max_retries: 2,
            max_tool_calls: default_max_tool_calls(),
            context_window_tokens: default_context_window_tokens(),
            auto_compact_threshold_pct: default_auto_compact_threshold_pct(),
            max_parallel: default_max_parallel(),
            max_concurrent_runs: default_max_concurrent_runs(),
            default_workflow: None,
            fallback_workers: Vec::new(),
            effort: None,
            mcp_tool_token_threshold: default_mcp_tool_token_threshold(),
            sandbox: SandboxMode::Off,
            sandbox_extra_writable: Vec::new(),
            sandbox_network: SandboxNetwork::default(),
        }
    }
}

impl DefaultsConfig {
    /// Effective concurrent-run cap: `max_concurrent_runs` with `0` clamped to `1`.
    pub fn effective_max_concurrent_runs(&self) -> usize {
        self.max_concurrent_runs.max(1)
    }
}

/// Deterministic verification commands executed before review or merge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct VerifyConfig {
    pub commands: Vec<String>,
}

impl ProjectConfig {
    /// Parses a `.dingo/config.toml` string into [`ProjectConfig`].
    pub fn from_toml_str(input: &str) -> Result<Self, ConfigError> {
        Ok(toml::from_str(input)?)
    }

    /// Loads `<project_dir>/.dingo/config.toml` if it exists.
    pub fn load_from_dir(project_dir: &Path) -> Result<Option<Self>, ConfigError> {
        let config_path = project_dir.join(".dingo").join("config.toml");
        if !config_path.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(config_path)?;
        Ok(Some(Self::from_toml_str(&raw)?))
    }

    /// Returns the default `.dingo/config.toml` template generated by `dingo init`.
    pub fn default_toml() -> String {
        r#"# Dingo project configuration

[defaults]
worker = "opencode"
reviewer = "claude"
max_retries = 2

[verify]
commands = [
  "cargo test --workspace",
]
"#
        .to_owned()
    }
}

/// Initializes `.dingo/config.toml` and default role templates under `project_dir`.
pub fn init_project(project_dir: &Path, force: bool) -> Result<PathBuf, ConfigError> {
    let dingo_dir = project_dir.join(".dingo");
    let roles_dir = dingo_dir.join("roles");
    let config_path = dingo_dir.join("config.toml");

    if config_path.exists() && !force {
        return Err(ConfigError::AlreadyInitialized(config_path));
    }

    fs::create_dir_all(&roles_dir)?;
    fs::write(&config_path, ProjectConfig::default_toml())?;
    fs::write(roles_dir.join("worker.md"), DEFAULT_WORKER_ROLE)?;
    fs::write(roles_dir.join("reviewer.md"), DEFAULT_REVIEWER_ROLE)?;

    Ok(config_path)
}

/// Validates that `role_name` is a safe single-segment identifier (`[A-Za-z0-9_-]+`).
pub fn validate_role_name(role_name: &str) -> Result<String, ConfigError> {
    let trimmed = role_name.trim();
    if trimmed.is_empty()
        || !trimmed
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    {
        return Err(ConfigError::InvalidRoleName(role_name.to_owned()));
    }
    Ok(trimmed.to_owned())
}

pub(crate) fn user_home_dir() -> Option<PathBuf> {
    env::var("HOME")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

/// Loads `.dingo/roles/<role_name>.md` (falling back to `$HOME/.dingo/roles/<role_name>.md`)
/// and strips any leading YAML frontmatter.
pub fn load_role_instructions(project_dir: &Path, role_name: &str) -> Option<String> {
    let home = user_home_dir();
    load_role_instructions_with(project_dir, home.as_deref(), role_name)
}

/// Same as [`load_role_instructions`] with an explicit home directory for deterministic testing.
pub fn load_role_instructions_with(
    project_dir: &Path,
    user_home: Option<&Path>,
    role_name: &str,
) -> Option<String> {
    let valid = validate_role_name(role_name).ok()?;
    let mut candidates = vec![project_dir
        .join(".dingo")
        .join("roles")
        .join(format!("{valid}.md"))];
    if let Some(home) = user_home {
        candidates.push(
            home.join(".dingo")
                .join("roles")
                .join(format!("{valid}.md")),
        );
    }

    for role_path in candidates {
        let Ok(raw) = fs::read_to_string(&role_path) else {
            continue;
        };
        let body = strip_markdown_frontmatter(&raw).trim();
        if !body.is_empty() {
            return Some(body.to_owned());
        }
    }
    None
}

fn parse_role_frontmatter(
    raw: &str,
) -> (
    Option<String>,
    Option<String>,
    Option<CliKind>,
    Option<String>,
) {
    let normalized = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let Some(rest) = normalized
        .strip_prefix("---\n")
        .or_else(|| normalized.strip_prefix("---\r\n"))
    else {
        return (None, None, None, None);
    };
    let Some(end_idx) = rest.find("\n---") else {
        return (None, None, None, None);
    };
    let header = &rest[..end_idx];
    let mut name = None;
    let mut description = None;
    let mut worker = None;
    let mut model = None;

    for line in header.lines() {
        let Some((key, val)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim().trim_matches('"').trim_matches('\'').trim();
        if val.is_empty() {
            continue;
        }
        match key {
            "name" => name = Some(val.to_owned()),
            "description" => description = Some(val.to_owned()),
            "worker" => {
                if let Ok(parsed) = val.parse::<CliKind>() {
                    worker = Some(parsed);
                }
            }
            "model" => model = Some(val.to_owned()),
            _ => {}
        }
    }
    (name, description, worker, model)
}

fn collect_roles_from_dir(dir: &Path, out: &mut BTreeMap<String, RoleSummary>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("md") || !path.is_file() {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let (fm_name, fm_desc, worker, model) = parse_role_frontmatter(&raw);
        let name = fm_name.unwrap_or_else(|| stem.to_owned());
        let description = fm_desc.unwrap_or_else(|| {
            strip_markdown_frontmatter(&raw)
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("Custom agent role")
                .to_owned()
        });
        out.insert(
            name.clone(),
            RoleSummary {
                name,
                description,
                path,
                worker,
                model,
            },
        );
    }
}

/// Discovers role definitions from `$HOME/.dingo/roles/*.md` and `<project_root>/.dingo/roles/*.md`.
pub fn discover_roles(project_root: &Path) -> Vec<RoleSummary> {
    let home = user_home_dir();
    discover_roles_with(project_root, home.as_deref())
}

/// Same as [`discover_roles`] with an explicit user home directory for deterministic testing.
pub fn discover_roles_with(project_root: &Path, user_home: Option<&Path>) -> Vec<RoleSummary> {
    let mut map = BTreeMap::new();
    if let Some(home) = user_home {
        collect_roles_from_dir(&home.join(".dingo").join("roles"), &mut map);
    }
    collect_roles_from_dir(&project_root.join(".dingo").join("roles"), &mut map);
    map.into_values().collect()
}

/// Loads metadata for a single role by name (project overrides global).
pub fn load_role_summary(project_root: &Path, role_name: &str) -> Option<RoleSummary> {
    discover_roles(project_root)
        .into_iter()
        .find(|r| r.name == role_name)
}

/// Formats discovered roles into a concise bulleted catalog for system instructions.
pub fn format_roles_catalog(roles: &[RoleSummary], limit: usize) -> String {
    let mut lines = Vec::new();
    for role in roles.iter().take(limit) {
        let mut suffix = Vec::new();
        if let Some(worker) = role.worker {
            suffix.push(format!("worker={worker}"));
        }
        if let Some(model) = &role.model {
            suffix.push(format!("model={model}"));
        }
        if suffix.is_empty() {
            lines.push(format!("- `{}`: {}", role.name, role.description));
        } else {
            lines.push(format!(
                "- `{}` ({}): {}",
                role.name,
                suffix.join(", "),
                role.description
            ));
        }
    }
    lines.join("\n")
}

/// Creates or overwrites a role markdown definition in `<project_dir>/.dingo/roles/<name>.md`
/// or `$HOME/.dingo/roles/<name>.md` when `global == true`.
pub fn create_role(
    project_dir: &Path,
    global: bool,
    name: &str,
    description: &str,
    instructions: &str,
    worker: Option<CliKind>,
    model: Option<&str>,
) -> Result<PathBuf, ConfigError> {
    let home = user_home_dir();
    create_role_with(
        project_dir,
        home.as_deref(),
        global,
        name,
        description,
        instructions,
        worker,
        model,
    )
}

/// Same as [`create_role`] with an explicit home directory for deterministic testing.
#[allow(clippy::too_many_arguments)]
pub fn create_role_with(
    project_dir: &Path,
    user_home: Option<&Path>,
    global: bool,
    name: &str,
    description: &str,
    instructions: &str,
    worker: Option<CliKind>,
    model: Option<&str>,
) -> Result<PathBuf, ConfigError> {
    let valid_name = validate_role_name(name)?;
    let roles_dir = if global {
        user_home
            .ok_or(ConfigError::MissingHomeDir)?
            .join(".dingo")
            .join("roles")
    } else {
        project_dir.join(".dingo").join("roles")
    };
    fs::create_dir_all(&roles_dir)?;

    let clean_desc = description.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut doc = format!("---\nname: {valid_name}\ndescription: {clean_desc}\n");
    if let Some(w) = worker {
        doc.push_str(&format!("worker: {w}\n"));
    }
    if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
        doc.push_str(&format!("model: {m}\n"));
    }
    doc.push_str("---\n\n");
    doc.push_str(instructions.trim());
    doc.push('\n');

    let path = roles_dir.join(format!("{valid_name}.md"));
    fs::write(&path, doc)?;
    Ok(path)
}

/// Loads static project instruction files (`AGENTS.md`, `CLAUDE.md`, `.dingo/CONTEXT.md`)
/// in deterministic order for prompt-cache-friendly injection.
pub fn load_project_context(project_root: &Path) -> Option<String> {
    let mut sections = Vec::new();
    for rel in PROJECT_CONTEXT_FILES {
        let path = project_root.join(rel);
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let (sanitized, _) = crate::security::strip_invisible_unicode(&raw);
        let trimmed = sanitized.trim();
        if trimmed.is_empty() {
            continue;
        }
        sections.push(format!("## {rel}\n{trimmed}"));
    }

    if sections.is_empty() {
        return None;
    }

    let joined = sections.join("\n\n");
    if joined.len() <= MAX_PROJECT_CONTEXT_BYTES {
        return Some(joined);
    }

    let mut end = MAX_PROJECT_CONTEXT_BYTES;
    while !joined.is_char_boundary(end) {
        end -= 1;
    }
    Some(format!("{}\n… [project context truncated]", &joined[..end]))
}

/// Strips leading `--- ... ---` YAML frontmatter from a markdown document.
pub fn strip_markdown_frontmatter(input: &str) -> &str {
    let normalized = input.strip_prefix('\u{feff}').unwrap_or(input);
    let Some(rest) = normalized
        .strip_prefix("---\n")
        .or_else(|| normalized.strip_prefix("---\r\n"))
    else {
        return input;
    };

    if let Some(idx) = rest.find("\n---") {
        let after_marker = &rest[idx + 4..];
        if let Some(stripped) = after_marker
            .strip_prefix('\n')
            .or_else(|| after_marker.strip_prefix("\r\n"))
        {
            return stripped;
        }
        if after_marker.is_empty() {
            return "";
        }
    }

    input
}

/// Resolves the local runtime data directory (`state.db`, worktrees) using explicit inputs.
pub fn resolve_data_dir_with(
    dingo_home: Option<&str>,
    home_dir: Option<&str>,
) -> Result<PathBuf, ConfigError> {
    if let Some(custom) = dingo_home.map(str::trim).filter(|val| !val.is_empty()) {
        return Ok(PathBuf::from(custom));
    }

    let home = home_dir
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .ok_or(ConfigError::MissingHomeDir)?;

    Ok(PathBuf::from(home)
        .join(".local")
        .join("share")
        .join("dingo"))
}

/// Resolves the local runtime data directory from `DINGO_HOME` or `HOME`.
pub fn resolve_data_dir() -> Result<PathBuf, ConfigError> {
    let dingo_home = env::var("DINGO_HOME").ok();
    let home_dir = env::var("HOME").ok();
    resolve_data_dir_with(dingo_home.as_deref(), home_dir.as_deref())
}

/// Validates a Dingo profile name (`-p <name>` / `DINGO_PROFILE`).
/// Only ASCII alphanumerics, `-`, and `_` are allowed (1..=64 chars) to prevent path traversal.
pub fn validate_profile_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("profile name must not be empty".to_owned());
    }
    if trimmed.len() > 64 {
        return Err("profile name must be at most 64 characters".to_owned());
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(format!(
            "invalid profile name '{trimmed}': only ASCII letters, digits, '-' and '_' are allowed"
        ));
    }
    Ok(trimmed.to_owned())
}

/// Resolves an isolated profile data directory under `<base_data_dir>/profiles/<name>`
/// when `profile` is provided, or returns `base_data_dir` unchanged otherwise.
pub fn resolve_profile_data_dir(
    base_data_dir: &Path,
    profile: Option<&str>,
) -> Result<PathBuf, String> {
    match profile.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(base_data_dir.to_path_buf()),
        Some(name) => {
            let valid = validate_profile_name(name)?;
            Ok(base_data_dir.join("profiles").join(valid))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn max_concurrent_runs_default_zero_and_parse() {
        assert_eq!(DefaultsConfig::default().max_concurrent_runs, 8);
        let cfg = ProjectConfig::from_toml_str("[defaults]\nmax_retries = 1\n").unwrap();
        assert_eq!(cfg.defaults.max_concurrent_runs, 8);
        let cfg = ProjectConfig::from_toml_str("[defaults]\nmax_concurrent_runs = 3\n").unwrap();
        assert_eq!(cfg.defaults.effective_max_concurrent_runs(), 3);
        let cfg = ProjectConfig::from_toml_str("[defaults]\nmax_concurrent_runs = 0\n").unwrap();
        assert_eq!(cfg.defaults.max_concurrent_runs, 0);
        assert_eq!(cfg.defaults.effective_max_concurrent_runs(), 1);
    }

    #[test]
    fn resolve_profile_data_dir_isolates_valid_profiles_and_rejects_traversal() {
        let base = Path::new("/tmp/dingo-home");
        assert_eq!(
            resolve_profile_data_dir(base, None).unwrap(),
            PathBuf::from("/tmp/dingo-home")
        );
        assert_eq!(
            resolve_profile_data_dir(base, Some("work_01")).unwrap(),
            PathBuf::from("/tmp/dingo-home/profiles/work_01")
        );
        assert!(resolve_profile_data_dir(base, Some("../escape")).is_err());
        assert!(resolve_profile_data_dir(base, Some("a/b")).is_err());
        assert!(resolve_profile_data_dir(base, Some("bad name")).is_err());
    }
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

    #[test]
    fn resolve_role_with_file_prefers_config_then_role_file_then_defaults() {
        let dir = TempDirGuard::new("dingo-role-file");
        let roles = dir.0.join(".dingo").join("roles");
        fs::create_dir_all(&roles).expect("roles dir");
        fs::write(
            roles.join("sonnet-worker.md"),
            "---\nname: sonnet-worker\ndescription: d\nworker: claude-oauth\nmodel: claude-sonnet-5-5\n---\nbody\n",
        )
        .expect("write role");

        let mut cfg = ProjectConfig::default();
        cfg.defaults.worker = CliKind::OpenCode;

        // Role file wins over defaults when config.toml has no [roles.<name>] entry.
        assert_eq!(
            cfg.resolve_role_with_file(&dir.0, "sonnet-worker"),
            (CliKind::ClaudeOauth, Some("claude-sonnet-5-5".to_owned()))
        );
        // Unknown roles still fall back to the defaults.
        assert_eq!(
            cfg.resolve_role_with_file(&dir.0, "nope"),
            (CliKind::OpenCode, None)
        );
        // An explicit [roles.<name>] entry in config.toml beats the role file.
        cfg.roles.insert(
            "sonnet-worker".to_owned(),
            RoleModelConfig {
                worker: Some(CliKind::Claude),
                model: Some("opus".to_owned()),
                effort: None,
            },
        );
        assert_eq!(
            cfg.resolve_role_with_file(&dir.0, "sonnet-worker"),
            (CliKind::Claude, Some("opus".to_owned()))
        );
    }

    #[test]
    fn parses_project_toml_with_values() {
        let raw = r#"
[defaults]
worker = "claude"
reviewer = "opencode"
max_retries = 3

[verify]
commands = ["cargo test", "cargo clippy -- -D warnings"]
"#;

        let config = ProjectConfig::from_toml_str(raw).expect("parse project config");
        assert_eq!(config.defaults.worker, CliKind::Claude);
        assert_eq!(config.defaults.reviewer, Some(CliKind::OpenCode));
        assert_eq!(config.defaults.max_retries, 3);
        assert_eq!(
            config.verify.commands,
            vec![
                "cargo test".to_owned(),
                "cargo clippy -- -D warnings".to_owned()
            ]
        );
    }

    #[test]
    fn parses_empty_toml_with_defaults() {
        let config = ProjectConfig::from_toml_str("").expect("parse empty config");
        assert_eq!(config.defaults.worker, CliKind::OpenCode);
        assert_eq!(config.defaults.reviewer, Some(CliKind::Claude));
        assert_eq!(config.defaults.max_retries, 2);
        assert_eq!(config.defaults.max_tool_calls, 80);
        assert_eq!(config.default_workflow_name(), "egm");
        assert!(config.verify.commands.is_empty());

        let with_wf =
            ProjectConfig::from_toml_str("[defaults]\ndefault_workflow = \"plan-build\"\n")
                .expect("parse default_workflow");
        assert_eq!(with_wf.default_workflow_name(), "plan-build");
    }

    #[test]
    fn parses_default_toml_template() {
        let template = ProjectConfig::default_toml();
        let config = ProjectConfig::from_toml_str(&template).expect("parse default template");
        assert_eq!(config.defaults.worker, CliKind::OpenCode);
        assert_eq!(config.defaults.reviewer, Some(CliKind::Claude));
        assert_eq!(config.verify.commands, vec!["cargo test --workspace"]);
    }

    #[test]
    fn resolves_data_dir_with_dingo_home_override() {
        let dir = resolve_data_dir_with(Some("/tmp/custom-dingo"), Some("/Users/alice"))
            .expect("resolve custom dir");
        assert_eq!(dir, PathBuf::from("/tmp/custom-dingo"));
    }

    #[test]
    fn resolves_default_xdg_style_data_dir() {
        let dir = resolve_data_dir_with(None, Some("/Users/alice")).expect("resolve default dir");
        assert_eq!(dir, PathBuf::from("/Users/alice/.local/share/dingo"));
    }

    #[test]
    fn errors_when_no_home_or_dingo_home() {
        let err = resolve_data_dir_with(Some("  "), None).expect_err("missing home");
        assert!(matches!(err, ConfigError::MissingHomeDir));
    }

    #[test]
    fn init_creates_files_and_refuses_overwrite_without_force() {
        let temp = TempDirGuard::new("dingo-init-test");
        let config_path = init_project(&temp.0, false).expect("initial init");

        assert!(config_path.exists());
        assert!(temp.0.join(".dingo/roles/worker.md").exists());
        assert!(temp.0.join(".dingo/roles/reviewer.md").exists());

        let loaded = ProjectConfig::load_from_dir(&temp.0)
            .expect("load config")
            .expect("config should exist");
        assert_eq!(loaded.defaults.worker, CliKind::OpenCode);

        let err = init_project(&temp.0, false).expect_err("refuse overwrite");
        assert!(matches!(err, ConfigError::AlreadyInitialized(_)));

        fs::write(&config_path, "# modified").expect("modify config");
        init_project(&temp.0, true).expect("force overwrite");
        let reloaded = ProjectConfig::load_from_dir(&temp.0)
            .expect("reload config")
            .expect("config exists after force");
        assert_eq!(reloaded.verify.commands, vec!["cargo test --workspace"]);
    }

    #[test]
    fn load_from_dir_returns_none_when_uninitialized() {
        let temp = TempDirGuard::new("dingo-load-none");
        let loaded = ProjectConfig::load_from_dir(&temp.0).expect("load uninitialized");
        assert!(loaded.is_none());
    }

    #[test]
    fn loads_role_instructions_without_frontmatter() {
        let temp = TempDirGuard::new("dingo-role-load");
        init_project(&temp.0, false).expect("init project");
        let instructions =
            load_role_instructions(&temp.0, "worker").expect("worker instructions present");
        assert!(!instructions.starts_with("---"));
        assert!(instructions.contains("You are the Worker agent."));
        assert!(load_role_instructions(&temp.0, "missing").is_none());
    }

    #[test]
    fn loads_project_context_in_deterministic_order_and_clips() {
        let temp = TempDirGuard::new("dingo-proj-ctx");
        assert!(load_project_context(&temp.0).is_none());

        fs::write(temp.0.join("CLAUDE.md"), "Claude rule").expect("write CLAUDE.md");
        fs::write(temp.0.join("AGENTS.md"), "Agents rule").expect("write AGENTS.md");
        fs::create_dir_all(temp.0.join(".dingo")).expect("create .dingo dir");
        fs::write(temp.0.join(".dingo/CONTEXT.md"), "Dingo rule").expect("write CONTEXT.md");

        let ctx = load_project_context(&temp.0).expect("project context");
        let a_pos = ctx.find("## AGENTS.md").expect("AGENTS header");
        let c_pos = ctx.find("## CLAUDE.md").expect("CLAUDE header");
        let d_pos = ctx.find("## .dingo/CONTEXT.md").expect("CONTEXT header");
        assert!(a_pos < c_pos && c_pos < d_pos);

        let oversized = "x".repeat(MAX_PROJECT_CONTEXT_BYTES + 200);
        fs::write(temp.0.join("AGENTS.md"), oversized).expect("overwrite oversized AGENTS.md");
        let clipped = load_project_context(&temp.0).expect("clipped context");
        assert!(clipped.contains("[project context truncated]"));
        assert!(clipped.len() <= MAX_PROJECT_CONTEXT_BYTES + 64);
    }

    #[test]
    fn live_effort_overrides_beat_config_role_first() {
        let cfg: ProjectConfig = toml::from_str(
            r#"
[defaults]
effort = "medium"
"#,
        )
        .expect("parse");
        let mut overrides = std::collections::HashMap::new();
        assert_eq!(
            resolve_effort_with_overrides(&cfg, &overrides, None, "worker"),
            Some(EffortLevel::Medium)
        );
        assert_eq!(
            resolve_effort_with_overrides(&cfg, &overrides, Some(EffortLevel::Low), "worker"),
            Some(EffortLevel::Low)
        );
        overrides.insert(
            "worker".to_owned(),
            RoleModelConfig {
                effort: Some(EffortLevel::XHigh),
                ..RoleModelConfig::default()
            },
        );
        assert_eq!(
            resolve_effort_with_overrides(&cfg, &overrides, Some(EffortLevel::Low), "Worker"),
            Some(EffortLevel::XHigh)
        );
        assert_eq!(
            resolve_effort_with_overrides(&cfg, &overrides, Some(EffortLevel::Low), "reviewer"),
            Some(EffortLevel::Low),
            "other roles only see the global override"
        );
    }

    #[test]
    fn resolves_effort_with_role_over_defaults() {
        let cfg = ProjectConfig::from_toml_str(
            r#"
[defaults]
effort = "medium"

[roles.reviewer]
effort = "xhigh"

[roles.worker]
model = "claude-sonnet-5-5"
"#,
        )
        .expect("parse effort");
        assert_eq!(cfg.resolve_effort("reviewer"), Some(EffortLevel::XHigh));
        assert_eq!(cfg.resolve_effort("worker"), Some(EffortLevel::Medium));
        assert_eq!(cfg.resolve_effort("unknown"), Some(EffortLevel::Medium));
        assert_eq!(ProjectConfig::default().resolve_effort("worker"), None);
    }

    #[test]
    fn parses_role_model_overrides_and_compact_defaults() {
        let raw = r#"
[defaults]
worker = "opencode"
reviewer = "claude"

[roles.orchestrator]
worker = "claude-oauth"
model = "claude-opus-5-5"

[roles.worker]
model = "claude-sonnet-5-5"
"#;
        let cfg = ProjectConfig::from_toml_str(raw).expect("parse roles");
        assert_eq!(cfg.defaults.context_window_tokens, 200_000);
        assert_eq!(cfg.defaults.auto_compact_threshold_pct, 80);
        assert_eq!(
            cfg.resolve_role("orchestrator"),
            (CliKind::ClaudeOauth, Some("claude-opus-5-5".to_owned()))
        );
        assert_eq!(
            cfg.resolve_role("worker"),
            (CliKind::OpenCode, Some("claude-sonnet-5-5".to_owned()))
        );
        assert_eq!(cfg.resolve_role("reviewer"), (CliKind::Claude, None));
    }

    #[test]
    fn parses_hooks_config_from_toml() {
        let raw = r#"
[hooks]
post_edit = ["cargo fmt --check"]
on_finish = ["echo done"]
diagnostics = "cargo check --message-format=short"
"#;
        let cfg = ProjectConfig::from_toml_str(raw).expect("parse hooks");
        assert_eq!(cfg.hooks.post_edit, vec!["cargo fmt --check"]);
        assert_eq!(cfg.hooks.on_finish, vec!["echo done"]);
        assert_eq!(
            cfg.hooks.diagnostics.as_deref(),
            Some("cargo check --message-format=short")
        );
    }

    #[test]
    fn create_and_discover_roles_with_project_override() {
        let proj = TempDirGuard::new("dingo-roles-proj");
        let home = TempDirGuard::new("dingo-roles-home");

        let global_path = create_role_with(
            &proj.0,
            Some(&home.0),
            true,
            "designer",
            "Global UI specialist",
            "Design cleanly globally.",
            Some(CliKind::ClaudeOauth),
            None,
        )
        .expect("create global role");
        assert!(global_path.exists());

        create_role_with(
            &proj.0,
            Some(&home.0),
            false,
            "designer",
            "Project UI specialist",
            "Follow repo tokens.",
            Some(CliKind::ClaudeOauth),
            Some("claude-sonnet-4-5"),
        )
        .expect("create project override role");

        create_role_with(
            &proj.0,
            Some(&home.0),
            true,
            "qa",
            "Writes tests",
            "Focus on regressions.",
            None,
            None,
        )
        .expect("create global qa role");

        let roles = discover_roles_with(&proj.0, Some(&home.0));
        assert_eq!(roles.len(), 2);
        assert_eq!(roles[0].name, "designer");
        assert_eq!(roles[0].description, "Project UI specialist");
        assert_eq!(roles[0].model.as_deref(), Some("claude-sonnet-4-5"));
        assert_eq!(roles[1].name, "qa");

        assert_eq!(
            load_role_instructions_with(&proj.0, Some(&home.0), "qa").as_deref(),
            Some("Focus on regressions.")
        );
        assert_eq!(
            load_role_instructions_with(&proj.0, Some(&home.0), "designer").as_deref(),
            Some("Follow repo tokens.")
        );
        assert!(create_role_with(
            &proj.0,
            Some(&home.0),
            false,
            "../evil",
            "desc",
            "body",
            None,
            None
        )
        .is_err());

        let catalog = format_roles_catalog(&roles, 10);
        assert!(catalog.contains("`designer`"));
        assert!(catalog.contains("`qa`"));
    }

    #[test]
    fn parses_memory_and_docs_config_defaults_and_overrides() {
        let default_cfg = ProjectConfig::from_toml_str("").expect("parse empty config");
        assert!(default_cfg.memory.enabled);
        assert!(default_cfg.memory.auto_capture);
        assert!(!default_cfg.memory.sync_now_md);
        assert_eq!(default_cfg.memory.inject_limit, 12);
        assert!(!default_cfg.docs.enabled);
        assert_eq!(default_cfg.docs.wiki_dir, "docs/wiki");
        assert!(default_cfg.docs.auto_gate);
        assert!(default_cfg.docs.install_git_hook);

        let custom_raw = r#"
[memory]
enabled = true
auto_capture = false
sync_now_md = true
inject_limit = 6

[docs]
enabled = true
wiki_dir = "wiki"
auto_gate = false
install_git_hook = false
"#;
        let custom_cfg = ProjectConfig::from_toml_str(custom_raw).expect("parse custom config");
        assert!(custom_cfg.memory.enabled);
        assert!(!custom_cfg.memory.auto_capture);
        assert!(custom_cfg.memory.sync_now_md);
        assert_eq!(custom_cfg.memory.inject_limit, 6);
        assert!(custom_cfg.docs.enabled);
        assert_eq!(custom_cfg.docs.wiki_dir, "wiki");
        assert!(!custom_cfg.docs.auto_gate);
        assert!(!custom_cfg.docs.install_git_hook);
    }

    #[test]
    fn timeouts_config_defaults_and_overrides() {
        let default_cfg = ProjectConfig::from_toml_str("").expect("parse empty config");
        assert_eq!(default_cfg.timeouts.agent_wall_secs, 1800);
        assert_eq!(default_cfg.timeouts.agent_idle_secs, 300);
        assert_eq!(default_cfg.timeouts.verify_secs, 300);
        assert_eq!(default_cfg.timeouts.hook_secs, 60);
        assert_eq!(default_cfg.timeouts.mcp_secs, 30);
        assert_eq!(default_cfg.timeouts.http_connect_secs, 10);
        assert_eq!(default_cfg.timeouts.http_read_secs, 300);
        assert!(default_cfg.defaults.fallback_workers.is_empty());

        let raw = r#"
[defaults]
fallback_workers = ["claude-oauth", "antigravity"]

[timeouts]
agent_wall_secs = 900
agent_idle_secs = 120
verify_secs = 600
hook_secs = 30
mcp_secs = 15
http_connect_secs = 5
http_read_secs = 180
"#;
        let cfg = ProjectConfig::from_toml_str(raw).expect("parse timeouts");
        assert_eq!(
            cfg.defaults.fallback_workers,
            vec!["claude-oauth".to_owned(), "antigravity".to_owned()]
        );
        assert_eq!(cfg.timeouts.agent_wall_secs, 900);
        assert_eq!(cfg.timeouts.agent_idle_secs, 120);
        assert_eq!(cfg.timeouts.verify_secs, 600);
        assert_eq!(cfg.timeouts.hook_secs, 30);
        assert_eq!(cfg.timeouts.mcp_secs, 15);
        assert_eq!(cfg.timeouts.http_connect_secs, 5);
        assert_eq!(cfg.timeouts.http_read_secs, 180);
    }

    #[test]
    fn context_window_for_model_recognizes_known_families() {
        assert_eq!(
            context_window_for_model("claude-sonnet-4-5[1m]", 100_000),
            1_000_000
        );
        assert_eq!(
            context_window_for_model("claude-opus-4-6-1m", 100_000),
            1_000_000
        );
        assert_eq!(
            context_window_for_model("claude-sonnet-5-5", 100_000),
            200_000
        );
        assert_eq!(context_window_for_model("haiku", 100_000), 200_000);
        assert_eq!(
            context_window_for_model("gemini-2.5-pro", 100_000),
            1_000_000
        );
        assert_eq!(
            context_window_for_model("gemini-3.8-flash-tiered", 100_000),
            1_000_000
        );
        assert_eq!(
            context_window_for_model("gemini-4-neon-high", 100_000),
            1_000_000
        );
        assert_eq!(context_window_for_model("gpt-5", 100_000), 200_000);
        assert_eq!(context_window_for_model("o3-mini", 100_000), 200_000);
        assert_eq!(context_window_for_model("openai/o4-mini", 100_000), 200_000);
        assert_eq!(context_window_for_model("codex-mini", 100_000), 200_000);
        assert_eq!(context_window_for_model("deepseek-r1", 100_000), 128_000);
        assert_eq!(
            context_window_for_model("custom-local-model", 150_000),
            150_000
        );
        assert_eq!(context_window_for_model("   ", 150_000), 150_000);
    }

    #[test]
    fn clamp_auto_compact_threshold_pct_bounds_values() {
        assert_eq!(clamp_auto_compact_threshold_pct(0), 10);
        assert_eq!(clamp_auto_compact_threshold_pct(9), 10);
        assert_eq!(clamp_auto_compact_threshold_pct(10), 10);
        assert_eq!(clamp_auto_compact_threshold_pct(80), 80);
        assert_eq!(clamp_auto_compact_threshold_pct(95), 95);
        assert_eq!(clamp_auto_compact_threshold_pct(100), 95);
    }
}
