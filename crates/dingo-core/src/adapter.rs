//! CLI adapter boundary, subprocess runners, and normalized agent event protocol.

use std::collections::HashMap;
use std::fmt;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::cli_settings::{codex_overrides, held_back_for_run, HeldBack};
use crate::config::{EffortLevel, TimeoutsConfig};
use crate::permissions::{ApprovalRequest, PermissionMode};
use crate::process::{
    configure_process_group, kill_process_group_immediate, terminate_process_group,
    ChildProcessGroupGuard, DEFAULT_KILL_GRACE,
};

mod codex_app;

/// Supported coding agent backends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CliKind {
    Claude,
    #[serde(rename = "opencode")]
    OpenCode,
    /// Anthropic Messages API driven with the Claude Code subscription OAuth token.
    #[serde(rename = "claude-oauth")]
    ClaudeOauth,
    /// Google Cloud Code endpoint driven with the Antigravity subscription OAuth token.
    #[serde(rename = "antigravity")]
    Antigravity,
    /// Google's Antigravity CLI (`agy -p --output-format stream-json`), which resolves
    /// client-side model aliases such as Gemini 4 Neon.
    #[serde(rename = "agy")]
    Agy,
    /// OpenAI Chat Completions API (`OPENAI_API_KEY`).
    #[serde(rename = "openai")]
    OpenAi,
    /// OpenRouter OpenAI-compatible gateway (`OPENROUTER_API_KEY`).
    #[serde(rename = "openrouter")]
    OpenRouter,
    /// DeepSeek OpenAI-compatible API (`DEEPSEEK_API_KEY`).
    #[serde(rename = "deepseek")]
    DeepSeek,
    /// Local Ollama OpenAI-compatible endpoint (`http://127.0.0.1:11434/v1`).
    #[serde(rename = "ollama")]
    Ollama,
    /// Direct Anthropic Messages API using `ANTHROPIC_API_KEY` (no OAuth required).
    #[serde(rename = "anthropic")]
    Anthropic,
    /// Refuseless OpenAI-compatible gateway (`REFUSELESS_API_KEY`).
    #[serde(rename = "refuseless")]
    Refuseless,
    /// OpenAI Codex CLI (`codex exec --json`).
    #[serde(rename = "codex")]
    Codex,
}

impl CliKind {
    /// Returns the executable binary name (or wire name for API-backed backends).
    pub const fn binary_name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::OpenCode => "opencode",
            Self::ClaudeOauth => "claude-oauth",
            Self::Antigravity => "antigravity",
            Self::Agy => "agy",
            Self::OpenAi => "openai",
            Self::OpenRouter => "openrouter",
            Self::DeepSeek => "deepseek",
            Self::Ollama => "ollama",
            Self::Anthropic => "anthropic",
            Self::Refuseless => "refuseless",
            Self::Codex => "codex",
        }
    }
}

impl fmt::Display for CliKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.binary_name())
    }
}

/// Error returned when parsing an unknown CLI kind name.
#[derive(Debug, Error, PartialEq, Eq)]
#[error(
    "unsupported backend kind '{0}'; expected one of: claude, opencode, claude-oauth, antigravity, agy, openai, openrouter, deepseek, ollama, anthropic, refuseless, codex"
)]
pub struct ParseCliKindError(String);

impl FromStr for CliKind {
    type Err = ParseCliKindError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "claude" => Ok(Self::Claude),
            "opencode" | "open-code" => Ok(Self::OpenCode),
            "claude-oauth" | "claude_oauth" | "claude-subscription" => Ok(Self::ClaudeOauth),
            "antigravity" | "antigravity-oauth" | "gemini" => Ok(Self::Antigravity),
            "agy" | "antigravity-cli" => Ok(Self::Agy),
            "openai" => Ok(Self::OpenAi),
            "openrouter" | "open-router" => Ok(Self::OpenRouter),
            "deepseek" | "deep-seek" => Ok(Self::DeepSeek),
            "ollama" => Ok(Self::Ollama),
            "anthropic" | "claude-api" => Ok(Self::Anthropic),
            "refuseless" | "refuse-less" => Ok(Self::Refuseless),
            "codex" | "codex-cli" => Ok(Self::Codex),
            other => Err(ParseCliKindError(other.to_owned())),
        }
    }
}

/// Semantic `major.minor` version of the serialized `AgentEvent` schema.
///
/// Additive changes bump minor; removals/renames bump major. See
/// `docs/event-schema.md`.
pub const EVENT_SCHEMA_VERSION: &str = "1.1";

fn parse_schema_version(v: &str) -> Option<(u32, u32)> {
    let (major, minor) = v.trim().split_once('.')?;
    Some((major.parse().ok()?, minor.parse().ok()?))
}

/// Returns true when `client` and `server` event schema versions share a major
/// version. Minor differences are compatible; unparsable versions are not.
pub fn is_compatible_schema(client: &str, server: &str) -> bool {
    match (parse_schema_version(client), parse_schema_version(server)) {
        (Some((a, _)), Some((b, _))) => a == b,
        _ => false,
    }
}

/// Normalized event stream emitted by coding CLI adapters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    Started {
        cli: CliKind,
        model: Option<String>,
        session_id: Option<String>,
    },
    TextDelta {
        text: String,
    },
    /// Model reasoning, shown to people only. It is never part of the answer, a prompt, a
    /// summary, memory or search. Empty `text` means the model thought but the provider does
    /// not share the content.
    Thinking {
        text: String,
    },
    ToolCall {
        name: String,
        input: Value,
    },
    ToolResult {
        name: String,
        output: String,
        is_error: bool,
    },
    Usage {
        input_tokens: u64,
        output_tokens: u64,
        cache_read_tokens: u64,
        cache_write_tokens: u64,
        /// `true` when the counts sum several model requests, so they say nothing about how
        /// full the context is. Absent (per request) in events written before schema 1.1.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        cumulative: bool,
    },
    Completed {
        summary: Option<String>,
    },
    Failed {
        message: String,
    },
    /// Fallback for event types written by a newer schema version. Never
    /// emitted by adapters; lets old readers load newer rows without failing.
    #[serde(other)]
    Unknown,
}

impl AgentEvent {
    /// Returns the canonical snake_case event type name.
    pub const fn event_type(&self) -> &'static str {
        match self {
            Self::Started { .. } => "started",
            Self::TextDelta { .. } => "text_delta",
            Self::Thinking { .. } => "thinking",
            Self::ToolCall { .. } => "tool_call",
            Self::ToolResult { .. } => "tool_result",
            Self::Usage { .. } => "usage",
            Self::Completed { .. } => "completed",
            Self::Failed { .. } => "failed",
            Self::Unknown => "unknown",
        }
    }
}

/// Input parameters passed to a CLI adapter invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterRequest {
    pub prompt: String,
    pub working_dir: PathBuf,
    pub role_instructions: Option<String>,
}

/// Errors returned while spawning or streaming a coding CLI subprocess or API adapter.
#[derive(Debug, Error)]
pub enum AdapterError {
    #[error("failed to spawn '{binary}': {source}")]
    SpawnFailed {
        binary: String,
        #[source]
        source: std::io::Error,
    },

    #[error("I/O error while reading CLI output: {0}")]
    Io(#[from] std::io::Error),

    #[error("'{binary}' exited with status {exit_code:?}: {stderr}")]
    ProcessFailed {
        binary: String,
        exit_code: Option<i32>,
        stderr: String,
    },

    #[error("run cancelled by user")]
    Cancelled,

    #[error("rate limited: {message}")]
    RateLimited {
        retry_after: Option<Duration>,
        message: String,
    },

    #[error("transient provider error: {0}")]
    Transient(String),

    #[error("{kind} timed out after {timeout_secs}s")]
    TimedOut { kind: String, timeout_secs: u64 },

    #[error("execution failed: {0}")]
    ExecutionFailed(String),

    /// The CLI was not started, since that takes an approval only the user can give. A retry
    /// cannot help, another backend can.
    #[error("{0}")]
    NotApproved(String),
}

impl AdapterError {
    /// Returns `true` when the failure is rate-limited, transient, or timed out and eligible for retry/fallback.
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::RateLimited { .. } | Self::Transient(_) | Self::TimedOut { .. }
        )
    }

    /// Returns any server-supplied retry delay (e.g., parsed from HTTP `Retry-After`).
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::RateLimited { retry_after, .. } => *retry_after,
            _ => None,
        }
    }
}

/// Contract implemented by every coding CLI backend adapter.
pub trait CliAdapter {
    fn kind(&self) -> CliKind;

    fn binary_name(&self) -> &'static str {
        self.kind().binary_name()
    }

    fn run(
        &self,
        request: &AdapterRequest,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<(), AdapterError>;

    fn run_with_session(
        &self,
        request: &AdapterRequest,
        resume_session_id: Option<&str>,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<(), AdapterError> {
        let _ = resume_session_id;
        self.run(request, on_event)
    }

    /// Configuration notices to surface before a run starts (for example, an effort fallback).
    fn preflight_notices(&self) -> Vec<String> {
        Vec::new()
    }

    /// What the CLI told the user, outside its answer, during a turn that succeeded.
    fn take_run_notices(&self) -> Vec<String> {
        Vec::new()
    }
}

/// Value passed to `claude --effort` / `agy --effort` for a resolved effort.
///
/// Live overrides (`/effort`, `--effort`) and role/default config are merged by the caller
/// before the adapter is built, so this is a plain mapping with no process-global state.
pub(crate) fn effort_cli_arg(effort: Option<EffortLevel>) -> Option<&'static str> {
    effort.map(EffortLevel::as_str)
}

/// Builds `OPENCODE_CONFIG_CONTENT` with Dingo's mandatory denies merged in.
/// When `delegate_only` is true (Alpha without Solo mode), file
/// mutation tools `edit`/`write`/`patch` are denied while shell stays available.
#[cfg(test)]
pub(crate) fn opencode_permission_config(existing: Option<&str>, delegate_only: bool) -> String {
    let empty = std::collections::BTreeMap::new();
    opencode_runtime_config(existing, delegate_only, &empty, Vec::new())
}

/// Builds `OPENCODE_CONFIG_CONTENT` with Dingo's mandatory permission denies, discovered MCP
/// servers and the `repo_rules` merged into any existing user config.
pub(crate) fn opencode_runtime_config(
    existing: Option<&str>,
    delegate_only: bool,
    servers: &std::collections::BTreeMap<String, crate::mcp::McpServerConfig>,
    repo_rules: Vec<Value>,
) -> String {
    let mut root = existing
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .and_then(|v| match v {
            Value::Object(map) => Some(map),
            _ => None,
        })
        .unwrap_or_default();
    let perm_val = root
        .entry("permission")
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    if !perm_val.is_object() {
        *perm_val = Value::Object(serde_json::Map::new());
    }
    if let Value::Object(perm_obj) = perm_val {
        perm_obj.insert("subagent".to_owned(), Value::String("deny".to_owned()));
        perm_obj.insert("task".to_owned(), Value::String("deny".to_owned()));
        if delegate_only {
            for tool in ["edit", "write", "patch"] {
                perm_obj.insert(tool.to_owned(), Value::String("deny".to_owned()));
            }
            // OpenCode's bash patterns ignore redirections, so no shell pattern is provably
            // read-only: deny bash and delegate through the dingo_session MCP tools.
            perm_obj.insert("bash".to_owned(), Value::String("deny".to_owned()));
        }
    }
    if !repo_rules.is_empty() {
        // OpenCode reads this list after `permission`, and the last match wins.
        let rules = root.entry("permissions").or_insert_with(|| Value::Null);
        if let Value::Array(own) = rules {
            own.extend(repo_rules);
        } else {
            *rules = repo_rules.into();
        }
    }
    if !servers.is_empty() {
        let mcp_val = root
            .entry("mcp")
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        if !mcp_val.is_object() {
            *mcp_val = Value::Object(serde_json::Map::new());
        }
        if let Value::Object(mcp_obj) = mcp_val {
            for (name, cfg) in servers {
                let entry = match cfg
                    .resolved_transport()
                    .unwrap_or(crate::mcp::McpTransportKind::Stdio)
                {
                    crate::mcp::McpTransportKind::Stdio => {
                        let mut command = Vec::new();
                        if !cfg.command.trim().is_empty() {
                            command.push(Value::String(cfg.command.clone()));
                        }
                        command.extend(cfg.args.iter().cloned().map(Value::String));
                        serde_json::json!({
                            "type": "local",
                            "command": command,
                            "enabled": true,
                            "environment": cfg.env,
                        })
                    }
                    crate::mcp::McpTransportKind::Http | crate::mcp::McpTransportKind::Sse => {
                        let mut obj = serde_json::Map::new();
                        obj.insert("type".to_owned(), Value::String("remote".to_owned()));
                        if let Some(url) = cfg.url.as_deref() {
                            obj.insert("url".to_owned(), Value::String(url.to_owned()));
                        }
                        obj.insert("enabled".to_owned(), Value::Bool(true));
                        if !cfg.headers.is_empty() {
                            obj.insert(
                                "headers".to_owned(),
                                serde_json::to_value(&cfg.headers)
                                    .unwrap_or_else(|_| serde_json::json!({})),
                            );
                        }
                        Value::Object(obj)
                    }
                };
                mcp_obj.insert(name.clone(), entry);
            }
        }
    }
    Value::Object(root).to_string()
}

/// Claude Code tools denied to delegate-only Alpha. Native `Bash` is denied outright:
/// Claude/OpenCode command patterns cannot see redirections or dangerous flags, so Alpha
/// delegates through the scoped `dingo_session` MCP tools, which run Dingo's own gate.
pub(crate) const CLAUDE_DELEGATE_DISALLOWED_TOOLS: &str = "Bash,Edit,Write,MultiEdit,NotebookEdit";

/// MCP server name for the scoped Dingo delegation tools.
pub(crate) const DELEGATE_SESSION_SERVER: &str = "dingo_session";

/// The settings Claude Code gets on top of the user's: readable reasoning, since `thinking`
/// blocks arrive empty otherwise, and the rules that apply although the repository's own
/// settings are off.
fn claude_run_settings(
    held_back: Option<&HeldBack>,
    working_dir: &std::path::Path,
    readable: &[PathBuf],
) -> String {
    let mut settings = serde_json::json!({"showThinkingSummaries": true});
    let mut allow: Vec<String> = readable
        .iter()
        .filter_map(|dir| crate::cli_settings::claude_read_rule(dir))
        .collect();
    let mut permissions = serde_json::Map::new();
    if let Some(held) = held_back {
        permissions = held.rules.claude_permissions();
        allow.extend(crate::cli_settings::claude_may_read_skills_above(
            working_dir,
        ));
    }
    if !allow.is_empty() {
        permissions.insert("allow".to_owned(), allow.into());
    }
    if !permissions.is_empty() {
        settings["permissions"] = permissions.into();
    }
    settings.to_string()
}

fn claude_disallowed_tools_arg(delegate_only: bool) -> Option<(&'static str, &'static str)> {
    delegate_only.then_some(("--disallowedTools", CLAUDE_DELEGATE_DISALLOWED_TOOLS))
}

/// MCP server that answers the permission questions of Claude Code.
const APPROVAL_SERVER: &str = "dingo_approval";

/// The folders of pictures that this run may get in a message: its own, the one of a message sent
/// before the session existed, and those of the sessions it was started from.
fn attachment_folders(ctx: &crate::tools::ToolRunContext) -> Vec<PathBuf> {
    let attachments = ctx.data_dir.join("attachments");
    let mut folders = vec![attachments.join("draft"), attachments.join(&ctx.run_id)];
    let db = ctx.data_dir.join("state.db");
    let Some(store) = db
        .is_file()
        .then(|| crate::store::SqliteStore::open(&db).ok())
        .flatten()
    else {
        return folders;
    };
    let mut id = ctx.run_id.clone();
    while let Some(parent) = store
        .get_run(&id)
        .ok()
        .flatten()
        .and_then(|r| r.parent_run_id)
    {
        let folder = attachments.join(&parent);
        if folders.contains(&folder) {
            break;
        }
        folders.push(folder);
        id = parent;
    }
    folders
}

/// For delegate-only Alpha, returns the MCP server that exposes `spawn_subagent`/
/// `read_subagent` through Dingo's gate. Under the daemon it registers a scoped session that
/// must stay alive for the whole CLI turn; without one it serves the daemon-less
/// `delegate-tools` endpoint, which runs tracked `dingo dispatch --parent` calls.
fn delegate_session_server(
    working_dir: &std::path::Path,
) -> Option<(
    Option<crate::session_tools::Registration>,
    crate::mcp::McpServerConfig,
)> {
    let ctx = crate::tools::current_run_context().filter(|c| {
        c.actor.delegate_only
            || (c.actor.bot_id.is_some() && c.approval_handler.is_some())
            || crate::browser::available(c)
    })?;
    let exe = std::env::current_exe().ok()?;
    delegate_endpoint(&ctx, &exe, working_dir)
}

/// The MCP server that passes the calls of a CLI on to the daemon, for one registered scope.
fn session_tools_server(
    ctx: &crate::tools::ToolRunContext,
    exe: &std::path::Path,
    scope: &str,
) -> crate::mcp::McpServerConfig {
    let socket = crate::server::socket_path(&ctx.data_dir);
    crate::mcp::McpServerConfig {
        command: exe.to_string_lossy().into_owned(),
        args: vec![
            "session-tools".to_owned(),
            socket.to_string_lossy().into_owned(),
            scope.to_owned(),
        ],
        ..Default::default()
    }
}

fn delegate_endpoint(
    ctx: &crate::tools::ToolRunContext,
    exe: &std::path::Path,
    working_dir: &std::path::Path,
) -> Option<(
    Option<crate::session_tools::Registration>,
    crate::mcp::McpServerConfig,
)> {
    let command = exe.to_string_lossy().into_owned();
    if ctx.approval_handler.is_some() {
        let registration =
            if ctx.actor.delegate_only || ctx.actor.bot_id.as_deref() == Some("alpha") {
                crate::session_tools::register(ctx, working_dir)
            } else {
                None
            };
        if let Some(registration) = registration
            .or_else(|| crate::session_tools::register_board(ctx, working_dir))
            .or_else(|| crate::session_tools::register_browser(ctx, working_dir))
        {
            let mut server = session_tools_server(ctx, exe, &registration.0);
            if crate::browser::available(ctx) {
                server.args.push("--browser".to_owned());
            }
            return Some((Some(registration), server));
        }
    }
    crate::session_tools::dispatch_allowed(ctx).then(|| {
        let server = crate::mcp::McpServerConfig {
            command,
            args: vec!["delegate-tools".to_owned(), ctx.run_id.clone()],
            env: [(
                "DINGO_DATA_DIR".to_owned(),
                ctx.data_dir.to_string_lossy().into_owned(),
            )]
            .into(),
            ..Default::default()
        };
        (None, server)
    })
}

/// `codex -c` override that mounts a delegation MCP server as `dingo_session`.
fn codex_delegate_config(server: &crate::mcp::McpServerConfig) -> String {
    let tools =
        r#"{spawn_subagent={approval_mode="approve"},read_subagent={approval_mode="approve"}}"#;
    let env = server
        .env
        .iter()
        .map(|(k, v)| format!("{}={}", k, serde_json::json!(v)))
        .collect::<Vec<_>>()
        .join(",");
    format!(
        r#"mcp_servers.{DELEGATE_SESSION_SERVER}={{command={},args={},env={{{env}}},tool_timeout_sec=3600,tools={tools}}}"#,
        serde_json::json!(server.command),
        serde_json::json!(server.args),
    )
}

/// Value passed to `opencode run --variant` for a resolved effort.
///
/// OpenCode variants are provider/model specific and unknown names are ignored, so `low`,
/// `medium` and `high` pass through. The top level is `max` on most models (`xhigh` on a few).
pub(crate) fn opencode_variant(effort: Option<EffortLevel>) -> Option<&'static str> {
    effort.map(|level| match level {
        EffortLevel::XHigh => "max",
        other => other.as_str(),
    })
}

/// Returns the default adapter implementation for the given [`CliKind`].
pub fn adapter_for(kind: CliKind) -> Box<dyn CliAdapter> {
    adapter_for_with_model(kind, None)
}

/// Returns an adapter implementation for `kind`, optionally overriding its target model.
pub fn adapter_for_with_model(kind: CliKind, model: Option<&str>) -> Box<dyn CliAdapter> {
    adapter_for_with_timeouts(kind, model, &TimeoutsConfig::default())
}

/// Returns an adapter for `kind` with an optional model and configured reasoning effort.
pub fn adapter_for_with_model_effort(
    kind: CliKind,
    model: Option<&str>,
    effort: Option<EffortLevel>,
) -> Box<dyn CliAdapter> {
    adapter_for_with_effort(kind, model, effort, &TimeoutsConfig::default())
}

/// Returns an adapter implementation for `kind`, overriding its model and timeout policy.
pub fn adapter_for_with_timeouts(
    kind: CliKind,
    model: Option<&str>,
    timeouts: &TimeoutsConfig,
) -> Box<dyn CliAdapter> {
    adapter_for_with_effort(kind, model, None, timeouts)
}

/// Returns an adapter for `kind` with model, configured reasoning `effort` and timeouts.
///
/// `claude`, `agy` (`--effort`), `opencode` (`--variant`), `claude-oauth` (`output_config.effort`)
/// and `antigravity` (Gemini `thinkingLevel`) honor `effort`. The caller resolves live overrides
/// (`/effort`, `--effort`), role and default config into this single value.
pub fn adapter_for_with_effort(
    kind: CliKind,
    model: Option<&str>,
    effort: Option<EffortLevel>,
    timeouts: &TimeoutsConfig,
) -> Box<dyn CliAdapter> {
    let clean_model = model
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(ToOwned::to_owned);
    let wall = Some(Duration::from_secs(timeouts.agent_wall_secs));
    let idle =
        (timeouts.agent_idle_secs > 0).then(|| Duration::from_secs(timeouts.agent_idle_secs));

    match kind {
        CliKind::Claude => {
            let mut adapter = ClaudeAdapter::new()
                .with_timeouts(wall, idle)
                .with_effort(effort);
            if let Some(m) = clean_model {
                adapter = adapter.with_model(m);
            }
            Box::new(adapter)
        }
        CliKind::OpenCode => {
            let mut adapter = OpenCodeAdapter::new()
                .with_timeouts(wall, idle)
                .with_effort(effort);
            if let Some(m) = clean_model {
                adapter = adapter.with_model(m);
            }
            Box::new(adapter)
        }
        CliKind::ClaudeOauth => Box::new(
            crate::providers::ClaudeOauthAdapter::with_model(clean_model)
                .with_effort(effort)
                .with_timeouts(timeouts.http_connect_secs, timeouts.http_read_secs),
        ),
        CliKind::Antigravity => Box::new(
            crate::providers::AntigravityAdapter::with_model(clean_model)
                .with_effort(effort)
                .with_timeouts(timeouts.http_connect_secs, timeouts.http_read_secs),
        ),
        CliKind::Agy => {
            let mut adapter = AgyAdapter::new()
                .with_timeouts(wall, idle)
                .with_effort(effort);
            if let Some(m) = clean_model {
                adapter = adapter.with_model(m);
            }
            Box::new(adapter)
        }
        CliKind::OpenAi
        | CliKind::OpenRouter
        | CliKind::DeepSeek
        | CliKind::Ollama
        | CliKind::Refuseless => Box::new(
            crate::openai_compat::OpenAiCompatAdapter::for_kind(kind, clean_model.as_deref())
                .with_effort(effort)
                .with_timeouts(timeouts.http_connect_secs, timeouts.http_read_secs),
        ),
        CliKind::Anthropic => Box::new(
            crate::providers::ClaudeOauthAdapter::with_api_key_model(clean_model)
                .with_effort(effort)
                .with_timeouts(timeouts.http_connect_secs, timeouts.http_read_secs),
        ),
        CliKind::Codex => {
            let mut adapter = CodexAdapter::new().with_timeouts(wall, idle);
            adapter.effort = effort;
            if let Some(m) = clean_model {
                adapter = adapter.with_model(m);
            }
            Box::new(adapter)
        }
    }
}

fn agent_command(binary: &str) -> Result<Command, AdapterError> {
    let program = crate::cli_shims::resolve_cli_binary(binary);
    if program == std::path::Path::new(binary) && crate::cli_shims::SHIMMED_CLIS.contains(&binary) {
        return Err(AdapterError::SpawnFailed {
            binary: binary.to_owned(),
            source: std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "CLI not found in Dingo's PATH or known install directories. Check the installation and restart the daemon.",
            ),
        });
    }
    let mut cmd = Command::new(&program);
    let mut path = std::env::var_os("PATH");
    // npm launchers use /usr/bin/env node. Keep the selected runtime behind Dingo's shims.
    if let Some(bin) = program.parent().filter(|p| p.is_absolute()) {
        let dirs = || path.iter().flat_map(std::env::split_paths);
        if !dirs().any(|d| d == bin) && bin.join("node").is_file() {
            if let Ok(extended) =
                std::env::join_paths(std::iter::once(bin.to_owned()).chain(dirs()))
            {
                cmd.env("PATH", &extended);
                path = Some(extended);
            }
        }
    }
    if let Some(ctx) = crate::tools::current_run_context() {
        crate::cli_shims::apply_run_child_env(
            &mut cmd,
            &ctx.run_id,
            &ctx.data_dir,
            path.as_deref(),
        )
        .map_err(|source| AdapterError::SpawnFailed {
            binary: binary.to_owned(),
            source,
        })?;
    }
    Ok(cmd)
}

/// Makes `claude` read no settings, skills, commands or agents of the repository, and returns
/// what to tell it instead. Without them it drops CLAUDE.md as well, so that is added
/// back as the instructions of an extra directory, from which Claude Code loads nothing else
/// while the `project` source is off.
fn leave_out_claude_repo_settings(cmd: &mut Command, working_dir: &std::path::Path) -> Vec<String> {
    const MAX_NAMED: usize = 100;
    cmd.args(["--setting-sources", "user", "--add-dir"])
        .arg(working_dir)
        .env("CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD", "1");
    let home = crate::config::user_home_dir();
    let above = crate::cli_settings::claude_instructions_above(working_dir, home.as_deref());
    let mut told: Vec<String> = above
        .map(|text| format!("Instructions from the folders above:\n{text}"))
        .into_iter()
        .collect();
    let files = crate::cli_settings::instructions_claude_skips(working_dir);
    let mut named: Vec<String> = files
        .iter()
        .take(MAX_NAMED)
        .map(|file| format!("- {}", crate::trust::printable(file)))
        .collect();
    if let Some(more @ 1..) = files.len().checked_sub(MAX_NAMED) {
        named.push(format!(
            "- and {more} more: look for CLAUDE.md in the folder you work in"
        ));
    }
    if !named.is_empty() {
        told.push(format!(
            "These instruction files of the repository are not loaded for you. Read CLAUDE.local.md now if it is listed, and each other one before you work on files in its folder or on the paths it names:\n{}",
            named.join("\n")
        ));
    }
    told
}

/// Makes `opencode` read no configuration of the repository. It also skips AGENTS.md and
/// CLAUDE.md in the directories it starts in and above, which the role instructions carry
/// already. The first name wins over the second, so a value from the user's environment must
/// not stay in place.
fn leave_out_opencode_repo_settings(cmd: &mut Command) {
    cmd.env("OPENCODE_CONFIG_PROJECT_DISABLE", "1")
        .env("OPENCODE_DISABLE_PROJECT_CONFIG", "1");
}

/// Tells `codex` whether to use the repository's settings, for this process only. Without a
/// level `codex exec` leaves them out, but `app-server` marks the repository as trusted, for
/// good, when a turn may write. An explicit level stops that and overrules a level it saved
/// earlier. Every directory with settings of its own is looked up separately.
///
/// At the untrusted level Codex also skips AGENTS.md, which the role instructions carry already,
/// and asks before each command unless the user chose an approval policy. `codex exec` has
/// nobody to ask and would refuse them all, so it gets the policy it has without a level.
fn set_codex_trust(cmd: &mut Command, working_dir: &std::path::Path, is_approved: bool) {
    let level = if is_approved { "trusted" } else { "untrusted" };
    let levels: Vec<String> = crate::cli_settings::codex_project_dirs(working_dir)
        .iter()
        .map(|dir| format!(r#"{}={{trust_level="{level}"}}"#, serde_json::json!(dir)))
        .collect();
    cmd.arg("-c")
        .arg(format!("projects={{{}}}", levels.join(",")));
    if !is_approved && !user_sets_codex_approval_policy() {
        cmd.args(["-c", "approval_policy=\"on-request\""]);
    }
}

/// Whether the user's own Codex configuration has an approval policy.
fn user_sets_codex_approval_policy() -> bool {
    let home = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| Some(crate::config::user_home_dir()?.join(".codex")));
    let config = home
        .and_then(|home| std::fs::read_to_string(home.join("config.toml")).ok())
        .and_then(|raw| toml::from_str::<toml::Table>(&raw).ok())
        .unwrap_or_default();
    config.contains_key("approval_policy")
}

/// MCP servers handed to an external CLI. Repo servers the user has not approved for this
/// project are left out, as the native MCP pool refuses them; [`crate::skipped`] reports them.
fn runnable_mcp_servers(
    working_dir: &std::path::Path,
) -> std::collections::BTreeMap<String, crate::mcp::McpServerConfig> {
    let ctx = crate::tools::current_run_context();
    let project_root = ctx
        .as_ref()
        .map(|c| c.project_root.clone())
        .unwrap_or_else(|| working_dir.to_path_buf());
    let data_dir = ctx
        .map(|c| c.data_dir)
        .or_else(|| crate::config::resolve_data_dir().ok());
    crate::mcp::discover_runnable_mcp_servers_with(
        crate::config::user_home_dir().as_deref(),
        &project_root,
        data_dir.as_deref(),
    )
    .servers
}

fn cli_mode(ctx: &crate::tools::ToolRunContext) -> PermissionMode {
    if ctx.read_only {
        PermissionMode::ReadOnly
    } else {
        ctx.permission_policy.mode
    }
}

fn approve_cli(
    ctx: &crate::tools::ToolRunContext,
    binary: &str,
    workspace: &std::path::Path,
) -> Result<(), AdapterError> {
    if cli_mode(ctx) != PermissionMode::Ask {
        return Ok(());
    }
    let Some(handler) = &ctx.approval_handler else {
        return Err(AdapterError::ExecutionFailed(format!("{binary} requires approval. Open the session through the Dingo daemon to approve this turn.")));
    };
    let approved=handler(ApprovalRequest {
        request_id:uuid::Uuid::new_v4().to_string(),
        run_id:ctx.run_id.clone(),
        tool_name:"external_cli".into(),
        summary:format!("Allow one {binary} turn in {}? The CLI may edit files and run commands under its own policy.",workspace.display()),
        input_preview:workspace.display().to_string(),
        input_json: String::new(),
    });
    if approved {
        Ok(())
    } else {
        Err(AdapterError::ExecutionFailed(format!(
            "Dingo denied this {binary} turn"
        )))
    }
}

/// Adapter for Claude Code (`claude -p --output-format stream-json --verbose`).
///
/// **Security note:** External CLIs (`claude`, `opencode`, `agy`) manage their own built-in
/// tool execution and do **not** enforce Dingo's `.dingo/permissions.toml` `deny_bash` or
/// `deny_paths` rules. Use native API adapters (`claude-oauth`, `antigravity`) when strict
/// Dingo tool-policy enforcement is required.
#[derive(Debug, Clone)]
pub struct ClaudeAdapter {
    binary_override: Option<PathBuf>,
    model_override: Option<String>,
    effort: Option<EffortLevel>,
    wall_timeout: Option<Duration>,
    idle_timeout: Option<Duration>,
}

impl Default for ClaudeAdapter {
    fn default() -> Self {
        let t = TimeoutsConfig::default();
        Self {
            binary_override: None,
            model_override: None,
            effort: None,
            wall_timeout: Some(Duration::from_secs(t.agent_wall_secs)),
            idle_timeout: Some(Duration::from_secs(t.agent_idle_secs)),
        }
    }
}

impl ClaudeAdapter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_binary(binary: PathBuf) -> Self {
        Self {
            binary_override: Some(binary),
            ..Self::default()
        }
    }

    /// Sets the configured reasoning effort (`None` keeps the CLI default).
    pub fn with_effort(mut self, effort: Option<EffortLevel>) -> Self {
        self.effort = effort;
        self
    }

    pub fn with_model(mut self, model: String) -> Self {
        self.model_override = Some(model);
        self
    }

    pub fn with_timeouts(mut self, wall: Option<Duration>, idle: Option<Duration>) -> Self {
        self.wall_timeout = wall;
        self.idle_timeout = idle;
        self
    }

    fn binary(&self) -> &str {
        self.binary_override
            .as_deref()
            .and_then(|p| p.to_str())
            .unwrap_or("claude")
    }
}

impl CliAdapter for ClaudeAdapter {
    fn kind(&self) -> CliKind {
        CliKind::Claude
    }

    fn run(
        &self,
        request: &AdapterRequest,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<(), AdapterError> {
        self.run_with_session(request, None, on_event)
    }

    fn run_with_session(
        &self,
        request: &AdapterRequest,
        resume_session_id: Option<&str>,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<(), AdapterError> {
        let mut mcp_servers = runnable_mcp_servers(&request.working_dir);
        let delegate_session = delegate_session_server(&request.working_dir).map(|(reg, srv)| {
            mcp_servers.insert(DELEGATE_SESSION_SERVER.to_owned(), srv);
            reg
        });
        let context = crate::tools::current_run_context();
        let approvals = context.as_ref().and_then(|ctx| {
            let scope = crate::session_tools::register_approvals(ctx, &request.working_dir)?;
            mcp_servers.insert(
                APPROVAL_SERVER.to_owned(),
                session_tools_server(ctx, &std::env::current_exe().ok()?, &scope.0),
            );
            Some(scope)
        });
        let readable = context.as_ref().map(attachment_folders).unwrap_or_default();
        let mcp_json = crate::mcp::to_claude_mcp_config_json(&mcp_servers);

        let held_back = held_back_for_run(CliKind::Claude, &request.working_dir);
        let mut cmd = agent_command(self.binary())?;
        cmd.arg("-p")
            .arg("--output-format")
            .arg("stream-json")
            .arg("--verbose")
            .arg("--strict-mcp-config")
            .arg("--mcp-config")
            .arg(&mcp_json)
            .arg("--settings")
            .arg(claude_run_settings(
                held_back.as_ref(),
                &request.working_dir,
                &readable,
            ));
        if approvals.is_some() {
            cmd.arg("--permission-prompt-tool").arg(format!(
                "mcp__{APPROVAL_SERVER}__{}",
                crate::session_tools::APPROVAL_TOOL
            ));
        }
        let mut instructions: Vec<String> = request.role_instructions.iter().cloned().collect();
        if held_back.is_some() {
            instructions.extend(leave_out_claude_repo_settings(
                &mut cmd,
                &request.working_dir,
            ));
        }

        if let Some(ctx) = context {
            cmd.arg("--permission-mode").arg(match cli_mode(&ctx) {
                PermissionMode::ReadOnly => "plan",
                PermissionMode::Auto | PermissionMode::Ask => "acceptEdits",
            });
            if let Some((flag, tools)) = claude_disallowed_tools_arg(ctx.actor.delegate_only) {
                cmd.arg(flag).arg(tools);
            }
            if delegate_session.is_some() {
                // Dingo's own gate checks each of these calls.
                cmd.arg("--allowedTools")
                    .arg(format!("mcp__{DELEGATE_SESSION_SERVER}"));
            }
        }
        if let Some(ref model) = self.model_override {
            cmd.arg("--model").arg(model);
        }

        if let Some(level) = effort_cli_arg(self.effort) {
            cmd.arg("--effort").arg(level);
        }

        if let Some(sid) = resume_session_id.map(str::trim).filter(|s| !s.is_empty()) {
            cmd.arg("--resume").arg(sid);
        }

        let instructions = instructions.join("\n\n");
        let instructions = instructions.trim();
        let mut _instruction_file = None;
        if cfg!(windows) || instructions.len() > MAX_ARGUMENT_BYTES {
            if !instructions.is_empty() {
                let file = InstructionFile::write(instructions)?;
                cmd.arg("--append-system-prompt-file").arg(&file.0);
                _instruction_file = Some(file);
            }
        } else if !instructions.is_empty() {
            cmd.arg("--append-system-prompt").arg(instructions);
        }

        // Without a prompt argument `claude -p` reads it from stdin.
        cmd.current_dir(&request.working_dir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut parser = ClaudeStreamParser::default();
        let res = run_streaming_command_with_timeouts(
            self.binary(),
            cmd,
            &request.prompt,
            self.wall_timeout,
            self.idle_timeout,
            |line| parser.parse_line(line),
            on_event,
        );
        for ev in parser.flush() {
            on_event(ev);
        }
        res
    }
}

/// Adapter for OpenCode (`opencode run --format json`).
///
/// **Security note:** External CLIs (`claude`, `opencode`, `agy`) manage their own built-in
/// tool execution and do **not** enforce Dingo's `.dingo/permissions.toml` `deny_bash` or
/// `deny_paths` rules. Use native API adapters (`claude-oauth`, `antigravity`) when strict
/// Dingo tool-policy enforcement is required.
#[derive(Debug, Clone)]
pub struct OpenCodeAdapter {
    binary_override: Option<PathBuf>,
    model_override: Option<String>,
    effort: Option<EffortLevel>,
    home_override: Option<PathBuf>,
    wall_timeout: Option<Duration>,
    idle_timeout: Option<Duration>,
}

impl Default for OpenCodeAdapter {
    fn default() -> Self {
        let t = TimeoutsConfig::default();
        Self {
            binary_override: None,
            model_override: None,
            effort: None,
            home_override: None,
            wall_timeout: Some(Duration::from_secs(t.agent_wall_secs)),
            idle_timeout: Some(Duration::from_secs(t.agent_idle_secs)),
        }
    }
}

impl OpenCodeAdapter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_binary(binary: PathBuf) -> Self {
        Self {
            binary_override: Some(binary),
            ..Self::default()
        }
    }

    pub fn with_model(mut self, model: String) -> Self {
        self.model_override = Some(model);
        self
    }

    /// Sets the reasoning effort, appended to `--model` as `#variant` when a model is set.
    pub fn with_effort(mut self, effort: Option<EffortLevel>) -> Self {
        self.effort = effort;
        self
    }

    /// Overrides the home directory used to read `~/.cache/opencode/models.json`.
    pub fn with_home(mut self, home: PathBuf) -> Self {
        self.home_override = Some(home);
        self
    }

    pub fn with_timeouts(mut self, wall: Option<Duration>, idle: Option<Duration>) -> Self {
        self.wall_timeout = wall;
        self.idle_timeout = idle;
        self
    }

    fn binary(&self) -> &str {
        self.binary_override
            .as_deref()
            .and_then(|p| p.to_str())
            .unwrap_or("opencode")
    }

    fn resolve_model_arg(&self, model: &str) -> crate::config::OpencodeVariantResolution {
        match self.home_override.as_deref() {
            Some(home) => {
                crate::config::resolve_opencode_variant_with_home(Some(home), model, self.effort)
            }
            None => crate::config::resolve_opencode_variant(model, self.effort),
        }
    }
}

impl CliAdapter for OpenCodeAdapter {
    fn kind(&self) -> CliKind {
        CliKind::OpenCode
    }

    fn preflight_notices(&self) -> Vec<String> {
        let Some(model) = self.model_override.as_deref() else {
            return Vec::new();
        };
        self.resolve_model_arg(model).warning.into_iter().collect()
    }

    fn run(
        &self,
        request: &AdapterRequest,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<(), AdapterError> {
        self.run_with_session(request, None, on_event)
    }

    fn run_with_session(
        &self,
        request: &AdapterRequest,
        resume_session_id: Option<&str>,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<(), AdapterError> {
        let has_resume = resume_session_id
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());
        let prompt = if has_resume {
            request.prompt.clone()
        } else {
            match request
                .role_instructions
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(instructions) => format!("{instructions}\n\n{}", request.prompt),
                None => request.prompt.clone(),
            }
        };

        let mut mcp_servers = runnable_mcp_servers(&request.working_dir);
        let _delegate_session = delegate_session_server(&request.working_dir).map(|(reg, srv)| {
            mcp_servers.insert(DELEGATE_SESSION_SERVER.to_owned(), srv);
            reg
        });
        let mode = crate::tools::current_run_context().map(|ctx| cli_mode(&ctx));
        let held_back = held_back_for_run(CliKind::OpenCode, &request.working_dir);
        let mut rules = held_back.as_ref().map_or_else(Vec::new, |held| {
            let is_plan = mode == Some(PermissionMode::ReadOnly);
            let is_auto = mode == Some(PermissionMode::Auto);
            held.rules.opencode_permissions(is_plan, is_auto)
        });
        // OpenCode puts each skill it may use into every request, with its full description.
        if let Some(ctx) = crate::tools::current_run_context() {
            let off = crate::skills::switched_off_skills(Some(&ctx.data_dir), &ctx.project_root);
            rules.extend(off.into_iter().map(
                |name| serde_json::json!({"action": "skill", "resource": name, "effect": "deny"}),
            ));
        }
        let mut cmd = agent_command(self.binary())?;
        cmd.current_dir(&request.working_dir)
            .arg("run")
            // Without this the user's background service does the work. It does not see the
            // variables that leave out the repository's settings, and would run its plugins.
            .arg("--standalone")
            .arg("--format")
            .arg("json")
            .arg("--thinking")
            .env(
                "OPENCODE_CONFIG_CONTENT",
                opencode_runtime_config(
                    std::env::var("OPENCODE_CONFIG_CONTENT").ok().as_deref(),
                    crate::tools::current_run_context().is_some_and(|ctx| ctx.actor.delegate_only),
                    &mcp_servers,
                    rules,
                ),
            );
        if held_back.is_some() {
            leave_out_opencode_repo_settings(&mut cmd);
        }
        match mode {
            Some(PermissionMode::Auto) => {
                cmd.arg("--auto");
            }
            Some(PermissionMode::ReadOnly) => {
                cmd.args(["--agent", "plan"]);
            }
            Some(PermissionMode::Ask) | None => {}
        }

        if let Some(ref model) = self.model_override {
            let resolution = self.resolve_model_arg(model);
            cmd.arg("--model").arg(resolution.model_arg);
        }

        if let Some(sid) = resume_session_id.map(str::trim).filter(|s| !s.is_empty()) {
            cmd.arg("--session").arg(sid);
        }

        // Without a message argument `opencode run` reads it from stdin.
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

        let fallback_model = self
            .model_override
            .as_deref()
            .map(|m| m.split('#').next().unwrap_or(m).trim().to_owned())
            .filter(|m| !m.is_empty())
            .or_else(|| crate::config::resolve_provider_default_model(CliKind::OpenCode));
        let mut forward = |mut ev: AgentEvent| {
            if let AgentEvent::Started { ref mut model, .. } = ev {
                if model.is_none() {
                    *model = fallback_model.clone();
                }
            }
            on_event(ev);
        };

        run_streaming_command_with_timeouts(
            self.binary(),
            cmd,
            &prompt,
            self.wall_timeout,
            self.idle_timeout,
            parse_opencode_line,
            &mut forward,
        )
    }
}

/// Adapter for Google's Antigravity CLI
/// (`agy -p --output-format stream-json [--model M] [--conversation ID]`).
///
/// **Security note:** External CLIs (`claude`, `opencode`, `agy`) manage their own built-in
/// tool execution and do **not** enforce Dingo's `.dingo/permissions.toml` `deny_bash` or
/// `deny_paths` rules. Use native API adapters (`claude-oauth`, `antigravity`) when strict
/// Dingo tool-policy enforcement is required.
#[derive(Debug, Clone)]
pub struct AgyAdapter {
    binary_override: Option<PathBuf>,
    model_override: Option<String>,
    effort: Option<EffortLevel>,
    wall_timeout: Option<Duration>,
    idle_timeout: Option<Duration>,
    /// See [`CliAdapter::take_run_notices`].
    notices: Arc<Mutex<Vec<String>>>,
}

impl Default for AgyAdapter {
    fn default() -> Self {
        let t = TimeoutsConfig::default();
        Self {
            binary_override: None,
            model_override: None,
            effort: None,
            wall_timeout: Some(Duration::from_secs(t.agent_wall_secs)),
            idle_timeout: Some(Duration::from_secs(t.agent_idle_secs)),
            notices: Arc::default(),
        }
    }
}

impl AgyAdapter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_binary(binary: PathBuf) -> Self {
        Self {
            binary_override: Some(binary),
            ..Self::default()
        }
    }

    /// Sets the configured reasoning effort (`None` keeps the CLI default).
    pub fn with_effort(mut self, effort: Option<EffortLevel>) -> Self {
        self.effort = effort;
        self
    }

    pub fn with_model(mut self, model: String) -> Self {
        self.model_override = Some(model);
        self
    }

    pub fn with_timeouts(mut self, wall: Option<Duration>, idle: Option<Duration>) -> Self {
        self.wall_timeout = wall;
        self.idle_timeout = idle;
        self
    }

    fn binary(&self) -> &str {
        self.binary_override
            .as_deref()
            .and_then(|p| p.to_str())
            .unwrap_or("agy")
    }
}

/// Maps Dingo's permission state onto `agy` CLI flags. Auto and Ask both use
/// `accept-edits` (as Claude uses `acceptEdits`): edits go through, anything else
/// prompts. Ask additionally needs a per-turn approval in [`approve_cli`].
fn agy_permission_args(
    read_only: bool,
    mode: crate::permissions::PermissionMode,
) -> Vec<&'static str> {
    use crate::permissions::PermissionMode;
    if read_only {
        return vec!["--mode", "plan"];
    }
    match mode {
        PermissionMode::Auto | PermissionMode::Ask => vec!["--mode", "accept-edits"],
        PermissionMode::ReadOnly => vec!["--mode", "plan"],
    }
}

/// Adds the tracked delegation instruction for delegate-only Alpha on Agy. Agy has no
/// per-session MCP config or tool allowlist, so its `run_command` tool calling Dingo's
/// dispatch CLI is the supported non-blocking delegation path.
pub(crate) fn agy_delegate_prompt(prompt: &str) -> String {
    format!(
        "Delegate-only mode: do not edit files directly. Delegate every task by calling run_command with:\n\
         \"${{DINGO_BIN:-dingo}}\" dispatch --parent \"$DINGO_RUN_ID\" --role worker --wait -- \"<task>\"\n\
         This is the supported delegation path in this session.\n\n{prompt}"
    )
}

/// Resolves `agy` CLI permission flags from an optional [`crate::tools::ToolRunContext`].
/// Defaults to `PermissionMode::Ask` when absent. Delegate-only Alpha always runs in plan mode.
/// agy has no per-session tool allowlist or MCP config, so plan mode keeps its `run_command`
/// tool and Alpha delegates with `dingo dispatch --parent "$DINGO_RUN_ID"` from the shell.
/// Plan mode is a planning hint, not a write barrier: agy cannot enforce delegate-only.
fn resolve_agy_permission_args(ctx: Option<&crate::tools::ToolRunContext>) -> Vec<&'static str> {
    let (read_only, mode) = ctx
        .map(|c| {
            (
                c.read_only || c.actor.delegate_only,
                c.permission_policy.mode,
            )
        })
        .unwrap_or((false, crate::permissions::PermissionMode::Ask));
    agy_permission_args(read_only, mode)
}

impl CliAdapter for AgyAdapter {
    fn kind(&self) -> CliKind {
        CliKind::Agy
    }

    fn run(
        &self,
        request: &AdapterRequest,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<(), AdapterError> {
        self.run_with_session(request, None, on_event)
    }

    fn run_with_session(
        &self,
        request: &AdapterRequest,
        resume_session_id: Option<&str>,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<(), AdapterError> {
        // agy runs the repository's hooks, MCP servers and plugins without asking when it
        // prints, and neither an option, a setting nor its trust list stops that.
        let held_back = held_back_for_run(CliKind::Agy, &request.working_dir);
        if let Some(held) = held_back.filter(HeldBack::is_noticeable) {
            return Err(AdapterError::NotApproved(held.notice()));
        }
        let has_resume = resume_session_id
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());
        let prompt = if has_resume {
            request.prompt.clone()
        } else {
            match request
                .role_instructions
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(instructions) => format!("{instructions}\n\n{}", request.prompt),
                None => request.prompt.clone(),
            }
        };
        let prompt = if crate::tools::current_run_context().is_some_and(|c| c.actor.delegate_only) {
            agy_delegate_prompt(&prompt)
        } else {
            prompt
        };

        let ctx = crate::tools::current_run_context();

        let mut cmd = agent_command(self.binary())?;
        cmd.arg("--output-format").arg("stream-json");
        cmd.args(resolve_agy_permission_args(ctx.as_ref()));

        if let Some(ref model) = self.model_override {
            cmd.arg("--model").arg(model);
        }

        if let Some(level) = effort_cli_arg(self.effort) {
            cmd.arg("--effort").arg(level);
        }

        if let Some(sid) = resume_session_id.map(str::trim).filter(|s| !s.is_empty()) {
            cmd.arg("--conversation").arg(sid);
        }

        // agy reads a prompt from stdin only as a stream of messages, which older versions do not
        // know and in which it refuses slash commands. So only a prompt that is too long goes there.
        let mut input = None;
        if prompt.len() > MAX_AGY_ARGUMENT_BYTES {
            cmd.args(["--input-format", "stream-json"]);
            let message = serde_json::json!({"event": "user", "message": {"content": prompt}});
            input = Some(format!("{message}\n"));
        } else {
            cmd.arg("--print").arg(prompt);
        }
        cmd.current_dir(&request.working_dir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut parser = AgyStreamParser::default();
        let stderr = run_cli_stream(
            self.binary(),
            cmd,
            input,
            self.wall_timeout,
            self.idle_timeout,
            Stream::Lines(&mut |line| parser.parse_line(line)),
            on_event,
        )?;
        // Without a terminal agy denies what it would ask about, says so on stderr, and still
        // exits 0.
        if let Some(notice) = plain_notice(&stderr) {
            if let Ok(mut notices) = self.notices.lock() {
                notices.push(notice);
            }
        }
        Ok(())
    }

    fn take_run_notices(&self) -> Vec<String> {
        self.notices
            .lock()
            .map(|mut notices| std::mem::take(&mut *notices))
            .unwrap_or_default()
    }
}

/// Codex app-server for interactive daemon turns, exec for unattended and read-only runs.
#[derive(Debug, Clone)]
pub struct CodexAdapter {
    binary_override: Option<PathBuf>,
    model_override: Option<String>,
    effort: Option<EffortLevel>,
    wall_timeout: Option<Duration>,
    idle_timeout: Option<Duration>,
}

impl Default for CodexAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl CodexAdapter {
    pub fn new() -> Self {
        Self {
            binary_override: None,
            model_override: None,
            effort: None,
            wall_timeout: None,
            idle_timeout: None,
        }
    }

    pub fn with_binary(binary: impl Into<PathBuf>) -> Self {
        Self {
            binary_override: Some(binary.into()),
            model_override: None,
            effort: None,
            wall_timeout: None,
            idle_timeout: None,
        }
    }

    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        let m = model.into();
        let trimmed = m.trim();
        self.model_override = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        self
    }

    pub fn with_timeouts(mut self, wall: Option<Duration>, idle: Option<Duration>) -> Self {
        self.wall_timeout = wall;
        self.idle_timeout = idle;
        self
    }

    fn binary(&self) -> &str {
        self.binary_override
            .as_deref()
            .and_then(|p| p.to_str())
            .unwrap_or("codex")
    }
}

// Only these turn-scoped MCP operations delegate their permission checks to Dingo.
fn codex_session_config(
    exe: &std::path::Path,
    socket: &std::path::Path,
    turn: &str,
    browser: bool,
) -> String {
    let flag = if browser { r#","--browser""# } else { "" };
    let tools: Vec<String> = crate::session_tools::names()
        .iter()
        .map(|name| format!(r#"{name}={{approval_mode="approve"}}"#))
        .collect();
    let tools = format!("{{{}}}", tools.join(","));
    format!(
        r#"mcp_servers.dingo_session={{command={},args=["session-tools",{},{}{flag}],tool_timeout_sec=620,tools={tools}}}"#,
        serde_json::json!(exe.to_string_lossy()),
        serde_json::json!(socket.to_string_lossy()),
        serde_json::json!(turn)
    )
}

/// How Codex gets the network when a command needs it.
const CODEX_NETWORK: &str = "Commands have no network. When one needs it, run it with `sandbox_permissions: \"with_additional_permissions\"` and `additional_permissions: {\"network\": {\"enabled\": true}}`: the user is asked. `require_escalated` only lifts the limits on files.";

/// `codex exec` does not say which profile it uses, so this runs a command in it first.
#[cfg(target_os = "macos")]
fn check_codex_profile(
    binary: &str,
    data_dir: &std::path::Path,
    working_dir: &std::path::Path,
) -> Result<(), AdapterError> {
    let mut cmd = agent_command(binary)?;
    for value in crate::sandbox::codex_profile(data_dir, false, None)
        .map_err(AdapterError::ExecutionFailed)?
    {
        cmd.arg("-c").arg(value);
    }
    let output = cmd
        .args([
            "sandbox",
            "-P",
            crate::sandbox::CODEX_PROFILE,
            "/usr/bin/true",
        ])
        .current_dir(working_dir)
        .stdin(Stdio::null())
        .output()
        .map_err(|source| AdapterError::SpawnFailed {
            binary: binary.to_owned(),
            source,
        })?;
    if output.status.success() {
        Ok(())
    } else {
        Err(AdapterError::ExecutionFailed(
            codex_app::OLD_CODEX.to_owned(),
        ))
    }
}

impl CliAdapter for CodexAdapter {
    fn kind(&self) -> CliKind {
        CliKind::Codex
    }

    fn run(
        &self,
        request: &AdapterRequest,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<(), AdapterError> {
        self.run_with_session(request, None, on_event)
    }

    fn run_with_session(
        &self,
        request: &AdapterRequest,
        resume_session_id: Option<&str>,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<(), AdapterError> {
        let mut prompt = request.prompt.clone();
        let resume_session_id = resume_session_id.map(str::trim).filter(|s| !s.is_empty());
        let instructions = request
            .role_instructions
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let ctx = crate::tools::current_run_context();
        let read_only = ctx
            .as_ref()
            .is_some_and(|c| cli_mode(c) == PermissionMode::ReadOnly);

        let delegate_only = ctx.as_ref().is_some_and(|c| c.actor.delegate_only);
        let mut cmd = agent_command(self.binary())?;
        cmd.current_dir(&request.working_dir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Codex refuses a folder it reaches through a link.
        let working_dir = std::fs::canonicalize(&request.working_dir)
            .unwrap_or_else(|_| request.working_dir.clone());
        #[cfg(target_os = "macos")]
        if let Some(context) = &ctx {
            cmd.current_dir(&working_dir);
            let may_write = !read_only && !delegate_only;
            let build_cache = crate::workspace::shared_cargo_target_dir(
                &context.project_root,
                &request.working_dir,
            );
            let profile = crate::sandbox::codex_profile(&context.data_dir, may_write, build_cache)
                .map_err(AdapterError::ExecutionFailed)?;
            let servers = crate::sandbox::codex_guarded_servers(&context.data_dir)
                .map_err(AdapterError::ExecutionFailed)?;
            for value in profile.into_iter().chain(servers) {
                cmd.arg("-c").arg(value);
            }
        }
        let held_back = held_back_for_run(CliKind::Codex, &request.working_dir);
        set_codex_trust(&mut cmd, &request.working_dir, held_back.is_none());
        if let Some(text) = held_back.and_then(|_| codex_overrides(&request.working_dir)) {
            prompt = format!(
                "Follow these files instead of the AGENTS.md in the same folder:\n{text}\n\n{prompt}"
            );
        }

        if let Some(context) = &ctx {
            if context.approval_handler.is_some() {
                if let Some(scope) = crate::session_tools::register(context, &request.working_dir)
                    .or_else(|| crate::session_tools::register_board(context, &request.working_dir))
                    .or_else(|| {
                        crate::session_tools::register_browser(context, &request.working_dir)
                    })
                {
                    let exe = std::env::current_exe()?;
                    let socket = crate::server::socket_path(&context.data_dir);
                    if cfg!(target_os = "macos") {
                        // Otherwise a command gets no network, even when the user allows it.
                        cmd.args(["-c", "features.exec_permission_approvals=true"]);
                        prompt = format!("{CODEX_NETWORK}\n\n{prompt}");
                    }
                    cmd.arg("app-server")
                        .args(["-c", "approvals_reviewer=\"user\""])
                        .arg("-c")
                        .arg(codex_session_config(
                            &exe,
                            &socket,
                            &scope.0,
                            crate::browser::available(context),
                        ));
                    if !scope.0.starts_with("board-") && !scope.0.starts_with("browser-") {
                        prompt = format!("For delegation use the dingo_session MCP tools spawn_subagent and read_subagent instead of shell dispatch. For locked offline Cargo workspace tests needing TCP or sandbox support use project_tests. Report unavailable tools or denied permissions.\n\n{prompt}");
                    }
                    let mut turn = codex_app::Turn::new(
                        self,
                        if cfg!(target_os = "macos") {
                            &working_dir
                        } else {
                            &request.working_dir
                        },
                        resume_session_id,
                        instructions,
                        prompt,
                    );
                    return run_cli_stream(
                        self.binary(),
                        cmd,
                        None,
                        self.wall_timeout,
                        self.idle_timeout,
                        Stream::Codex(&mut turn),
                        on_event,
                    )
                    .map(drop);
                }
            }
        }

        // The read-only sandbox blocks `dingo dispatch` from the shell, so delegate-only
        // Alpha delegates through the daemon-less MCP endpoint instead.
        let _delegate_session = ctx
            .as_ref()
            .filter(|c| c.actor.delegate_only)
            .and_then(|c| delegate_endpoint(c, &std::env::current_exe().ok()?, &request.working_dir))
            .map(|(registration, server)| {
                cmd.arg("-c").arg(codex_delegate_config(&server));
                prompt = format!("For delegation use the {DELEGATE_SESSION_SERVER} MCP tools spawn_subagent and read_subagent; the shell is read-only.\n\n{prompt}");
                registration
            });
        #[cfg(target_os = "macos")]
        if let Some(context) = &ctx {
            check_codex_profile(self.binary(), &context.data_dir, &request.working_dir)?;
        }
        // Nobody can answer a question here, so Codex refuses what it would ask about. The
        // settings of the user may name a model to answer instead.
        cmd.args(["-c", "approvals_reviewer=\"user\""])
            .args(["exec", "--json"]);
        // This older setting would replace the profile from above.
        if !crate::sandbox::needs_database_guard() {
            cmd.arg("--sandbox").arg(if read_only || delegate_only {
                "read-only"
            } else {
                "workspace-write"
            });
        }
        if let Some(effort) = self.effort {
            cmd.arg("-c")
                .arg(format!("model_reasoning_effort=\"{}\"", effort.as_str()));
        }
        if let Some(ref model) = self.model_override {
            cmd.arg("--model").arg(model);
        }
        if let Some(text) = instructions {
            // Codex keeps developer instructions with the thread, also when it compacts it.
            // Text in the prompt would go out again with every turn.
            if text.len() <= MAX_ARGUMENT_BYTES {
                cmd.arg("-c").arg(format!(
                    "developer_instructions={}",
                    serde_json::json!(text)
                ));
            } else if resume_session_id.is_none() {
                prompt = format!("{text}\n\n{prompt}");
            }
        }
        if let Some(sid) = resume_session_id {
            cmd.arg("resume").arg(sid);
        }
        // `-` makes Codex read the prompt from stdin.
        cmd.arg("-");

        run_streaming_command_with_timeouts(
            self.binary(),
            cmd,
            &prompt,
            self.wall_timeout,
            self.idle_timeout,
            parse_codex_line,
            &mut |mut event| {
                if let AgentEvent::Started { model, .. } = &mut event {
                    model.clone_from(&self.model_override);
                }
                on_event(event);
            },
        )
    }
}

/// Parses a single JSONL line emitted by `codex exec --json`.
pub fn parse_codex_line(line: &str) -> Vec<AgentEvent> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
        return Vec::new();
    };
    let kind = val.get("type").and_then(Value::as_str).unwrap_or("");
    let mut events = Vec::new();
    match kind {
        "thread.started" => {
            let sid = val
                .get("thread_id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            events.push(AgentEvent::Started {
                cli: CliKind::Codex,
                model: None,
                session_id: sid,
            });
        }
        "item.completed" => {
            codex_item(&val["item"], &mut |ev| events.push(ev));
        }
        "turn.completed" => {
            if let Some(usage) = val.get("usage") {
                // Codex includes cache hits in input_tokens. Dingo tracks them separately.
                let total = usage["input_tokens"].as_u64().unwrap_or(0);
                let cached = usage["cached_input_tokens"].as_u64().unwrap_or(0);
                events.push(AgentEvent::Usage {
                    input_tokens: total.saturating_sub(cached),
                    output_tokens: usage["output_tokens"].as_u64().unwrap_or(0),
                    cache_read_tokens: cached,
                    cache_write_tokens: 0,
                    cumulative: true,
                });
            }
            events.push(AgentEvent::Completed { summary: None });
        }
        "error" | "turn.failed" => {
            let msg = val
                .get("message")
                .or_else(|| val.pointer("/error/message"))
                .and_then(Value::as_str)
                .unwrap_or("codex error")
                .to_owned();
            events.push(AgentEvent::Failed { message: msg });
        }
        _ => {}
    }
    events
}

/// `codex exec` puts the summary in `text`, app-server in `summary` as strings or
/// `summary_text` parts. Encrypted reasoning has neither.
fn codex_reasoning_text(item: &Value) -> String {
    if let Some(text) = item["text"].as_str() {
        return text.trim().to_owned();
    }
    item["summary"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| part.as_str().or_else(|| part["text"].as_str()))
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn codex_item(item: &Value, emit: &mut dyn FnMut(AgentEvent)) {
    match item.get("type").and_then(Value::as_str).unwrap_or("") {
        "agent_message" | "agentMessage" => {
            if let Some(text) = item
                .get("text")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                emit(AgentEvent::TextDelta {
                    text: text.to_owned(),
                });
            }
        }
        "reasoning" => emit(AgentEvent::Thinking {
            text: codex_reasoning_text(item),
        }),
        "mcp_tool_call" | "mcpToolCall" if item["server"] == "dingo_session" => {
            let name = item["tool"].as_str().unwrap_or("dingo_session").to_owned();
            emit(AgentEvent::ToolCall {
                name: name.clone(),
                input: item["arguments"].clone(),
            });
            let result = &item["result"];
            let error = item["error"]["message"].as_str();
            let output = error
                .or_else(|| result["content"][0]["text"].as_str())
                .unwrap_or_default();
            emit(AgentEvent::ToolResult {
                name,
                output: output.to_owned(),
                is_error: error.is_some()
                    || result["isError"] == true
                    || result["is_error"] == true
                    || item["status"] == "failed",
            });
        }
        "file_change" | "fileChange" => {
            let failed = matches!(item["status"].as_str(), Some("failed" | "declined"));
            for change in item["changes"].as_array().into_iter().flatten() {
                emit(AgentEvent::ToolCall {
                    name: "edit".to_owned(),
                    input: serde_json::json!({ "path": change["path"] }),
                });
                emit(AgentEvent::ToolResult {
                    name: "edit".to_owned(),
                    output: change["diff"].as_str().unwrap_or_default().to_owned(),
                    is_error: failed,
                });
            }
        }
        "command_execution" | "commandExecution" => {
            let cmd = item.get("command").and_then(Value::as_str).unwrap_or("");
            emit(AgentEvent::ToolCall {
                name: "bash".to_owned(),
                input: serde_json::json!({ "command": cmd }),
            });
            let out = item
                .get("aggregated_output")
                .or_else(|| item.get("aggregatedOutput"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let exit = item
                .get("exit_code")
                .or_else(|| item.get("exitCode"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            emit(AgentEvent::ToolResult {
                name: "bash".to_owned(),
                output: if out.is_empty() && item["status"] == "declined" {
                    "permission denied".to_owned()
                } else {
                    out.to_owned()
                },
                is_error: exit != 0
                    || matches!(item["status"].as_str(), Some("failed" | "declined")),
            });
        }
        _ => {}
    }
}

/// Parses a single NDJSON line from `agy --output-format stream-json`.
pub fn parse_agy_line(line: &str) -> Vec<AgentEvent> {
    let Ok(val) = serde_json::from_str::<Value>(line.trim()) else {
        return Vec::new();
    };
    let str_at = |v: &Value, key: &str| v.get(key).and_then(Value::as_str).map(ToOwned::to_owned);

    match val.get("event").and_then(Value::as_str) {
        Some("init") => {
            let init = val.get("init").cloned().unwrap_or(Value::Null);
            vec![AgentEvent::Started {
                cli: CliKind::Agy,
                model: str_at(&init, "model"),
                session_id: str_at(&val, "conversation_id"),
            }]
        }
        Some("step_update") => {
            let Some(step) = val.get("step_update") else {
                return Vec::new();
            };
            let state = step.get("state").and_then(Value::as_str).unwrap_or("");
            match step.get("step_type").and_then(Value::as_str) {
                Some("agent_response") => str_at(step, "text_delta")
                    .filter(|t| !t.is_empty())
                    .map(|text| vec![AgentEvent::TextDelta { text }])
                    .unwrap_or_default(),
                Some("tool") => {
                    let name = str_at(step, "tool_name").unwrap_or_else(|| "tool".to_owned());
                    let input = step
                        .get("tool_info")
                        .and_then(|i| i.get("parameters"))
                        .cloned()
                        .unwrap_or(Value::Null);
                    match state {
                        "ACTIVE" => vec![AgentEvent::ToolCall { name, input }],
                        "DONE" => vec![AgentEvent::ToolResult {
                            name,
                            output: String::new(),
                            is_error: false,
                        }],
                        "ERROR" | "FAILED" | "CANCELED" | "CANCELLED" => {
                            vec![AgentEvent::ToolResult {
                                name,
                                output: str_at(step, "error").unwrap_or_default(),
                                is_error: true,
                            }]
                        }
                        _ => Vec::new(),
                    }
                }
                _ => Vec::new(),
            }
        }
        Some("result") => {
            let Some(result) = val.get("result") else {
                return Vec::new();
            };
            let mut events = Vec::new();
            if let Some(usage) = result.get("usage") {
                let num = |k: &str| usage.get(k).and_then(Value::as_u64).unwrap_or(0);
                events.push(AgentEvent::Usage {
                    input_tokens: num("input_tokens"),
                    output_tokens: num("output_tokens") + num("thinking_tokens"),
                    cache_read_tokens: num("cache_read_tokens"),
                    cache_write_tokens: 0,
                    cumulative: true,
                });
            }
            if result.get("status").and_then(Value::as_str) == Some("SUCCESS") {
                events.push(AgentEvent::Completed {
                    summary: str_at(result, "response")
                        .map(|r| r.trim().to_owned())
                        .filter(|r| !r.is_empty()),
                });
            } else {
                events.push(AgentEvent::Failed {
                    message: str_at(result, "error")
                        .filter(|e| !e.is_empty())
                        .unwrap_or_else(|| "agy run failed".to_owned()),
                });
            }
            events
        }
        _ => Vec::new(),
    }
}

#[derive(Debug, Default)]
struct AgyStreamParser {
    seen_step_usage: bool,
}

impl AgyStreamParser {
    fn parse_line(&mut self, line: &str) -> Vec<AgentEvent> {
        let Ok(val) = serde_json::from_str::<Value>(line.trim()) else {
            return Vec::new();
        };
        if val.get("event").and_then(Value::as_str) == Some("step_update") {
            let mut events = parse_agy_line(line);
            if let Some(usage) = val.get("step_update").and_then(|s| s.get("usage")) {
                if let Some(ev) = extract_agy_usage(usage) {
                    self.seen_step_usage = true;
                    events.push(ev);
                }
            }
            return events;
        }
        if val.get("event").and_then(Value::as_str) == Some("result") {
            let mut events = parse_agy_line(line);
            if self.seen_step_usage {
                // Step-level usage already captured each turn accurately; avoid double-counting
                // and keep the last turn's active context footprint instead of cumulative billing.
                events.retain(|e| !matches!(e, AgentEvent::Usage { .. }));
            }
            return events;
        }
        parse_agy_line(line)
    }
}

fn extract_agy_usage(usage: &Value) -> Option<AgentEvent> {
    let num = |k: &str| usage.get(k).and_then(Value::as_u64).unwrap_or(0);
    let input_tokens = usage
        .get("last_turn_input_tokens")
        .or_else(|| usage.get("active_input_tokens"))
        .or_else(|| usage.get("input_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output_tokens = num("output_tokens") + num("thinking_tokens");
    let cache_read_tokens = usage
        .get("last_turn_cache_read_tokens")
        .or_else(|| usage.get("cache_read_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_write_tokens = num("cache_write_tokens");
    if input_tokens + output_tokens + cache_read_tokens + cache_write_tokens == 0 {
        return None;
    }
    Some(AgentEvent::Usage {
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        cumulative: false,
    })
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Debug, Clone)]
enum WatchdogStop {
    Cancelled,
    WallTimeout(u64),
    IdleTimeout(u64),
}

struct DoneFlagGuard {
    done: Arc<AtomicBool>,
}

impl Drop for DoneFlagGuard {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Release);
    }
}

/// Parses an optional `Retry-After` seconds hint from CLI stderr / error text.
pub fn parse_retry_after_from_text(text: &str) -> Option<Duration> {
    let lower = text.to_ascii_lowercase();
    let idx = lower.find("retry-after")?;
    let rest = &text[idx + "retry-after".len()..];
    let rest = rest.trim_start_matches(|c: char| c == ':' || c == '=' || c.is_whitespace());
    let digits: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    if digits.is_empty() {
        return None;
    }
    if let Ok(secs) = digits.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    digits
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(Duration::from_secs_f64)
}

/// Classifies a failed CLI exit into rate-limited, transient, or generic process failure.
pub fn classify_cli_failure(
    binary: &str,
    exit_code: Option<i32>,
    stderr: &str,
    failed_event_msg: Option<&str>,
) -> AdapterError {
    let combined = match failed_event_msg.map(str::trim).filter(|s| !s.is_empty()) {
        Some(msg) if stderr.trim().is_empty() => msg.to_owned(),
        Some(msg) => format!("{}\n{msg}", stderr.trim()),
        None => stderr.trim().to_owned(),
    };
    let lower = combined.to_ascii_lowercase();

    let is_rate_limited = lower.contains("429")
        || lower.contains("rate_limit")
        || lower.contains("rate limit")
        || lower.contains("too many requests")
        || lower.contains("overloaded")
        || lower.contains("quota reached")
        || lower.contains("quota exceeded")
        || lower.contains("resource_exhausted")
        || lower.contains("retry-after");
    if is_rate_limited {
        return AdapterError::RateLimited {
            retry_after: parse_retry_after_from_text(&combined),
            message: if combined.is_empty() {
                format!("{binary} rate limited (exit {exit_code:?})")
            } else {
                combined
            },
        };
    }

    let is_transient = lower.contains("http 500")
        || lower.contains("http 502")
        || lower.contains("http 503")
        || lower.contains("http 504")
        || lower.contains("http 529")
        || lower.contains("502 bad gateway")
        || lower.contains("503 service unavailable")
        || lower.contains("504 gateway")
        || lower.contains("connection reset")
        || lower.contains("econnreset");
    if is_transient {
        return AdapterError::Transient(combined);
    }

    AdapterError::ProcessFailed {
        binary: binary.to_owned(),
        exit_code,
        stderr: stderr.trim().to_owned(),
    }
}

const MAX_STDERR_BYTES: usize = 256 * 1024;

/// `stderr` as text for a transcript: no terminal escapes, and clipped. `None` when blank.
fn plain_notice(stderr: &str) -> Option<String> {
    const MAX_NOTICE_CHARS: usize = 400;
    let escapes =
        regex::Regex::new(r"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\)?)").ok()?;
    let text = escapes.replace_all(stderr, "");
    let text: String = text
        .chars()
        .filter(|ch| *ch == '\n' || !ch.is_control())
        .collect();
    let text = text.trim();
    (!text.is_empty()).then(|| text.chars().take(MAX_NOTICE_CHARS).collect())
}

/// Longest text that goes to a CLI as one argument. Windows holds 32,767 characters for the whole
/// command line, in which every quote and some backslashes count twice. Linux holds 128 KiB for
/// one argument.
const MAX_ARGUMENT_BYTES: usize = if cfg!(windows) { 12_000 } else { 120_000 };

/// The same for `agy`, whose older versions take a long prompt only as an argument. macOS holds
/// 1 MiB for all arguments and the environment together.
const MAX_AGY_ARGUMENT_BYTES: usize = if cfg!(target_os = "macos") {
    700_000
} else {
    MAX_ARGUMENT_BYTES
};

const INSTRUCTION_FILE_PREFIX: &str = "dingo-instructions-";

/// Deletes instruction files that a killed Dingo could not delete itself. A day is longer than
/// any turn.
pub fn remove_old_instruction_files() {
    remove_instruction_files(&std::env::temp_dir(), Duration::from_secs(24 * 60 * 60));
}

fn remove_instruction_files(dir: &std::path::Path, older_than: Duration) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let ours = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(INSTRUCTION_FILE_PREFIX) && name.ends_with(".md"));
        let age = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|at| at.elapsed().ok());
        if ours && age.is_some_and(|age| age >= older_than) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Instructions for a CLI that reads them from a file. The file is deleted after the turn.
struct InstructionFile(PathBuf);

impl InstructionFile {
    fn write(text: &str) -> std::io::Result<Self> {
        let name = format!("{INSTRUCTION_FILE_PREFIX}{}.md", uuid::Uuid::new_v4());
        let path = std::env::temp_dir().join(name);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&path)?;
        let written = Self(path);
        file.write_all(text.as_bytes())?;
        Ok(written)
    }
}

impl Drop for InstructionFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Runs a CLI that reads `prompt` from stdin. As an argument it could be too long, and every
/// user of the computer could read it in the list of processes.
fn run_streaming_command_with_timeouts<F>(
    binary: &str,
    cmd: Command,
    prompt: &str,
    wall_timeout: Option<Duration>,
    idle_timeout: Option<Duration>,
    mut parse_line: F,
    on_event: &mut dyn FnMut(AgentEvent),
) -> Result<(), AdapterError>
where
    F: FnMut(&str) -> Vec<AgentEvent>,
{
    run_cli_stream(
        binary,
        cmd,
        Some(prompt.to_owned()),
        wall_timeout,
        idle_timeout,
        Stream::Lines(&mut parse_line),
        on_event,
    )
    .map(drop)
}

enum Stream<'a> {
    Lines(&'a mut dyn FnMut(&str) -> Vec<AgentEvent>),
    Codex(&'a mut codex_app::Turn),
}

/// Runs a CLI to the end of its turn and returns what it wrote to stderr. `input` goes to its
/// stdin, which is then closed.
fn run_cli_stream(
    binary: &str,
    mut cmd: Command,
    input: Option<String>,
    wall_timeout: Option<Duration>,
    idle_timeout: Option<Duration>,
    mut stream: Stream<'_>,
    on_event: &mut dyn FnMut(AgentEvent),
) -> Result<String, AdapterError> {
    let cancel_flag = crate::tools::current_run_context().and_then(|ctx| ctx.cancel_flag);
    if cancel_flag
        .as_ref()
        .is_some_and(|flag| flag.load(Ordering::Relaxed))
    {
        return Err(AdapterError::Cancelled);
    }

    let workspace_root = cmd
        .get_current_dir()
        .map(std::path::Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    if let Some(ctx) = crate::tools::current_run_context() {
        if let Some(target) =
            crate::workspace::shared_cargo_target_dir(&ctx.project_root, &workspace_root)
        {
            cmd.env("CARGO_TARGET_DIR", target);
        }
        approve_cli(&ctx, binary, &workspace_root)?;
    }
    cmd = crate::sandbox::sandbox_external_cli_command(cmd, binary, &workspace_root)
        .map_err(AdapterError::ExecutionFailed)?;
    configure_process_group(&mut cmd);

    let wants_stdin = input.is_some() || matches!(stream, Stream::Codex(_));
    let child = crate::process::spawn_command(
        cmd,
        if wants_stdin {
            Stdio::piped()
        } else {
            Stdio::null()
        },
        Stdio::piped(),
        Stdio::piped(),
    )
    .map_err(|source| AdapterError::SpawnFailed {
        binary: binary.to_owned(),
        source,
    })?;

    // Guard guarantees the child's entire process group is terminated and reaped on any early return.
    let mut guard = ChildProcessGroupGuard::try_new(child)
        .map_err(|source| AdapterError::SpawnFailed {
            binary: binary.to_owned(),
            source,
        })?
        .with_grace(DEFAULT_KILL_GRACE);
    let pid = guard.id().unwrap_or(0);
    let _listed =
        crate::tools::current_run_context().map(|ctx| crate::orphans::list(&ctx.data_dir, pid));

    let stdout = guard
        .child_mut()
        .and_then(|c| c.stdout.take())
        .ok_or_else(|| {
            AdapterError::Io(std::io::Error::other("child process missing stdout pipe"))
        })?;
    let mut stderr = guard
        .child_mut()
        .and_then(|c| c.stderr.take())
        .ok_or_else(|| {
            AdapterError::Io(std::io::Error::other("child process missing stderr pipe"))
        })?;

    if let Some(input) = input {
        let stdin = guard.child_mut().and_then(|c| c.stdin.take());
        // On its own thread, since the CLI may write before it has read everything. A CLI that
        // ends without reading breaks the pipe, and says itself why it ended.
        thread::spawn(move || stdin.map(|mut stdin| stdin.write_all(input.as_bytes())));
    }

    let last_activity_ms = Arc::new(AtomicU64::new(now_epoch_ms()));
    let stderr_activity = Arc::clone(&last_activity_ms);
    let stderr_handle = thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match stderr.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    stderr_activity.store(now_epoch_ms(), Ordering::Relaxed);
                    if bytes.len() < MAX_STDERR_BYTES {
                        let remaining = MAX_STDERR_BYTES - bytes.len();
                        bytes.extend_from_slice(&chunk[..n.min(remaining)]);
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        String::from_utf8_lossy(&bytes).into_owned()
    });

    let done = Arc::new(AtomicBool::new(false));
    let _done_guard = DoneFlagGuard {
        done: Arc::clone(&done),
    };
    let stop_reason: Arc<Mutex<Option<WatchdogStop>>> = Arc::new(Mutex::new(None));

    let pending_tools = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let awaiting_approval = Arc::new(AtomicBool::new(false));
    let watchdog = {
        let run_id = crate::tools::current_run_context().map(|ctx| ctx.run_id);
        let pending_tools = pending_tools.clone();
        let awaiting_approval = Arc::clone(&awaiting_approval);
        let done = Arc::clone(&done);
        let cancel_flag = cancel_flag.clone();
        let last_activity_ms = Arc::clone(&last_activity_ms);
        let stop_reason = Arc::clone(&stop_reason);
        let mut last_check = Instant::now();
        let mut active_time = Duration::ZERO;
        thread::spawn(move || {
            while !done.load(Ordering::Acquire) {
                if cancel_flag
                    .as_ref()
                    .is_some_and(|flag| flag.load(Ordering::Relaxed))
                {
                    if let Ok(mut slot) = stop_reason.lock() {
                        *slot = Some(WatchdogStop::Cancelled);
                    }
                    terminate_process_group(pid, DEFAULT_KILL_GRACE);
                    return;
                }
                let now = Instant::now();
                let elapsed = now.duration_since(last_check);
                last_check = now;
                if awaiting_approval.load(Ordering::Acquire)
                    || run_id
                        .as_deref()
                        .is_some_and(crate::permissions::WaitingForUser::is_waiting)
                {
                    last_activity_ms.store(now_epoch_ms(), Ordering::Relaxed);
                    thread::sleep(Duration::from_millis(50));
                    continue;
                }
                active_time += elapsed;
                if let Some(wall) = wall_timeout {
                    if active_time >= wall {
                        if let Ok(mut slot) = stop_reason.lock() {
                            *slot = Some(WatchdogStop::WallTimeout(wall.as_secs().max(1)));
                        }
                        terminate_process_group(pid, DEFAULT_KILL_GRACE);
                        return;
                    }
                }
                // Long tools still count against the wall deadline, but silence while
                // waiting for a tool result does not indicate a stalled model.
                if pending_tools.load(Ordering::Relaxed) > 0 {
                    last_activity_ms.store(now_epoch_ms(), Ordering::Relaxed);
                }
                if let Some(idle) = idle_timeout {
                    let last = last_activity_ms.load(Ordering::Relaxed);
                    let silent_ms = now_epoch_ms().saturating_sub(last);
                    if Duration::from_millis(silent_ms) >= idle {
                        if let Ok(mut slot) = stop_reason.lock() {
                            *slot = Some(WatchdogStop::IdleTimeout(idle.as_secs().max(1)));
                        }
                        terminate_process_group(pid, DEFAULT_KILL_GRACE);
                        return;
                    }
                }
                thread::sleep(Duration::from_millis(50));
            }
        })
    };

    if let Stream::Codex(turn) = &mut stream {
        let stdin = guard
            .child_mut()
            .and_then(|c| c.stdin.take())
            .ok_or_else(|| std::io::Error::other("missing Codex stdin"))?;
        turn.initialize(stdin)?;
    }
    let mut completed = false;
    let mut reader = BufReader::new(stdout);
    let mut raw_line = Vec::new();
    let mut read_err: Option<std::io::Error> = None;
    let mut last_failed_event: Option<String> = None;

    loop {
        raw_line.clear();
        match reader.read_until(b'\n', &mut raw_line) {
            Ok(0) => break,
            Ok(_) => {
                last_activity_ms.store(now_epoch_ms(), Ordering::Relaxed);
                let line = String::from_utf8_lossy(&raw_line);
                match &mut stream {
                    Stream::Lines(parse_line) => {
                        for event in parse_line(&line) {
                            match &event {
                                AgentEvent::ToolCall { .. } => {
                                    pending_tools.fetch_add(1, Ordering::Relaxed);
                                }
                                AgentEvent::ToolResult { .. } => {
                                    // Only this stream reader updates the counter.
                                    let count = pending_tools.load(Ordering::Relaxed);
                                    pending_tools.store(count.saturating_sub(1), Ordering::Relaxed);
                                }
                                _ => {}
                            }
                            if let AgentEvent::Failed { ref message } = event {
                                last_failed_event = Some(message.clone());
                            }
                            on_event(event);
                        }
                    }
                    Stream::Codex(turn) => {
                        if turn.receive(&line, &awaiting_approval, on_event)? {
                            completed = true;
                            break;
                        }
                    }
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => {
                read_err = Some(err);
                break;
            }
        }
    }

    if completed {
        // Closing the input lets app-server flush its session before exit.
        done.store(true, Ordering::Release);
        let deadline = Instant::now() + DEFAULT_KILL_GRACE;
        while guard.try_wait()?.is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        guard.terminate_and_wait();
    }
    let triggered_stop = stop_reason.lock().ok().and_then(|s| s.clone());
    let status = if completed {
        None
    } else if triggered_stop.is_some() {
        kill_process_group_immediate(pid);
        guard.terminate_and_wait()
    } else {
        guard.wait().ok()
    };

    done.store(true, Ordering::Release);
    let _ = watchdog.join();
    let stderr_text = stderr_handle.join().unwrap_or_default();

    // Re-check stop reason after joining watchdog in case it fired concurrently with EOF.
    let final_stop = stop_reason
        .lock()
        .ok()
        .and_then(|s| s.clone())
        .or(triggered_stop);

    match final_stop {
        Some(WatchdogStop::Cancelled) => return Err(AdapterError::Cancelled),
        Some(WatchdogStop::WallTimeout(secs)) => {
            return Err(AdapterError::TimedOut {
                kind: format!("{binary} wall timeout"),
                timeout_secs: secs,
            });
        }
        Some(WatchdogStop::IdleTimeout(secs)) => {
            return Err(AdapterError::TimedOut {
                kind: format!("{binary} idle timeout"),
                timeout_secs: secs,
            });
        }
        None => {}
    }

    if cancel_flag
        .as_ref()
        .is_some_and(|flag| flag.load(Ordering::Relaxed))
    {
        return Err(AdapterError::Cancelled);
    }

    if completed {
        return Ok(stderr_text);
    }
    if let Some(err) = read_err {
        return Err(AdapterError::Io(err));
    }

    let Some(status) = status else {
        return Err(AdapterError::Io(std::io::Error::other(format!(
            "failed to wait on '{binary}' child process"
        ))));
    };

    if matches!(stream, Stream::Codex(_)) {
        return Err(classify_cli_failure(
            binary,
            status.code(),
            &format!("Codex app-server exited before turn/completed. {stderr_text}"),
            None,
        ));
    }
    if !status.success() {
        return Err(classify_cli_failure(
            binary,
            status.code(),
            &stderr_text,
            last_failed_event.as_deref(),
        ));
    }

    Ok(stderr_text)
}

/// Stateful stream parser for `claude -p --output-format stream-json --verbose`.
///
/// Claude Code emits per-turn `message.usage` on `"assistant"` events and a cumulative billing
/// total on the final `"result"` event. This parser emits per-turn `AgentEvent::Usage`
/// (deduplicated by `message.id`) and suppresses the duplicate cumulative `"result"` usage
/// whenever per-turn usage was observed, so both cumulative DB totals and latest active context
/// footprint stay accurate.
///
/// A result names its call only by ID, so the parser remembers which tool each open call used.
#[derive(Debug, Default)]
pub struct ClaudeStreamParser {
    open_tools: HashMap<String, String>,
    seen_assistant_usage: bool,
    pending_msg_id: Option<String>,
    pending_usage: Option<AgentEvent>,
}

impl ClaudeStreamParser {
    pub fn parse_line(&mut self, line: &str) -> Vec<AgentEvent> {
        let Ok(val) = serde_json::from_str::<Value>(line.trim()) else {
            return Vec::new();
        };
        let Some(event_type) = val.get("type").and_then(Value::as_str) else {
            return Vec::new();
        };

        match event_type {
            "assistant" => {
                let mut events = Vec::new();
                let msg = val.get("message");
                self.remember_tools(msg);
                let msg_id = msg
                    .and_then(|m| m.get("id"))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                let msg_usage = msg
                    .and_then(|m| m.get("usage"))
                    .and_then(|usage| extract_claude_usage(usage, false));

                if let Some(usage_ev) = msg_usage {
                    self.seen_assistant_usage = true;
                    let is_same_msg = match (&self.pending_msg_id, &msg_id) {
                        (Some(prev), Some(curr)) => prev == curr,
                        _ => false,
                    };
                    if !is_same_msg {
                        if let Some(prev_ev) = self.pending_usage.take() {
                            events.push(prev_ev);
                        }
                        self.pending_msg_id = msg_id;
                    }
                    self.pending_usage = Some(usage_ev);
                }

                // Parse assistant content blocks without duplicating the usage event.
                for ev in parse_claude_line_inner(&val, false) {
                    events.push(ev);
                }
                events
            }
            "result" => {
                let mut events = Vec::new();
                if let Some(prev_ev) = self.pending_usage.take() {
                    events.push(prev_ev);
                    self.pending_msg_id = None;
                }
                let emit_result_usage = !self.seen_assistant_usage;
                events.extend(parse_claude_line_inner(&val, emit_result_usage));
                events
            }
            _ => {
                let mut events = parse_claude_line_inner(&val, true);
                for event in &mut events {
                    if let AgentEvent::ToolResult { name, .. } = event {
                        if let Some(tool) = self.open_tools.remove(name) {
                            *name = tool;
                        }
                    }
                }
                events
            }
        }
    }

    fn remember_tools(&mut self, message: Option<&Value>) {
        let blocks = message
            .and_then(|m| m.get("content"))
            .and_then(Value::as_array);
        for block in blocks.into_iter().flatten() {
            if let (Some("tool_use"), Some(id), Some(name)) = (
                block["type"].as_str(),
                block["id"].as_str(),
                block["name"].as_str(),
            ) {
                self.open_tools.insert(id.to_owned(), name.to_owned());
            }
        }
    }

    pub fn flush(&mut self) -> Vec<AgentEvent> {
        self.pending_msg_id = None;
        self.pending_usage.take().into_iter().collect()
    }
}

fn extract_claude_usage(usage: &Value, cumulative: bool) -> Option<AgentEvent> {
    let input_tokens = usage
        .get("input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_write_tokens = usage
        .get("cache_creation_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_read_tokens = usage
        .get("cache_read_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output_tokens = usage
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    if input_tokens + cache_read_tokens + cache_write_tokens > 0 || output_tokens > 0 {
        Some(AgentEvent::Usage {
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens,
            cumulative,
        })
    } else {
        None
    }
}

/// Parses a single NDJSON output line from `claude -p --output-format stream-json --verbose`.
pub fn parse_claude_line(line: &str) -> Vec<AgentEvent> {
    let Ok(val) = serde_json::from_str::<Value>(line.trim()) else {
        return Vec::new();
    };
    parse_claude_line_inner(&val, true)
}

/// Converts a `thinking` or `redacted_thinking` content block. Redacted blocks have no text.
pub(crate) fn claude_thinking_event(block: &Value) -> AgentEvent {
    AgentEvent::Thinking {
        text: block["thinking"].as_str().unwrap_or("").trim().to_owned(),
    }
}

fn parse_claude_line_inner(val: &Value, include_usage: bool) -> Vec<AgentEvent> {
    let Some(event_type) = val.get("type").and_then(Value::as_str) else {
        return Vec::new();
    };

    match event_type {
        "system" => {
            if val.get("subtype").and_then(Value::as_str) == Some("init") {
                let model = val
                    .get("model")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                let session_id = val
                    .get("session_id")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                vec![AgentEvent::Started {
                    cli: CliKind::Claude,
                    model,
                    session_id,
                }]
            } else {
                Vec::new()
            }
        }
        "assistant" => {
            let mut events = Vec::new();
            if include_usage {
                if let Some(usage_ev) = val
                    .get("message")
                    .and_then(|m| m.get("usage"))
                    .and_then(|usage| extract_claude_usage(usage, false))
                {
                    events.push(usage_ev);
                }
            }
            let Some(blocks) = val
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(Value::as_array)
            else {
                return events;
            };

            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(text) = block.get("text").and_then(Value::as_str) {
                            events.push(AgentEvent::TextDelta {
                                text: text.to_owned(),
                            });
                        }
                    }
                    Some("thinking" | "redacted_thinking") => {
                        events.push(claude_thinking_event(block));
                    }
                    Some("tool_use") => {
                        if let Some(name) = block.get("name").and_then(Value::as_str) {
                            let input = block.get("input").cloned().unwrap_or(Value::Null);
                            events.push(AgentEvent::ToolCall {
                                name: name.to_owned(),
                                input,
                            });
                        }
                    }
                    _ => {}
                }
            }
            events
        }
        "user" => {
            let mut events = Vec::new();
            let Some(blocks) = val
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(Value::as_array)
            else {
                return events;
            };

            for block in blocks {
                if block.get("type").and_then(Value::as_str) == Some("tool_result") {
                    let name = block
                        .get("tool_use_id")
                        .and_then(Value::as_str)
                        .unwrap_or("tool")
                        .to_owned();
                    let output = extract_claude_tool_result_text(block.get("content"));
                    let is_error = block
                        .get("is_error")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    events.push(AgentEvent::ToolResult {
                        name,
                        output,
                        is_error,
                    });
                }
            }
            events
        }
        "result" => {
            let mut events = Vec::new();
            if include_usage {
                if let Some(usage_ev) = val
                    .get("usage")
                    .and_then(|usage| extract_claude_usage(usage, true))
                {
                    events.push(usage_ev);
                }
            }

            let is_error = val
                .get("is_error")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let result_text = val
                .get("result")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);

            if is_error {
                events.push(AgentEvent::Failed {
                    message: result_text.unwrap_or_else(|| "claude reported failure".to_owned()),
                });
            } else {
                events.push(AgentEvent::Completed {
                    summary: result_text,
                });
            }
            events
        }
        _ => Vec::new(),
    }
}

fn extract_claude_tool_result_text(content: Option<&Value>) -> String {
    let Some(content) = content else {
        return String::new();
    };

    if let Some(text) = content.as_str() {
        return text.to_owned();
    }

    if let Some(parts) = content.as_array() {
        let mut out = String::new();
        for part in parts {
            if let Some(text) = part.get("text").and_then(Value::as_str) {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(text);
            }
        }
        return out;
    }

    content.to_string()
}

/// Parses a single NDJSON output line from `opencode run --format json`.
pub fn parse_opencode_line(line: &str) -> Vec<AgentEvent> {
    let Ok(val) = serde_json::from_str::<Value>(line.trim()) else {
        return Vec::new();
    };

    let Some(event_type) = val.get("type").and_then(Value::as_str) else {
        return Vec::new();
    };

    match event_type {
        "step_start" => {
            let model = val
                .get("part")
                .and_then(|p| p.get("modelID").or_else(|| p.get("model")))
                .or_else(|| val.get("modelID").or_else(|| val.get("model")))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            vec![AgentEvent::Started {
                cli: CliKind::OpenCode,
                model,
                session_id: val
                    .get("sessionID")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
            }]
        }
        "text" => {
            if let Some(text) = val
                .get("part")
                .and_then(|p| p.get("text"))
                .and_then(Value::as_str)
            {
                vec![AgentEvent::TextDelta {
                    text: text.to_owned(),
                }]
            } else {
                Vec::new()
            }
        }
        "reasoning" => vec![AgentEvent::Thinking {
            text: val["part"]["text"].as_str().unwrap_or("").trim().to_owned(),
        }],
        "tool_use" => {
            let Some(part) = val.get("part") else {
                return Vec::new();
            };
            let name = part
                .get("tool")
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_owned();
            let state = part.get("state");
            let input = state
                .and_then(|s| s.get("input"))
                .cloned()
                .unwrap_or(Value::Null);
            let mut events = vec![AgentEvent::ToolCall {
                name: name.clone(),
                input,
            }];

            if let Some(output) = state.and_then(|s| s.get("output")).and_then(Value::as_str) {
                let is_error =
                    state.and_then(|s| s.get("status")).and_then(Value::as_str) == Some("error");
                events.push(AgentEvent::ToolResult {
                    name,
                    output: output.to_owned(),
                    is_error,
                });
            }
            events
        }
        "step_finish" => {
            let mut events = Vec::new();
            let Some(part) = val.get("part") else {
                return events;
            };

            if let Some(tokens) = part.get("tokens") {
                let input_tokens = tokens.get("input").and_then(Value::as_u64).unwrap_or(0);
                let cache_read_tokens = tokens
                    .get("cache")
                    .and_then(|c| c.get("read"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let cache_write_tokens = tokens
                    .get("cache")
                    .and_then(|c| c.get("write"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let output_tokens = tokens.get("output").and_then(Value::as_u64).unwrap_or(0);

                if input_tokens + cache_read_tokens + cache_write_tokens > 0 || output_tokens > 0 {
                    events.push(AgentEvent::Usage {
                        input_tokens,
                        output_tokens,
                        cache_read_tokens,
                        cache_write_tokens,
                        cumulative: false,
                    });
                }
            }

            if part.get("reason").and_then(Value::as_str) == Some("stop") {
                events.push(AgentEvent::Completed { summary: None });
            }
            events
        }
        "error" => {
            let message = val
                .get("message")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
                .or_else(|| {
                    val.get("error")
                        .and_then(|e| e.get("message").and_then(Value::as_str))
                        .map(ToOwned::to_owned)
                })
                .or_else(|| val.get("error").map(Value::to_string))
                .unwrap_or_else(|| "opencode reported an error".to_owned());
            vec![AgentEvent::Failed { message }]
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_old_instruction_files_are_cleaned_up() {
        let dir = std::env::temp_dir().join(format!("dingo-clean-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["dingo-instructions-1.md", "notes.md"] {
            std::fs::write(dir.join(name), "x").unwrap();
        }
        remove_instruction_files(&dir, Duration::from_secs(60));
        assert!(dir.join("dingo-instructions-1.md").exists(), "still in use");
        remove_instruction_files(&dir, Duration::ZERO);
        assert!(!dir.join("dingo-instructions-1.md").exists());
        assert!(dir.join("notes.md").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn schema_compat_rules() {
        use super::is_compatible_schema as c;
        assert!(c("1.0", "1.0"));
        assert!(c("1.0", "1.7"));
        assert!(c("1.9", "1.0"));
        assert!(!c("1.0", "2.0"));
        assert!(!c("2.1", "1.1"));
        assert!(!c("", "1.0"));
        assert!(!c("1.0", "abc"));
        assert!(!c("1", "1.0"));
        assert!(!c("1.x", "1.0"));
        assert!(c(super::EVENT_SCHEMA_VERSION, super::EVENT_SCHEMA_VERSION));
    }

    #[test]
    fn unknown_event_type_decodes_to_unknown() {
        let ev: super::AgentEvent =
            serde_json::from_str(r#"{"type":"future_thing","foo":1,"bar":{"x":2}}"#).unwrap();
        assert_eq!(ev, super::AgentEvent::Unknown);
        assert_eq!(ev.event_type(), "unknown");
    }

    #[test]
    fn golden_v1_events_still_deserialize() {
        use super::AgentEvent as E;
        let cases: Vec<(&str, E)> = vec![
            (
                r#"{"type":"started","cli":"claude","model":"opus","session_id":"s1"}"#,
                E::Started {
                    cli: super::CliKind::Claude,
                    model: Some("opus".into()),
                    session_id: Some("s1".into()),
                },
            ),
            (
                r#"{"type":"started","cli":"claude","model":null,"session_id":null}"#,
                E::Started {
                    cli: super::CliKind::Claude,
                    model: None,
                    session_id: None,
                },
            ),
            (
                r#"{"type":"text_delta","text":"hi"}"#,
                E::TextDelta { text: "hi".into() },
            ),
            (
                r#"{"type":"tool_call","name":"bash","input":{"cmd":"ls"}}"#,
                E::ToolCall {
                    name: "bash".into(),
                    input: serde_json::json!({"cmd":"ls"}),
                },
            ),
            (
                r#"{"type":"tool_result","name":"bash","output":"ok","is_error":false}"#,
                E::ToolResult {
                    name: "bash".into(),
                    output: "ok".into(),
                    is_error: false,
                },
            ),
            (
                r#"{"type":"usage","input_tokens":1,"output_tokens":2,"cache_read_tokens":3,"cache_write_tokens":4}"#,
                E::Usage {
                    input_tokens: 1,
                    output_tokens: 2,
                    cache_read_tokens: 3,
                    cache_write_tokens: 4,
                    cumulative: false,
                },
            ),
            (
                r#"{"type":"thinking","text":"hmm"}"#,
                E::Thinking { text: "hmm".into() },
            ),
            (
                r#"{"type":"completed","summary":"done"}"#,
                E::Completed {
                    summary: Some("done".into()),
                },
            ),
            (
                r#"{"type":"failed","message":"boom"}"#,
                E::Failed {
                    message: "boom".into(),
                },
            ),
        ];
        for (json, expected) in cases {
            let got: E = serde_json::from_str(json).unwrap_or_else(|e| panic!("{json}: {e}"));
            assert_eq!(got, expected, "{json}");
            // Round-trip stays stable for existing variants.
            let back: E = serde_json::from_str(&serde_json::to_string(&got).unwrap()).unwrap();
            assert_eq!(back, expected);
        }
    }

    #[test]
    fn effort_args_map_resolved_effort() {
        assert_eq!(effort_cli_arg(None), None);
        assert_eq!(effort_cli_arg(Some(EffortLevel::XHigh)), Some("xhigh"));
        assert_eq!(opencode_variant(None), None);
        assert_eq!(opencode_variant(Some(EffortLevel::Low)), Some("low"));
        assert_eq!(opencode_variant(Some(EffortLevel::High)), Some("high"));
        assert_eq!(opencode_variant(Some(EffortLevel::XHigh)), Some("max"));
    }

    fn write_opencode_models_cache(home: &std::path::Path) {
        let dir = home.join(".cache/opencode");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("models.json"),
            r#"{
                "opencode-go": {
                    "models": {
                        "deepseek-v4.1-flash": {
                            "reasoning_options": [{"type": "effort", "values": ["low", "high", "max"]}]
                        }
                    }
                },
                "opencode": {
                    "models": {
                        "test-model": {
                            "reasoning_options": [{"type": "effort", "values": ["low", "medium", "high", "xhigh", "max"]}]
                        }
                    }
                }
            }"#,
        )
        .unwrap();
    }

    #[cfg(unix)]
    fn recorded_args_with_opencode(
        adapter_kind: CliKind,
        effort: Option<EffortLevel>,
        opencode_model: &str,
        opencode_home: Option<&std::path::Path>,
    ) -> String {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "dingo-effort-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("args.txt");
        let bin = dir.join("fake-cli");
        std::fs::write(
            &bin,
            format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n", out.display()),
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let req = AdapterRequest {
            prompt: "hi".to_owned(),
            working_dir: dir.clone(),
            role_instructions: None,
        };
        // The fake CLI emits no stream-json; only the recorded argv matters here.
        let _ = match adapter_kind {
            CliKind::Claude => ClaudeAdapter::with_binary(bin.clone())
                .with_effort(effort)
                .run(&req, &mut |_| {}),
            CliKind::Agy => AgyAdapter::with_binary(bin.clone())
                .with_effort(effort)
                .run(&req, &mut |_| {}),
            CliKind::OpenCode => {
                let mut adapter = OpenCodeAdapter::with_binary(bin.clone())
                    .with_model(opencode_model.to_owned())
                    .with_effort(effort);
                if let Some(home) = opencode_home {
                    adapter = adapter.with_home(home.to_path_buf());
                }
                adapter.run(&req, &mut |_| {})
            }
            CliKind::Codex => {
                let mut adapter =
                    CodexAdapter::with_binary(bin.clone()).with_model("gpt-6.3-astra");
                adapter.effort = effort;
                adapter.run_with_session(&req, Some("session-id"), &mut |_| {})
            }
            other => panic!("unsupported {other}"),
        };
        let args = std::fs::read_to_string(&out).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);
        args
    }

    #[cfg(unix)]
    fn recorded_args(adapter_kind: CliKind, effort: Option<EffortLevel>) -> String {
        recorded_args_with_opencode(adapter_kind, effort, "opencode/test-model", None)
    }

    #[cfg(unix)]
    fn model_arg_from_recorded(args: &str) -> String {
        let lines: Vec<&str> = args.lines().collect();
        let pos = lines
            .iter()
            .position(|l| *l == "--model")
            .unwrap_or_else(|| panic!("missing --model in {lines:?}"));
        lines[pos + 1].to_owned()
    }

    #[test]
    fn external_cli_ask_requires_approval_and_read_only_wins() {
        let mut ctx = crate::tools::ToolRunContext {
            run_id: "turn".into(),
            data_dir: PathBuf::new(),
            project_root: PathBuf::new(),
            read_only: false,
            max_tool_calls: 4,
            cancel_flag: None,
            permission_policy: Default::default(),
            approval_handler: None,
            actor: crate::actor::ActorContext::user(),
        };
        let cwd = std::path::Path::new(".");
        assert!(approve_cli(&ctx, "codex", cwd).is_ok());
        ctx.permission_policy.mode = PermissionMode::Ask;
        assert!(approve_cli(&ctx, "codex", cwd).is_err());
        ctx.approval_handler = Some(Arc::new(|req| {
            req.run_id == "turn" && req.tool_name == "external_cli"
        }));
        assert!(approve_cli(&ctx, "codex", cwd).is_ok());
        ctx.approval_handler = Some(Arc::new(|_| false));
        assert!(approve_cli(&ctx, "opencode", cwd).is_err());
        ctx.read_only = true;
        assert_eq!(cli_mode(&ctx), PermissionMode::ReadOnly);
        assert!(approve_cli(&ctx, "opencode", cwd).is_ok());
    }

    #[test]
    fn exec_delegates_only_scoped_session_and_board_tools_to_dingo() {
        let config = codex_session_config(
            std::path::Path::new("/tmp/with spaces/dingo"),
            std::path::Path::new("/tmp/dingo.sock"),
            "turn",
            false,
        );
        let parsed = config.parse::<toml::Table>().unwrap();
        let server = &parsed["mcp_servers"]["dingo_session"];
        assert!(server.get("default_tools_approval_mode").is_none());
        let tools = server["tools"].as_table().unwrap();
        assert_eq!(tools.len(), crate::session_tools::names().len());
        // Alpha's instructions name these, and Codex refuses a tool it would have to ask about.
        for name in [
            crate::browser::TOOL,
            "spawn_subagent",
            "wait_subagent",
            "list_runs",
            "read_run_logs",
            "memory_search",
            "save_bot",
            "ask_user",
            "read_board",
        ] {
            assert_eq!(tools[name]["approval_mode"].as_str(), Some("approve"));
        }
    }

    #[test]
    fn codex_session_tool_rejection_is_visible() {
        let events = parse_codex_line(
            r#"{"type":"item.completed","item":{"type":"mcp_tool_call","server":"dingo_session","tool":"project_tests","result":{"content":[{"type":"text","text":"permission denied"}],"isError":true}}}"#,
        );
        assert!(
            matches!(&events[1],AgentEvent::ToolResult{is_error:true,output,..} if output=="permission denied")
        );
    }

    #[cfg(unix)]
    #[test]
    fn codex_resume_receives_session_model_and_optional_effort() {
        let args = recorded_args(CliKind::Codex, Some(EffortLevel::High));
        assert!(
            args.contains(
                "-c\nmodel_reasoning_effort=\"high\"\n--model\ngpt-6.3-astra\nresume\nsession-id"
            ),
            "{args}"
        );
        assert!(!recorded_args(CliKind::Codex, None).contains("model_reasoning_effort"));
    }

    #[cfg(unix)]
    #[test]
    fn opencode_passes_effort_as_variant() {
        let home =
            std::env::temp_dir().join(format!("dingo-opencode-home-{}", uuid::Uuid::new_v4()));
        write_opencode_models_cache(&home);
        let with = recorded_args_with_opencode(
            CliKind::OpenCode,
            Some(EffortLevel::XHigh),
            "opencode/test-model",
            Some(&home),
        );
        let lines: Vec<&str> = with.lines().collect();
        assert_eq!(model_arg_from_recorded(&with), "opencode/test-model#max");
        assert!(!lines.contains(&"--pure"), "{lines:?}");
        assert!(!lines.contains(&"--dir"), "{lines:?}");
        assert!(!lines.contains(&"--variant"), "{lines:?}");
        let without = recorded_args_with_opencode(
            CliKind::OpenCode,
            None,
            "opencode/test-model",
            Some(&home),
        );
        let without_lines: Vec<&str> = without.lines().collect();
        assert_eq!(model_arg_from_recorded(&without), "opencode/test-model");
        assert!(without_lines.contains(&"--standalone"), "{without_lines:?}");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn opencode_medium_effort_falls_back_to_supported_variant_for_deepseek() {
        let home =
            std::env::temp_dir().join(format!("dingo-opencode-home-{}", uuid::Uuid::new_v4()));
        write_opencode_models_cache(&home);
        let adapter = OpenCodeAdapter::new()
            .with_model("opencode-go/deepseek-v4.1-flash".to_owned())
            .with_effort(Some(EffortLevel::Medium))
            .with_home(home.clone());
        assert_eq!(
            adapter
                .resolve_model_arg("opencode-go/deepseek-v4.1-flash")
                .model_arg,
            "opencode-go/deepseek-v4.1-flash#high"
        );
        let notices = adapter.preflight_notices();
        assert_eq!(notices.len(), 1);
        assert!(notices[0].contains("medium"), "{notices:?}");
        assert!(notices[0].contains("high"), "{notices:?}");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn opencode_explicit_variant_is_preserved() {
        let home =
            std::env::temp_dir().join(format!("dingo-opencode-home-{}", uuid::Uuid::new_v4()));
        write_opencode_models_cache(&home);
        let adapter = OpenCodeAdapter::new()
            .with_model("opencode-go/deepseek-v4.1-flash#low".to_owned())
            .with_effort(Some(EffortLevel::Medium))
            .with_home(home.clone());
        assert_eq!(
            adapter
                .resolve_model_arg("opencode-go/deepseek-v4.1-flash#low")
                .model_arg,
            "opencode-go/deepseek-v4.1-flash#low"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn opencode_missing_models_cache_omits_unverified_variant() {
        let home =
            std::env::temp_dir().join(format!("dingo-opencode-empty-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&home).unwrap();
        let adapter = OpenCodeAdapter::new()
            .with_model("opencode-go/deepseek-v4.1-flash".to_owned())
            .with_effort(Some(EffortLevel::Medium))
            .with_home(home.clone());
        assert_eq!(
            adapter
                .resolve_model_arg("opencode-go/deepseek-v4.1-flash")
                .model_arg,
            "opencode-go/deepseek-v4.1-flash"
        );
        let notices = adapter.preflight_notices();
        assert_eq!(notices.len(), 1);
        assert!(notices[0].contains("cached model metadata"), "{notices:?}");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn opencode_deny_subagent_config_merges_without_clobbering_user_keys() {
        let fresh: Value =
            serde_json::from_str(&opencode_permission_config(None, false)).expect("parse fresh");
        assert_eq!(fresh["permission"]["subagent"], "deny");
        assert_eq!(fresh["permission"]["task"], "deny");

        let merged: Value = serde_json::from_str(&opencode_permission_config(
            Some(r#"{"theme":"dark","permission":{"bash":"allow"}}"#),
            false,
        ))
        .expect("parse merged");
        assert_eq!(merged["theme"], "dark");
        assert_eq!(merged["permission"]["bash"], "allow");
        assert_eq!(merged["permission"]["subagent"], "deny");
        assert_eq!(merged["permission"]["task"], "deny");
    }

    #[test]
    fn opencode_delegate_only_config_denies_file_mutations_and_keeps_shell() {
        let cfg: Value = serde_json::from_str(&opencode_permission_config(
            Some(r#"{"theme":"dark","permission":{"bash":"allow"}}"#),
            true,
        ))
        .expect("parse delegate config");
        assert_eq!(cfg["theme"], "dark");
        assert_eq!(cfg["permission"]["bash"], "deny");
        assert_eq!(cfg["permission"]["subagent"], "deny");
        assert_eq!(cfg["permission"]["task"], "deny");
        assert_eq!(cfg["permission"]["edit"], "deny");
        assert_eq!(cfg["permission"]["write"], "deny");
        assert_eq!(cfg["permission"]["patch"], "deny");

        let regular: Value =
            serde_json::from_str(&opencode_permission_config(None, false)).expect("parse regular");
        assert!(regular["permission"]["edit"].is_null());
        assert!(regular["permission"]["write"].is_null());
        assert!(regular["permission"]["patch"].is_null());
    }

    #[test]
    fn opencode_runtime_config_translates_local_and_remote_mcp_servers() {
        let mut servers = std::collections::BTreeMap::new();
        servers.insert(
            "local-srv".to_owned(),
            crate::mcp::McpServerConfig {
                command: "npx".to_owned(),
                args: vec!["-y".to_owned(), "server".to_owned()],
                env: std::collections::BTreeMap::from([("TOKEN".to_owned(), "x".to_owned())]),
                ..Default::default()
            },
        );
        servers.insert(
            "http-srv".to_owned(),
            crate::mcp::McpServerConfig {
                transport: Some("http".to_owned()),
                url: Some("https://example.test/mcp".to_owned()),
                headers: std::collections::BTreeMap::from([(
                    "Authorization".to_owned(),
                    "Bearer t".to_owned(),
                )]),
                ..Default::default()
            },
        );
        servers.insert(
            "sse-srv".to_owned(),
            crate::mcp::McpServerConfig {
                transport: Some("sse".to_owned()),
                url: Some("https://example.test/sse".to_owned()),
                ..Default::default()
            },
        );
        let cfg: Value =
            serde_json::from_str(&opencode_runtime_config(None, false, &servers, Vec::new()))
                .expect("parse");

        assert_eq!(cfg["mcp"]["local-srv"]["type"], "local");
        assert_eq!(
            cfg["mcp"]["local-srv"]["command"],
            serde_json::json!(["npx", "-y", "server"])
        );
        assert_eq!(cfg["mcp"]["local-srv"]["enabled"], true);
        assert_eq!(cfg["mcp"]["local-srv"]["environment"]["TOKEN"], "x");

        assert_eq!(cfg["mcp"]["http-srv"]["type"], "remote");
        assert_eq!(cfg["mcp"]["http-srv"]["url"], "https://example.test/mcp");
        assert_eq!(cfg["mcp"]["http-srv"]["enabled"], true);
        assert_eq!(
            cfg["mcp"]["http-srv"]["headers"]["Authorization"],
            "Bearer t"
        );

        assert_eq!(cfg["mcp"]["sse-srv"]["type"], "remote");
        assert_eq!(cfg["mcp"]["sse-srv"]["url"], "https://example.test/sse");
        assert_eq!(cfg["mcp"]["sse-srv"]["enabled"], true);
        assert!(cfg["mcp"]["sse-srv"]["headers"].is_null());
    }

    #[test]
    fn opencode_runtime_config_preserves_existing_permissions_and_mcp_entries() {
        let servers = std::collections::BTreeMap::from([(
            "dingo-srv".to_owned(),
            crate::mcp::McpServerConfig {
                url: Some("https://example.test/dingo".to_owned()),
                transport: Some("http".to_owned()),
                ..Default::default()
            },
        )]);
        let cfg: Value = serde_json::from_str(&opencode_runtime_config(
            Some(r#"{"theme":"dark","permission":{"bash":"allow"},"mcp":{"keep":{"type":"local","command":["x"],"enabled":true}}}"#),
            false,
            &servers,
            Vec::new(),
        ))
        .expect("parse merged");
        assert_eq!(cfg["theme"], "dark");
        assert_eq!(cfg["permission"]["bash"], "allow");
        assert_eq!(cfg["permission"]["subagent"], "deny");
        assert_eq!(cfg["permission"]["task"], "deny");
        assert_eq!(cfg["mcp"]["keep"]["type"], "local");
        assert_eq!(cfg["mcp"]["dingo-srv"]["type"], "remote");
        assert_eq!(cfg["mcp"]["dingo-srv"]["url"], "https://example.test/dingo");
    }

    #[test]
    fn opencode_runtime_config_delegate_only_denies_mutations_with_servers() {
        let servers = std::collections::BTreeMap::from([(
            "dingo-srv".to_owned(),
            crate::mcp::McpServerConfig {
                command: "echo".to_owned(),
                ..Default::default()
            },
        )]);
        let cfg: Value = serde_json::from_str(&opencode_runtime_config(
            Some(r#"{"permission":{"bash":"allow"}}"#),
            true,
            &servers,
            Vec::new(),
        ))
        .expect("parse delegate config");
        assert_eq!(cfg["permission"]["bash"], "deny");
        assert_eq!(cfg["permission"]["subagent"], "deny");
        assert_eq!(cfg["permission"]["task"], "deny");
        assert_eq!(cfg["permission"]["edit"], "deny");
        assert_eq!(cfg["permission"]["write"], "deny");
        assert_eq!(cfg["permission"]["patch"], "deny");
        assert_eq!(cfg["mcp"]["dingo-srv"]["type"], "local");
    }

    #[test]
    fn opencode_runtime_config_empty_servers_adds_no_mcp_key() {
        let empty = std::collections::BTreeMap::new();
        let cfg: Value =
            serde_json::from_str(&opencode_runtime_config(None, false, &empty, Vec::new()))
                .expect("parse empty");
        assert!(cfg.get("mcp").is_none());
        assert_eq!(cfg["permission"]["subagent"], "deny");
    }

    #[test]
    fn claude_delegate_only_disallows_edit_write_notebook() {
        let (flag, tools) = claude_disallowed_tools_arg(true).expect("delegate-only flags");
        assert_eq!(flag, "--disallowedTools");
        for tool in ["Bash", "Edit", "Write", "MultiEdit", "NotebookEdit"] {
            assert!(
                tools.split(',').any(|t| t == tool),
                "{tool} missing: {tools}"
            );
        }
        assert_eq!(claude_disallowed_tools_arg(false), None);
    }

    #[cfg(unix)]
    #[test]
    fn claude_and_agy_pass_configured_effort_flag() {
        for kind in [CliKind::Claude, CliKind::Agy] {
            let with = recorded_args(kind, Some(EffortLevel::XHigh));
            let lines: Vec<&str> = with.lines().collect();
            let pos = lines
                .iter()
                .position(|l| *l == "--effort")
                .unwrap_or_else(|| panic!("{kind}: missing --effort in {lines:?}"));
            assert_eq!(lines[pos + 1], "xhigh", "{kind}");

            let without = recorded_args(kind, None);
            assert!(
                !without.lines().any(|l| l == "--effort"),
                "{kind}: {without}"
            );
        }
    }
    use super::*;

    #[test]
    fn parses_agy_stream_json_turn() {
        let lines = [
            r#"{"event":"init","conversation_id":"c1","init":{"model":"gemini-4-neon-high","tools":["write_file"]}}"#,
            r#"{"event":"step_update","step_update":{"step_index":0,"state":"DONE","step_type":"user_input"}}"#,
            r#"{"event":"step_update","step_update":{"step_index":2,"state":"ACTIVE","step_type":"tool","tool_name":"write_file","tool_info":{"name":"write_file","parameters":{"Path":"/tmp/x"}}}}"#,
            r#"{"event":"step_update","step_update":{"step_index":2,"state":"DONE","step_type":"tool","tool_name":"write_file"}}"#,
            r#"{"event":"step_update","step_update":{"step_index":3,"state":"ACTIVE","step_type":"agent_response","text_delta":"DONE"}}"#,
            r#"{"event":"result","result":{"status":"SUCCESS","response":"DONE\n","usage":{"input_tokens":10,"output_tokens":2,"thinking_tokens":3,"cache_read_tokens":5}}}"#,
        ];
        let events: Vec<AgentEvent> = lines.iter().flat_map(|l| parse_agy_line(l)).collect();
        assert_eq!(
            events,
            vec![
                AgentEvent::Started {
                    cli: CliKind::Agy,
                    model: Some("gemini-4-neon-high".to_owned()),
                    session_id: Some("c1".to_owned()),
                },
                AgentEvent::ToolCall {
                    name: "write_file".to_owned(),
                    input: serde_json::json!({"Path": "/tmp/x"}),
                },
                AgentEvent::ToolResult {
                    name: "write_file".to_owned(),
                    output: String::new(),
                    is_error: false,
                },
                AgentEvent::TextDelta {
                    text: "DONE".to_owned()
                },
                AgentEvent::Usage {
                    input_tokens: 10,
                    output_tokens: 5,
                    cache_read_tokens: 5,
                    cache_write_tokens: 0,
                    cumulative: true,
                },
                AgentEvent::Completed {
                    summary: Some("DONE".to_owned())
                },
            ]
        );
    }

    #[test]
    fn parses_agy_error_result_and_permission_flags() {
        let line = r#"{"event":"result","result":{"status":"ERROR","response":"","error":"Individual quota reached."}}"#;
        let events = parse_agy_line(line);
        assert!(matches!(
            events.last(),
            Some(AgentEvent::Failed { message }) if message == "Individual quota reached."
        ));
        use crate::permissions::PermissionMode;
        assert_eq!(
            agy_permission_args(false, PermissionMode::Auto),
            vec!["--mode", "accept-edits"],
            "Auto must gate agy like the other CLIs, never skip its permission prompts"
        );
        assert_eq!(
            agy_permission_args(true, PermissionMode::Auto),
            vec!["--mode", "plan"]
        );
        assert_eq!("agy".parse::<CliKind>(), Ok(CliKind::Agy));
        assert_eq!(CliKind::Agy.to_string(), "agy");
    }

    #[test]
    fn new_provider_kinds_parse_and_codex_jsonl_parses() {
        for (name, expected) in [
            ("openai", CliKind::OpenAi),
            ("openrouter", CliKind::OpenRouter),
            ("deepseek", CliKind::DeepSeek),
            ("ollama", CliKind::Ollama),
            ("anthropic", CliKind::Anthropic),
            ("claude-api", CliKind::Anthropic),
            ("refuseless", CliKind::Refuseless),
            ("refuse-less", CliKind::Refuseless),
            ("codex", CliKind::Codex),
        ] {
            assert_eq!(name.parse::<CliKind>(), Ok(expected));
        }

        let started = parse_codex_line(r#"{"type":"thread.started","thread_id":"th_123"}"#);
        assert!(matches!(
            started.first(),
            Some(AgentEvent::Started { cli: CliKind::Codex, session_id: Some(s), .. }) if s == "th_123"
        ));

        let msg = parse_codex_line(
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"All set"}}"#,
        );
        assert!(matches!(
            msg.first(),
            Some(AgentEvent::TextDelta { text }) if text == "All set"
        ));

        let cmd = parse_codex_line(
            r#"{"type":"item.completed","item":{"type":"command_execution","command":"cargo test","aggregated_output":"ok","exit_code":0}}"#,
        );
        assert_eq!(cmd.len(), 2);
        assert!(matches!(&cmd[0], AgentEvent::ToolCall { name, .. } if name == "bash"));
        assert!(matches!(
            &cmd[1],
            AgentEvent::ToolResult {
                is_error: false,
                ..
            }
        ));

        let done = parse_codex_line(
            r#"{"type":"turn.completed","usage":{"input_tokens":100,"cached_input_tokens":40,"output_tokens":25}}"#,
        );
        assert!(matches!(
            done.first(),
            Some(AgentEvent::Usage {
                input_tokens: 60,
                output_tokens: 25,
                cache_read_tokens: 40,
                ..
            })
        ));
        assert!(matches!(done.last(), Some(AgentEvent::Completed { .. })));
    }

    #[test]
    fn agent_event_round_trip_serialization() {
        let events = vec![
            AgentEvent::Started {
                cli: CliKind::Claude,
                model: Some("sonnet".to_owned()),
                session_id: Some("sess_abc".to_owned()),
            },
            AgentEvent::TextDelta {
                text: "Analyzing repository...".to_owned(),
            },
            AgentEvent::ToolCall {
                name: "read_file".to_owned(),
                input: serde_json::json!({ "path": "Cargo.toml" }),
            },
            AgentEvent::ToolResult {
                name: "read_file".to_owned(),
                output: "[workspace]".to_owned(),
                is_error: false,
            },
            AgentEvent::Usage {
                input_tokens: 1200,
                output_tokens: 350,
                cache_read_tokens: 40_000,
                cache_write_tokens: 500,
                cumulative: false,
            },
            AgentEvent::Completed {
                summary: Some("Done".to_owned()),
            },
            AgentEvent::Failed {
                message: "process exited with status 1".to_owned(),
            },
        ];

        for event in events {
            let json = serde_json::to_string(&event).expect("serialize AgentEvent");
            let parsed: AgentEvent = serde_json::from_str(&json).expect("deserialize AgentEvent");
            assert_eq!(parsed, event);
        }
    }

    #[test]
    fn cli_kind_display_and_parse() {
        assert_eq!(CliKind::Claude.to_string(), "claude");
        assert_eq!(CliKind::OpenCode.to_string(), "opencode");
        assert_eq!("claude".parse::<CliKind>(), Ok(CliKind::Claude));
        assert_eq!("opencode".parse::<CliKind>(), Ok(CliKind::OpenCode));
        assert_eq!("gemini".parse::<CliKind>(), Ok(CliKind::Antigravity));
        assert!("unknown".parse::<CliKind>().is_err());
    }

    #[test]
    fn parses_claude_stream_json_events() {
        assert_eq!(
            parse_claude_line(r#"{"type":"system","subtype":"init","model":"claude-opus-5-5"}"#),
            vec![AgentEvent::Started {
                cli: CliKind::Claude,
                model: Some("claude-opus-5-5".to_owned()),
                session_id: None,
            }]
        );

        assert_eq!(
            parse_claude_line(
                r#"{"type":"assistant","message":{"content":[{"type":"text","text":"OK"},{"type":"tool_use","name":"Read","input":{"path":"Cargo.toml"}}]}}"#
            ),
            vec![
                AgentEvent::TextDelta {
                    text: "OK".to_owned()
                },
                AgentEvent::ToolCall {
                    name: "Read".to_owned(),
                    input: serde_json::json!({"path": "Cargo.toml"}),
                }
            ]
        );

        assert_eq!(
            parse_claude_line(
                r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"done","is_error":false}]}}"#
            ),
            vec![AgentEvent::ToolResult {
                name: "toolu_1".to_owned(),
                output: "done".to_owned(),
                is_error: false,
            }]
        );

        assert_eq!(
            parse_claude_line(
                r#"{"type":"result","is_error":false,"result":"OK","usage":{"input_tokens":2,"cache_creation_input_tokens":52713,"cache_read_input_tokens":0,"output_tokens":84}}"#
            ),
            vec![
                AgentEvent::Usage {
                    input_tokens: 2,
                    output_tokens: 84,
                    cache_read_tokens: 0,
                    cache_write_tokens: 52_713,
                    cumulative: true,
                },
                AgentEvent::Completed {
                    summary: Some("OK".to_owned()),
                }
            ]
        );

        assert!(parse_claude_line(r#"{"type":"rate_limit_event"}"#).is_empty());
        assert!(parse_claude_line("not json").is_empty());
    }

    #[test]
    fn parses_opencode_json_events() {
        assert_eq!(
            parse_opencode_line(
                r#"{"type":"step_start","sessionID":"ses_1","part":{"type":"step-start"}}"#
            ),
            vec![AgentEvent::Started {
                cli: CliKind::OpenCode,
                model: None,
                session_id: Some("ses_1".to_owned()),
            }]
        );

        assert_eq!(
            parse_opencode_line(r#"{"type":"text","part":{"type":"text","text":"OK"}}"#),
            vec![AgentEvent::TextDelta {
                text: "OK".to_owned(),
            }]
        );

        assert_eq!(
            parse_opencode_line(
                r#"{"type":"tool_use","part":{"type":"tool","tool":"bash","state":{"input":{"command":"ls"},"output":"Cargo.toml","status":"completed"}}}"#
            ),
            vec![
                AgentEvent::ToolCall {
                    name: "bash".to_owned(),
                    input: serde_json::json!({"command": "ls"}),
                },
                AgentEvent::ToolResult {
                    name: "bash".to_owned(),
                    output: "Cargo.toml".to_owned(),
                    is_error: false,
                }
            ]
        );

        assert_eq!(
            parse_opencode_line(
                r#"{"type":"step_finish","part":{"reason":"stop","tokens":{"input":65546,"output":2,"cache":{"write":0,"read":0}}}}"#
            ),
            vec![
                AgentEvent::Usage {
                    input_tokens: 65546,
                    output_tokens: 2,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                    cumulative: false,
                },
                AgentEvent::Completed { summary: None }
            ]
        );

        assert_eq!(
            parse_opencode_line(r#"{"type":"error","message":"auth failed"}"#),
            vec![AgentEvent::Failed {
                message: "auth failed".to_owned(),
            }]
        );

        assert!(parse_opencode_line("plain text").is_empty());
    }

    #[test]
    fn agy_defaults_to_non_dangerous_permissions_without_run_context() {
        let args = resolve_agy_permission_args(None);
        assert!(!args.contains(&"--dangerously-skip-permissions"));
        assert_eq!(args, vec!["--mode", "accept-edits"]);
    }

    #[test]
    fn agy_delegate_only_alpha_runs_in_plan_mode_even_in_auto() {
        let ctx = |actor: crate::actor::ActorContext| crate::tools::ToolRunContext {
            run_id: "agy".to_owned(),
            data_dir: std::path::PathBuf::from("."),
            project_root: std::path::PathBuf::from("."),
            read_only: false,
            actor,
            max_tool_calls: 1,
            cancel_flag: None,
            permission_policy: Default::default(),
            approval_handler: None,
        };
        let alpha = resolve_agy_permission_args(Some(&ctx(crate::actor::ActorContext::alpha())));
        assert_eq!(alpha, vec!["--mode", "plan"]);
        let user = resolve_agy_permission_args(Some(&ctx(crate::actor::ActorContext::user())));
        assert_eq!(user, vec!["--mode", "accept-edits"]);
    }

    fn delegate_ctx(handler: bool) -> crate::tools::ToolRunContext {
        let approval_handler: Option<crate::permissions::ApprovalCallback> =
            handler.then(|| Arc::new(|_: crate::permissions::ApprovalRequest| true) as _);
        crate::tools::ToolRunContext {
            run_id: "alpha-run".to_owned(),
            data_dir: PathBuf::from("/data/dingo"),
            project_root: PathBuf::from("."),
            read_only: false,
            actor: crate::actor::ActorContext::alpha(),
            max_tool_calls: 4,
            cancel_flag: None,
            permission_policy: Default::default(),
            approval_handler,
        }
    }

    #[test]
    fn delegate_only_alpha_gets_dispatch_endpoint_without_daemon() {
        let exe = std::path::Path::new("/bin/dingo");
        let cwd = std::path::Path::new(".");
        let (registration, server) = delegate_endpoint(&delegate_ctx(false), exe, cwd)
            .expect("daemon-less Alpha must keep a delegation endpoint");
        assert!(registration.is_none());
        assert_eq!(server.command, "/bin/dingo");
        assert_eq!(server.args, vec!["delegate-tools", "alpha-run"]);
        assert_eq!(server.env["DINGO_DATA_DIR"], "/data/dingo");

        let codex = codex_delegate_config(&server);
        assert!(codex.starts_with("mcp_servers.dingo_session={command=\"/bin/dingo\""));
        assert!(codex.contains(r#"args=["delegate-tools","alpha-run"]"#));
        assert!(codex.contains(r#"env={DINGO_DATA_DIR="/data/dingo"}"#));
        assert!(codex.contains(r#"spawn_subagent={approval_mode="approve"}"#));

        // Daemon turns keep the scoped session registry when the socket is live.
        #[cfg(unix)]
        {
            let short = uuid::Uuid::new_v4().simple().to_string();
            let socket_dir =
                std::path::PathBuf::from("/tmp").join(format!("dg-del-{}", &short[..8]));
            std::fs::create_dir_all(&socket_dir).unwrap();
            let _listener =
                std::os::unix::net::UnixListener::bind(crate::server::socket_path(&socket_dir))
                    .unwrap();
            let mut daemon_ctx = delegate_ctx(true);
            daemon_ctx.data_dir = socket_dir.clone();
            let (registration, server) = delegate_endpoint(&daemon_ctx, exe, cwd).unwrap();
            assert!(registration.is_some());
            assert_eq!(server.args[0], "session-tools");
            // A local turn (no approval handler) must not be routed to the daemon socket even
            // when one is running: its scoped session lives in this process.
            let mut local_ctx = delegate_ctx(false);
            local_ctx.data_dir = socket_dir.clone();
            let (registration, server) = delegate_endpoint(&local_ctx, exe, cwd).unwrap();
            assert!(registration.is_none());
            assert_eq!(server.args[0], "delegate-tools");
            let _ = std::fs::remove_dir_all(&socket_dir);
        }

        // Read-only and Ask-without-approver runs get no unattended spawn path.
        let mut read_only = delegate_ctx(false);
        read_only.read_only = true;
        assert!(delegate_endpoint(&read_only, exe, cwd).is_none());
        let mut ask = delegate_ctx(false);
        ask.permission_policy.mode = PermissionMode::Ask;
        assert!(delegate_endpoint(&ask, exe, cwd).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn agy_delegate_only_prompt_uses_tracked_dispatch() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("dingo-agy-delegate-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("args.txt");
        let bin = dir.join("fake-agy");
        std::fs::write(
            &bin,
            format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n", out.display()),
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let ctx = crate::tools::ToolRunContext {
            run_id: "alpha-agy".to_owned(),
            data_dir: dir.join("data"),
            project_root: dir.clone(),
            read_only: false,
            max_tool_calls: 4,
            cancel_flag: None,
            permission_policy: Default::default(),
            approval_handler: None,
            actor: crate::actor::ActorContext::alpha(),
        };
        let _guard = crate::tools::enter_run_context(ctx);
        let req = AdapterRequest {
            prompt: "TASK".to_owned(),
            working_dir: dir.clone(),
            role_instructions: None,
        };
        let _ = AgyAdapter::with_binary(bin).run(&req, &mut |_| {});
        let args = std::fs::read_to_string(&out).unwrap();
        assert!(args.contains("--mode\nplan\n"), "{args}");
        assert!(
            args.contains(r#"${DINGO_BIN:-dingo}" dispatch --parent "$DINGO_RUN_ID""#),
            "{args}"
        );
        assert!(args.contains("TASK"), "{args}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn claude_results_carry_the_name_of_their_tool() {
        let mut parser = ClaudeStreamParser::default();
        let lines = [
            r#"{"type":"assistant","message":{"id":"m1","content":[{"type":"tool_use","id":"toolu_1","name":"Read","input":{}}]}}"#,
            r#"{"type":"assistant","message":{"id":"m1","content":[{"type":"tool_use","id":"toolu_2","name":"Grep","input":{}}]}}"#,
            // The second call can be ready first.
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_2","content":"b"}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"a"}]}}"#,
        ];
        let results: Vec<_> = lines
            .iter()
            .flat_map(|line| parser.parse_line(line))
            .filter_map(|event| match event {
                AgentEvent::ToolResult { name, output, .. } => Some((name, output)),
                _ => None,
            })
            .collect();
        let pair = |name: &str, output: &str| (name.to_owned(), output.to_owned());
        assert_eq!(results, [pair("Grep", "b"), pair("Read", "a")]);
    }

    #[test]
    fn claude_stream_parser_tracks_active_turn_usage_not_cumulative_sum() {
        let mut parser = ClaudeStreamParser::default();
        let lines = [
            r#"{"type":"assistant","message":{"id":"msg_1","content":[{"type":"text","text":"step1"}],"usage":{"input_tokens":10,"cache_read_input_tokens":20000,"cache_creation_input_tokens":0,"output_tokens":50}}}"#,
            r#"{"type":"assistant","message":{"id":"msg_2","content":[{"type":"text","text":"step2"}],"usage":{"input_tokens":15,"cache_read_input_tokens":25000,"cache_creation_input_tokens":500,"output_tokens":60}}}"#,
            r#"{"type":"result","is_error":false,"result":"done","usage":{"input_tokens":25,"cache_read_input_tokens":45000,"cache_creation_input_tokens":500,"output_tokens":110}}"#,
        ];
        let mut events = Vec::new();
        for line in lines {
            events.extend(parser.parse_line(line));
        }
        events.extend(parser.flush());

        let usages: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::Usage {
                    input_tokens,
                    output_tokens,
                    cache_read_tokens,
                    cache_write_tokens,
                    ..
                } => Some((
                    *input_tokens,
                    *output_tokens,
                    *cache_read_tokens,
                    *cache_write_tokens,
                )),
                _ => None,
            })
            .collect();
        // Two per-turn usages emitted; cumulative result usage suppressed to prevent double counting
        // and premature auto-compact.
        assert_eq!(usages, vec![(10, 50, 20_000, 0), (15, 60, 25_000, 500)]);
    }

    #[test]
    fn adapter_error_classification_and_retry_after() {
        let rl = classify_cli_failure(
            "claude",
            Some(1),
            "HTTP 429 rate_limit_error Retry-After: 42",
            None,
        );
        assert!(rl.is_retryable());
        assert_eq!(rl.retry_after(), Some(Duration::from_secs(42)));
        assert!(matches!(rl, AdapterError::RateLimited { .. }));

        let tr = classify_cli_failure("claude", Some(1), "HTTP 503 Service Unavailable", None);
        assert!(tr.is_retryable());
        assert!(matches!(tr, AdapterError::Transient(_)));

        let pf = classify_cli_failure("claude", Some(1), "invalid argument", None);
        assert!(!pf.is_retryable());
        assert!(matches!(pf, AdapterError::ProcessFailed { .. }));
    }

    #[cfg(unix)]
    #[test]
    fn streaming_command_handles_invalid_utf8_without_dropping_events() {
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            r#"printf '\377\376bad-utf8\n{"type":"text","part":{"type":"text","text":"alive"}}\n'"#,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

        let mut events = Vec::new();
        let res = run_streaming_command_with_timeouts(
            "sh",
            cmd,
            "",
            Some(Duration::from_secs(5)),
            Some(Duration::from_secs(5)),
            parse_opencode_line,
            &mut |e| events.push(e),
        );
        assert!(res.is_ok(), "expected ok, got {res:?}");
        assert_eq!(
            events,
            vec![AgentEvent::TextDelta {
                text: "alive".to_owned()
            }]
        );
    }

    #[cfg(unix)]
    #[test]
    fn streaming_command_enforces_wall_timeout_and_cleans_up_children() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 30 & sleep 30"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let started = Instant::now();
        let err = run_streaming_command_with_timeouts(
            "sh",
            cmd,
            "",
            Some(Duration::from_millis(200)),
            None,
            parse_opencode_line,
            &mut |_| {},
        )
        .expect_err("wall timeout expected");
        assert!(matches!(err, AdapterError::TimedOut { .. }));
        assert!(err.is_retryable());
        assert!(started.elapsed() < Duration::from_secs(4));
    }

    #[cfg(unix)]
    #[test]
    fn streaming_command_enforces_idle_timeout() {
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            r#"printf '{"type":"text","part":{"type":"text","text":"hi"}}\n'; sleep 30"#,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

        let started = Instant::now();
        let mut events = Vec::new();
        let err = run_streaming_command_with_timeouts(
            "sh",
            cmd,
            "",
            Some(Duration::from_secs(10)),
            Some(Duration::from_millis(250)),
            parse_opencode_line,
            &mut |e| events.push(e),
        )
        .expect_err("idle timeout expected");
        assert!(matches!(err, AdapterError::TimedOut { .. }));
        assert_eq!(
            events,
            vec![AgentEvent::TextDelta {
                text: "hi".to_owned()
            }]
        );
        assert!(started.elapsed() < Duration::from_secs(4));
    }

    #[test]
    fn adapter_for_with_model_does_not_mutate_process_env() {
        let before_claude = std::env::var("DINGO_CLAUDE_MODEL").ok();
        let before_ag = std::env::var("DINGO_ANTIGRAVITY_MODEL").ok();
        let _c = adapter_for_with_model(CliKind::ClaudeOauth, Some("claude-opus-4-6"));
        let _a = adapter_for_with_model(CliKind::Antigravity, Some("gemini-4-neon-high"));
        assert_eq!(std::env::var("DINGO_CLAUDE_MODEL").ok(), before_claude);
        assert_eq!(std::env::var("DINGO_ANTIGRAVITY_MODEL").ok(), before_ag);
    }

    fn thinking(text: &str) -> AgentEvent {
        AgentEvent::Thinking {
            text: text.to_owned(),
        }
    }

    #[test]
    fn claude_thinking_blocks_become_thinking_events_beside_the_answer() {
        let events = parse_claude_line(
            r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":" Weigh both. ","signature":"s"},{"type":"thinking","thinking":"","signature":"s"},{"type":"redacted_thinking","data":"x"},{"type":"text","text":"OK"}]}}"#,
        );
        assert_eq!(
            events,
            vec![
                thinking("Weigh both."),
                thinking(""),
                thinking(""),
                AgentEvent::TextDelta {
                    text: "OK".to_owned()
                },
            ]
        );
    }

    #[test]
    fn opencode_and_codex_reasoning_become_thinking_events() {
        assert_eq!(
            parse_opencode_line(
                r#"{"type":"reasoning","part":{"type":"reasoning","text":"Mixed box is AA."}}"#
            ),
            vec![thinking("Mixed box is AA.")]
        );
        for (item, expected) in [
            (r#"{"type":"reasoning","text":"**Plan**"}"#, "**Plan**"),
            (
                r#"{"type":"reasoning","summary":["One","Two"]}"#,
                "One\n\nTwo",
            ),
            (
                r#"{"type":"reasoning","summary":[{"type":"summary_text","text":"One"}]}"#,
                "One",
            ),
            (
                r#"{"type":"reasoning","summary":[],"encrypted_content":"gAAAA"}"#,
                "",
            ),
        ] {
            let line = format!(r#"{{"type":"item.completed","item":{item}}}"#);
            assert_eq!(parse_codex_line(&line), vec![thinking(expected)], "{item}");
        }
    }

    #[test]
    fn usage_says_whether_it_sums_several_requests() {
        let cumulative = |events: &[AgentEvent]| {
            events.iter().find_map(|e| match e {
                AgentEvent::Usage { cumulative, .. } => Some(*cumulative),
                _ => None,
            })
        };
        let assistant = r#"{"type":"assistant","message":{"id":"m1","usage":{"input_tokens":2,"cache_read_input_tokens":100,"output_tokens":5},"content":[]}}"#;
        let result = r#"{"type":"result","result":"OK","usage":{"input_tokens":9,"cache_read_input_tokens":900,"output_tokens":50}}"#;
        assert_eq!(cumulative(&parse_claude_line(assistant)), Some(false));
        assert_eq!(cumulative(&parse_claude_line(result)), Some(true));

        let mut parser = ClaudeStreamParser::default();
        let mut events = parser.parse_line(assistant);
        events.extend(parser.parse_line(result));
        let usage: Vec<_> = events
            .iter()
            .filter(|e| matches!(e, AgentEvent::Usage { .. }))
            .collect();
        assert_eq!(
            usage.len(),
            1,
            "the turn total must not replace the request"
        );
        assert_eq!(cumulative(&events), Some(false));

        assert_eq!(
            cumulative(&parse_codex_line(
                r#"{"type":"turn.completed","usage":{"input_tokens":100,"output_tokens":25}}"#
            )),
            Some(true)
        );
        // Per-request usage keeps the JSON that older readers know.
        let json = serde_json::to_string(
            events
                .iter()
                .find(|e| matches!(e, AgentEvent::Usage { .. }))
                .unwrap(),
        )
        .unwrap();
        assert!(!json.contains("cumulative"), "{json}");
    }

    #[cfg(unix)]
    #[test]
    fn claude_and_opencode_are_asked_for_readable_thinking() {
        let claude = recorded_args(CliKind::Claude, None);
        let lines: Vec<&str> = claude.lines().collect();
        let at = lines.iter().position(|l| *l == "--settings").expect("flag");
        assert_eq!(lines[at + 1], r#"{"showThinkingSummaries":true}"#);
        let opencode = recorded_args(CliKind::OpenCode, None);
        assert!(opencode.lines().any(|l| l == "--thinking"), "{opencode}");
    }

    /// What a stub CLI got for `request`: its arguments, its stdin, and the instruction file.
    #[cfg(unix)]
    fn received(kind: CliKind, request: &AdapterRequest) -> (Vec<String>, String, String) {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("dingo-received-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("fake-cli");
        // It answers before it reads, as a CLI that logs its start does.
        let script =
            "#!/bin/sh\ncd \"$(dirname \"$0\")\"\nhead -c 200000 /dev/zero | tr '\\0' '\\n'\n\
             printf '%s\\n' \"$@\" > args\ncat > stdin\n: > file\n\
             while [ $# -gt 0 ]; do\n\
             [ \"$1\" = --append-system-prompt-file ] && cat \"$2\" > file\nshift\ndone\n";
        std::fs::write(&bin, script).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let request = AdapterRequest {
            working_dir: dir.clone(),
            ..request.clone()
        };
        let limit = Some(Duration::from_secs(20));
        let ran = match kind {
            CliKind::Claude => ClaudeAdapter::with_binary(bin)
                .with_timeouts(limit, None)
                .run(&request, &mut |_| {}),
            CliKind::OpenCode => OpenCodeAdapter::with_binary(bin)
                .with_timeouts(limit, None)
                .run(&request, &mut |_| {}),
            CliKind::Codex => CodexAdapter::with_binary(bin)
                .with_timeouts(limit, None)
                .run(&request, &mut |_| {}),
            CliKind::Agy => AgyAdapter::with_binary(bin)
                .with_timeouts(limit, None)
                .run(&request, &mut |_| {}),
            other => panic!("unsupported {other}"),
        };
        ran.expect("stub CLI ran");
        let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap();
        let args = read("args").lines().map(str::to_owned).collect();
        let got = (args, read("stdin"), read("file"));
        let _ = std::fs::remove_dir_all(&dir);
        got
    }

    #[cfg(unix)]
    #[test]
    fn a_prompt_of_any_size_reaches_the_cli_through_stdin() {
        let request = AdapterRequest {
            prompt: format!(
                "--first line\n{}\nlast \"line\" 100%",
                "ş".repeat(1_000_000)
            ),
            working_dir: PathBuf::new(),
            role_instructions: None,
        };
        for kind in [CliKind::Claude, CliKind::OpenCode, CliKind::Codex] {
            let (args, stdin, _) = received(kind, &request);
            assert!(stdin == request.prompt, "{kind} got {} bytes", stdin.len());
            assert!(!args.iter().any(|arg| arg.contains("first line")), "{kind}");
        }
        let (args, stdin, _) = received(CliKind::Agy, &request);
        let at = args.iter().position(|arg| arg == "--input-format");
        assert_eq!(args[at.expect("streamed") + 1], "stream-json");
        assert!(!args.iter().any(|arg| arg == "--print"), "{args:?}");
        assert_eq!(stdin.lines().count(), 1);
        let message: Value = serde_json::from_str(&stdin).unwrap();
        assert_eq!(message["event"], "user");
        assert!(message["message"]["content"] == *request.prompt);
    }

    #[cfg(unix)]
    #[test]
    fn long_instructions_reach_claude_in_a_file_that_is_deleted() {
        let request = |instructions: String| AdapterRequest {
            prompt: "hi".to_owned(),
            working_dir: PathBuf::new(),
            role_instructions: Some(instructions),
        };
        let long = "Follow the rules.\n".repeat(20_000);
        let (args, _, file) = received(CliKind::Claude, &request(long.clone()));
        assert!(file == long.trim(), "got {} bytes", file.len());
        let at = args.iter().position(|a| a == "--append-system-prompt-file");
        let path = &args[at.expect("file argument") + 1];
        assert!(!std::path::Path::new(path).exists(), "{path} is left over");

        let (args, _, file) = received(CliKind::Claude, &request("Be brief.".to_owned()));
        assert!(args.contains(&"Be brief.".to_owned()), "{args:?}");
        assert_eq!(file, "");
    }

    #[cfg(unix)]
    #[test]
    fn codex_gets_instructions_as_a_setting_and_only_the_message_as_prompt() {
        let request = |instructions: String| AdapterRequest {
            prompt: "hi".to_owned(),
            working_dir: PathBuf::new(),
            role_instructions: Some(instructions),
        };
        let (args, stdin, _) = received(CliKind::Codex, &request("Say \"yes\".\nBe brief.".into()));
        let setting = args
            .iter()
            .find_map(|arg| arg.strip_prefix("developer_instructions="))
            .expect("instructions setting");
        let parsed: toml::Table = format!("text={setting}").parse().unwrap();
        assert_eq!(parsed["text"].as_str(), Some("Say \"yes\".\nBe brief."));
        assert_eq!(stdin, "hi");

        // Longer than an argument may be.
        let long = "Follow the rules.\n".repeat(20_000);
        let (args, stdin, _) = received(CliKind::Codex, &request(long.clone()));
        assert!(!args.iter().any(|arg| arg.contains("Follow the rules")));
        assert!(stdin == format!("{}\n\nhi", long.trim()));
    }

    #[cfg(unix)]
    #[test]
    fn thinking_counts_as_activity_for_the_idle_timeout() {
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(r#"for i in 1 2 3 4 5; do echo '{"type":"reasoning","part":{"text":"still on it"}}'; sleep 0.3; done"#)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut thoughts = 0;
        run_streaming_command_with_timeouts(
            "sh",
            cmd,
            "",
            None,
            Some(Duration::from_millis(900)),
            parse_opencode_line,
            &mut |event| thoughts += usize::from(event == thinking("still on it")),
        )
        .expect("a model that keeps thinking is not idle");
        assert_eq!(thoughts, 5);
    }
}
