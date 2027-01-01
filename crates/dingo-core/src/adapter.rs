//! CLI adapter boundary, subprocess runners, and normalized agent event protocol.

use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::build_dirs::BuildDirs;
use crate::cli_settings::{codex_overrides, held_back_for_run, HeldBack};
use crate::clock::awake_ms;
use crate::config::{EffortLevel, TimeoutsConfig};
use crate::permissions::{ApprovalRequest, PermissionMode};
use crate::process::{
    configure_process_group, kill_process_group_immediate, terminate_process_group,
    ChildProcessGroupGuard, DEFAULT_KILL_GRACE,
};
use crate::providers::modes::Mode;

mod acp;
mod agy_log;
mod circles;
mod claude_live;
mod codex_app;
mod codex_items;
pub mod kept;
mod limits;
pub(crate) mod live;
mod program;

pub use crate::native::NativeAgent;
pub(crate) use live::is_shortened;
pub use live::shortened;
pub use program::ProgramAgent;

pub use crate::providers::{ProviderId, UnknownProvider};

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
        #[serde(deserialize_with = "crate::providers::read_stored")]
        cli: ProviderId,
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
    /// What the CLI tells the user beside its answer, such as that it waits for the service. The
    /// engine stores it as a warning, so no stored event has this type.
    Notice {
        text: String,
        /// It can happen again, so each turn says it. Other notices come once in a chat.
        again: bool,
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
            Self::Notice { .. } => "notice",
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
        /// Set when a signal ended the program, which then has no exit code.
        signal: Option<i32>,
        stderr: String,
    },

    #[error("run cancelled by user")]
    Cancelled,

    #[error("rate limited: {message}")]
    RateLimited {
        retry_after: Option<Duration>,
        message: String,
    },

    /// The subscription is used up until a known time. Trying again before that is useless, and
    /// another backend can help.
    #[error("{message}")]
    UsageLimit { resets_at_ms: i64, message: String },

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

    /// The agent went in circles, and would do so again.
    #[error("{0}")]
    InCircles(String),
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
    fn kind(&self) -> ProviderId;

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

    /// Whether the next turn of `session_id` surely has every earlier message, or an event told
    /// that the CLI [`shortened`] them. `live`: somebody can answer questions during the run.
    fn keeps_context(&self, session_id: &str, live: bool) -> bool {
        let _ = (session_id, live);
        false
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
        if delegate_only {
            for tool in ["subagent", "task", "edit", "write", "patch"] {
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
    asks: &[&str],
    is_private: bool,
) -> String {
    let mut settings = serde_json::json!({"showThinkingSummaries": true});
    if is_private {
        // Hooks and plugins of the user would add text of their own.
        settings["disableAllHooks"] = true.into();
        settings["disableClaudeAiConnectors"] = true.into();
        settings["autoMemoryEnabled"] = false.into();
        settings["enableArtifact"] = false.into();
    }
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
    if !asks.is_empty() {
        let rules = permissions
            .entry("ask")
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Value::Array(rules) = rules {
            rules.extend(asks.iter().map(|tool| Value::from(*tool)));
        }
    }
    if !permissions.is_empty() {
        settings["permissions"] = permissions.into();
    }
    settings.to_string()
}

fn claude_disallowed_tools_arg(delegate_only: bool) -> Option<(&'static str, &'static str)> {
    delegate_only.then_some(("--disallowedTools", CLAUDE_DELEGATE_DISALLOWED_TOOLS))
}

/// The file `path` when it came with a message to this run, see [`attachment_folders`].
pub(crate) fn own_attachment(ctx: &crate::tools::ToolRunContext, path: &str) -> Option<PathBuf> {
    let all = std::fs::canonicalize(ctx.data_dir.join("attachments")).ok()?;
    let file = std::fs::canonicalize(path).ok()?;
    // Most files are not there, and then nothing has to be looked up.
    file.starts_with(all).then_some(())?;
    let mut folders = attachment_folders(ctx).into_iter();
    folders
        .any(|dir| std::fs::canonicalize(dir).is_ok_and(|dir| file.starts_with(dir)))
        .then_some(file)
}

/// The folders of pictures and long texts that this run may get in a message: its own, the one of a message sent
/// before the session existed, and those of the sessions it was started from.
pub(crate) fn attachment_folders(ctx: &crate::tools::ToolRunContext) -> Vec<PathBuf> {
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
    cli: ProviderId,
) -> Option<(
    Option<crate::session_tools::Registration>,
    crate::mcp::McpServerConfig,
)> {
    let ctx = crate::tools::current_run_context().filter(|c| {
        c.actor.delegate_only
            || (c.actor.bot_id.is_some() && c.approval_handler.is_some())
            || crate::browser::available(c)
    })?;
    let ctx = crate::providers::modes::with_choice(ctx, cli);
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
    let private = !crate::sandbox::global_sandbox().private.is_empty();
    (!private && crate::session_tools::dispatch_allowed(ctx)).then(|| {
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

/// Returns the default adapter implementation for the given [`ProviderId`].
pub fn adapter_for(kind: ProviderId) -> Box<dyn CliAdapter> {
    adapter_for_with_model(kind, None)
}

/// Returns an adapter implementation for `kind`, optionally overriding its target model.
pub fn adapter_for_with_model(kind: ProviderId, model: Option<&str>) -> Box<dyn CliAdapter> {
    adapter_for_with_timeouts(kind, model, &TimeoutsConfig::default())
}

/// Returns an adapter for `kind` with an optional model and configured reasoning effort.
pub fn adapter_for_with_model_effort(
    kind: ProviderId,
    model: Option<&str>,
    effort: Option<EffortLevel>,
) -> Box<dyn CliAdapter> {
    adapter_for_with_effort(kind, model, effort, &TimeoutsConfig::default())
}

/// Returns an adapter implementation for `kind`, overriding its model and timeout policy.
pub fn adapter_for_with_timeouts(
    kind: ProviderId,
    model: Option<&str>,
    timeouts: &TimeoutsConfig,
) -> Box<dyn CliAdapter> {
    adapter_for_with_effort(kind, model, None, timeouts)
}

/// Returns an adapter for `kind` with model, configured reasoning `effort` and timeouts.
///
/// The caller resolves live overrides (`/effort`, `--effort`), role and default config into the
/// one `effort`.
pub fn adapter_for_with_effort(
    kind: ProviderId,
    model: Option<&str>,
    effort: Option<EffortLevel>,
    timeouts: &TimeoutsConfig,
) -> Box<dyn CliAdapter> {
    if kind.provider().program().is_none() {
        return Box::new(NativeAgent::new(kind, model, timeouts).with_effort(effort));
    }
    let agent = ProgramAgent::new(kind).with_effort(effort).with_timeouts(
        Some(Duration::from_secs(timeouts.agent_wall_secs)),
        (timeouts.agent_idle_secs > 0).then(|| Duration::from_secs(timeouts.agent_idle_secs)),
    );
    Box::new(match model.map(str::trim).filter(|m| !m.is_empty()) {
        Some(model) => agent.with_model(model),
        None => agent,
    })
}

fn agent_command(binary: &str) -> Result<Command, AdapterError> {
    let program = crate::cli_shims::resolve_cli_binary(binary);
    if program == std::path::Path::new(binary) && crate::cli_shims::is_shimmed(binary) {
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
    cmd.envs(crate::workspace::git_fallback_env());
    Ok(cmd)
}

/// Makes `claude` start with nothing but its login and the masked copy it works in: no servers, also
/// not those of plugins and of the account, and no settings, skills, memory or instructions from
/// elsewhere.
///
/// <https://code.claude.com/docs/en/cli-reference> says that `--strict-mcp-config` leaves out the
/// servers of plugins, and the page of the Agent SDK that it does so with the connectors of the
/// account. Those have two switches of their own, so all three are set. Nothing there says that an
/// empty list of settings is allowed, so it is `local`, a file of the copy. What an administrator
/// has set for the computer (managed settings) stays.
fn leave_out_what_is_not_of_the_copy(cmd: &mut Command) {
    // Without tools that start other agents, reach other sessions or publish something. A new one
    // of Claude Code stays off until it is on this list.
    const TOOLS: &str = "Bash,Read,Edit,Write,Glob,Grep,NotebookEdit,TodoWrite,TaskCreate,TaskGet,TaskList,TaskUpdate,TaskStop,AskUserQuestion,EnterPlanMode,ExitPlanMode,WebFetch,WebSearch";
    cmd.arg("--strict-mcp-config")
        .args(["--setting-sources", "local"])
        .args(["--tools", TOOLS])
        .arg("--disable-slash-commands")
        .arg("--no-chrome")
        .env("ENABLE_CLAUDEAI_MCP_SERVERS", "false")
        .env("CLAUDE_CODE_DISABLE_CLAUDE_MDS", "1")
        .env("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1")
        .env("CLAUDE_CODE_DISABLE_CRON", "1")
        // It keeps copies of files where those of other projects lie, which is closed.
        .env("CLAUDE_CODE_DISABLE_FILE_CHECKPOINTING", "1");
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

/// Rules that make OpenCode ask about every tool, except those that only read or are Dingo's.
fn opencode_asks_first() -> Vec<Value> {
    const FREE: [&str; 10] = [
        "read",
        "glob",
        "grep",
        "list",
        "lsp",
        "skill",
        "question",
        "todowrite",
        "todoread",
        "dingo_session*",
    ];
    let rule = |action: &str, effect: &str| serde_json::json!({"action":action,"resource":"*","effect":effect});
    let free = FREE.iter().map(|action| rule(action, "allow"));
    std::iter::once(rule("*", "ask")).chain(free).collect()
}

fn session_to_resume(id: Option<&str>) -> Option<String> {
    id.map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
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
    for value in crate::sandbox::codex_profile(data_dir, working_dir, false, &BuildDirs::default())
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
                cli: ProviderId::CODEX,
                model: None,
                session_id: sid,
            });
        }
        "item.completed" => {
            codex_items::finished(&val["item"], &mut |ev| events.push(ev));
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
    let resets_at = limits::in_the_words_of_codex(&combined);
    if let Some(limit) = limits::used_up(resets_at, &combined) {
        return limit;
    }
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
        signal: None,
        stderr: stderr.trim().to_owned(),
    }
}

/// Classifies the end of a CLI, with the signal that ended it.
fn classify_cli_end(
    binary: &str,
    status: Option<std::process::ExitStatus>,
    stderr: &str,
    failed_event_msg: Option<&str>,
) -> AdapterError {
    let code = status.and_then(|status| status.code());
    let mut err = classify_cli_failure(binary, code, stderr, failed_event_msg);
    if let AdapterError::ProcessFailed { signal, .. } = &mut err {
        *signal = status.and_then(crate::process::signal_of);
    }
    err
}

/// Longest text that goes to a CLI as one argument. Windows holds 32,767 characters for the whole
/// command line, in which every quote and some backslashes count twice. Linux holds 128 KiB for
/// one argument.
const MAX_ARGUMENT_BYTES: usize = if cfg!(windows) { 12_000 } else { 120_000 };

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
            .is_some_and(|name| name.starts_with(INSTRUCTION_FILE_PREFIX));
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

/// Instructions or settings for a CLI that reads them from a file. Only the user can read it, and
/// it is deleted with the CLI.
struct InstructionFile(PathBuf);

impl InstructionFile {
    fn write(text: &str, ending: &str) -> std::io::Result<Self> {
        let name = format!("{INSTRUCTION_FILE_PREFIX}{}.{ending}", uuid::Uuid::new_v4());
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
        Limits {
            wall: wall_timeout,
            idle: idle_timeout,
        },
        Stream::Lines(&mut parse_line),
        on_event,
    )
    .map(drop)
}

enum Stream<'a> {
    Lines(&'a mut dyn FnMut(&str) -> Vec<AgentEvent>),
    Dialog(&'a mut dyn live::Dialog),
}

/// Runs a CLI to the end of its turn and returns what it wrote to stderr. `input` goes to its
/// stdin, which is then closed.
fn run_cli_stream(
    binary: &str,
    cmd: Command,
    input: Option<String>,
    limits: Limits,
    mut stream: Stream<'_>,
    on_event: &mut dyn FnMut(AgentEvent),
) -> Result<String, AdapterError> {
    let takes_input = input.is_some() || matches!(stream, Stream::Dialog(_));
    let mut process = start_cli(binary, cmd, matches!(stream, Stream::Lines(_)), takes_input)?;
    let stdin = process.guard.child_mut().and_then(|c| c.stdin.take());
    match (&mut stream, stdin, input) {
        (Stream::Dialog(turn), Some(stdin), _) => turn.open(live::Input::new(stdin))?,
        // On its own thread, since the CLI may write before it has read everything. A CLI that
        // ends without reading breaks the pipe, and says itself why it ended.
        (Stream::Lines(_), Some(mut stdin), Some(input)) => {
            thread::spawn(move || stdin.write_all(input.as_bytes()));
        }
        _ => {}
    }
    let end = follow_turn(binary, &mut process, &mut stream, limits, on_event)?;
    if end.completed {
        if let Stream::Dialog(turn) = stream {
            turn.close();
        }
        // Closing the input lets the CLI save its session before it ends.
        let deadline = Instant::now() + DEFAULT_KILL_GRACE;
        while process.guard.try_wait()?.is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        process.guard.terminate_and_wait();
        return Ok(process.stderr_text());
    }
    let status = process.guard.wait()?;
    let stderr = process.stderr_text();
    if matches!(stream, Stream::Dialog(_)) {
        return Err(ended_early(binary, Some(status), &stderr, end.failure));
    }
    if !status.success() {
        let failure = end.failure.as_deref();
        return Err(classify_cli_end(binary, Some(status), &stderr, failure));
    }
    Ok(stderr)
}

fn ended_early(
    binary: &str,
    status: Option<std::process::ExitStatus>,
    stderr: &str,
    failure: Option<String>,
) -> AdapterError {
    let said = format!("{binary} ended in the middle of its turn. {stderr}");
    classify_cli_end(binary, status, &said, failure.as_deref())
}

/// One turn of a CLI that stays open for the next message of the session. `cmd` starts it when it
/// does not run yet, or was started in a way that no longer fits.
#[allow(clippy::too_many_arguments)]
fn converse(
    (cli, binary): (ProviderId, &str),
    conversation: Option<&str>,
    cmd: Command,
    belongings: kept::Belongings,
    mut dialog: Box<dyn live::Dialog + Send>,
    ask: live::Ask,
    limits: Limits,
    on_event: &mut dyn FnMut(AgentEvent),
) -> Result<(), AdapterError> {
    // A Watchdog judges with fresh eyes, once, and leaves the agent of the session alone.
    let context = crate::tools::current_run_context()
        .filter(|ctx| ctx.approval_handler.is_some() && !ctx.actor.reviews);
    let scope = belongings.tools.as_ref().map(|tools| tools.0.clone());
    let who = (cli, ask.mode);
    let key = way_to_start(&cmd, scope.as_deref(), ask.mode);
    let before = context
        .as_ref()
        .and_then(|ctx| kept::take(&ctx.run_id, &key, conversation));
    let mut said = false;
    if let Some((mut process, mut dialog, had)) = before {
        if let (Some(old), Some(new)) = (&had.tools, &belongings.tools) {
            crate::session_tools::pass_on(new, old);
        }
        dialog.ask(ask.clone());
        let mut stream = Stream::Dialog(&mut *dialog);
        let mut hear = |event| {
            said = true;
            on_event(event);
        };
        let end = follow_turn(binary, &mut process, &mut stream, limits, &mut hear);
        match end {
            Ok(end) if end.completed => {
                if let Some(ctx) = &context {
                    kept::put(&ctx.run_id, &ctx.data_dir, key, who, (process, dialog, had));
                }
                return Ok(());
            }
            // It ended since the last message. A new one takes up the session.
            Ok(_) if !said => {}
            Ok(end) => {
                let status = process.status_at_the_end();
                process.guard.terminate_and_wait();
                let stderr = process.stderr_text();
                return Err(ended_early(binary, status, &stderr, end.failure));
            }
            Err(err) => return Err(err),
        }
    }
    dialog.ask(ask);
    let Some(ctx) = context else {
        let stream = Stream::Dialog(&mut *dialog);
        return run_cli_stream(binary, cmd, None, limits, stream, on_event).map(drop);
    };
    let mut process = start_cli(binary, cmd, false, true)?;
    let stdin = process.guard.child_mut().and_then(|c| c.stdin.take());
    let stdin = stdin.ok_or_else(|| std::io::Error::other("missing stdin"))?;
    dialog.open(live::Input::new(stdin))?;
    let mut stream = Stream::Dialog(&mut *dialog);
    let end = follow_turn(binary, &mut process, &mut stream, limits, on_event)?;
    if end.completed {
        kept::put(
            &ctx.run_id,
            &ctx.data_dir,
            key,
            who,
            (process, dialog, belongings),
        );
        return Ok(());
    }
    let status = process.guard.wait()?;
    let stderr = process.stderr_text();
    Err(ended_early(binary, Some(status), &stderr, end.failure))
}

/// How a CLI is started, without what an open conversation can change or already has.
fn way_to_start(cmd: &Command, scope: Option<&str>, mode: Mode) -> String {
    const LATER: [&str; 5] = [
        "--resume",
        "--model",
        "--permission-mode",
        "--append-system-prompt",
        "--append-system-prompt-file",
    ];
    // Some limits hold from the start of the program to its end.
    let limits = match mode {
        Mode::Plan => "reads",
        Mode::Ask => "asks",
        Mode::Edits | Mode::Auto => "works",
        Mode::Full => "full",
    };
    let mut words = vec![format!(
        "{:?} {:?} {limits} {:?}",
        cmd.get_program(),
        cmd.get_current_dir(),
        crate::sandbox::global_sandbox()
    )];
    let mut args = cmd.get_args();
    while let Some(arg) = args.next() {
        let arg = arg.to_string_lossy();
        if LATER.contains(&arg.as_ref()) {
            args.next();
        } else if arg == "--mcp-config" {
            // Each start has a file of its own. What counts is which servers are in it.
            let servers = args.next().map(std::fs::read_to_string);
            let servers = servers.and_then(Result::ok).unwrap_or_default();
            words.push(scope.map_or_else(|| servers.clone(), |scope| servers.replace(scope, "")));
        } else {
            words.push(scope.map_or_else(|| arg.to_string(), |scope| arg.replace(scope, "")));
        }
    }
    words.extend(cmd.get_envs().map(|(name, value)| {
        let value = value.unwrap_or_default().to_string_lossy().into_owned();
        let value = scope.map_or_else(|| value.clone(), |scope| value.replace(scope, ""));
        format!("{name:?}={value}")
    }));
    words.join("\n")
}

#[derive(Clone, Copy)]
struct Limits {
    wall: Option<Duration>,
    idle: Option<Duration>,
}

fn start_cli(
    binary: &str,
    mut cmd: Command,
    asks_nobody: bool,
    takes_input: bool,
) -> Result<kept::Process, AdapterError> {
    if crate::tools::is_run_cancelled() {
        return Err(AdapterError::Cancelled);
    }
    let workspace_root = cmd
        .get_current_dir()
        .map(std::path::Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    if let Some(ctx) = crate::tools::current_run_context() {
        BuildDirs::of(&ctx.project_root, &workspace_root).set_on(&mut cmd);
        // A dialog brings each question of the CLI to the user as it comes up.
        if asks_nobody || ctx.approval_handler.is_none() {
            approve_cli(&ctx, binary, &workspace_root)?;
        }
    }
    cmd = crate::sandbox::sandbox_external_cli_command(cmd, binary, &workspace_root)
        .map_err(AdapterError::ExecutionFailed)?;
    configure_process_group(&mut cmd);
    let stdin = if takes_input {
        Stdio::piped()
    } else {
        Stdio::null()
    };
    let failed = |source| AdapterError::SpawnFailed {
        binary: binary.to_owned(),
        source,
    };
    let child = crate::process::spawn_command(cmd, stdin, Stdio::piped(), Stdio::piped())
        .map_err(failed)?;
    // The guard ends the whole process group on any early return.
    let guard = ChildProcessGroupGuard::try_new(child).map_err(failed)?;
    kept::Process::watch(guard, workspace_root)
}

/// Puts what the user wrote to a working agent into the chat.
pub(crate) fn show_as_the_users(
    ctx: &crate::tools::ToolRunContext,
    message: &crate::inbox::InboxMessage,
) {
    let Ok(store) = crate::store::SqliteStore::open(&ctx.data_dir.join("state.db")) else {
        return;
    };
    if let Ok(seq) = store.next_event_seq(&ctx.run_id) {
        let written = Some(message.created_at_ms);
        let _ = store.append_written(&ctx.run_id, seq, &message.body, written);
    }
}

/// Gives the agent what the user wrote since it began. A CLI that cannot take it now gets it with
/// its next turn, which starts right after this one.
fn pass_on_what_the_user_adds(turn: &mut dyn live::Dialog) {
    let Some(ctx) = crate::tools::current_run_context() else {
        return;
    };
    for message in crate::inbox::take_from_user(&ctx.data_dir, &ctx.run_id) {
        if turn.add(&message.body) {
            show_as_the_users(&ctx, &message);
        } else {
            let _ = crate::inbox::enqueue_message_with_status(
                &ctx.data_dir,
                &ctx.run_id,
                &message.id.replace(crate::inbox::FROM_USER, LATER),
                crate::inbox::DeliveryLane::Steer,
                &message.body,
                true,
                message.created_at_ms,
            );
        }
    }
}

/// The prefix of a message that waits for the next turn, so that it is not tried again.
const LATER: &str = "later-steer-";

struct TurnEnd {
    completed: bool,
    /// What the CLI last said went wrong.
    failure: Option<String>,
}

/// Follows a CLI until its turn or the CLI itself ends, within the limits of the run.
fn follow_turn(
    binary: &str,
    process: &mut kept::Process,
    stream: &mut Stream<'_>,
    limits: Limits,
    on_event: &mut dyn FnMut(AgentEvent),
) -> Result<TurnEnd, AdapterError> {
    let pid = process.pid;
    let last_activity_ms = Arc::clone(&process.active_ms);
    last_activity_ms.store(awake_ms(), Ordering::Relaxed);
    let done = Arc::new(AtomicBool::new(false));
    let done_guard = DoneFlagGuard {
        done: Arc::clone(&done),
    };
    let stop_reason: Arc<Mutex<Option<WatchdogStop>>> = Arc::new(Mutex::new(None));
    let pending_tools = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let awaiting_approval = Arc::new(AtomicBool::new(false));
    let watchdog = {
        let context = crate::tools::current_run_context();
        let cancel_flag = context.as_ref().and_then(|ctx| ctx.cancel_flag.clone());
        let run_id = context.map(|ctx| ctx.run_id);
        let pending_tools = Arc::clone(&pending_tools);
        let awaiting_approval = Arc::clone(&awaiting_approval);
        let stop_reason = Arc::clone(&stop_reason);
        let mut last_check = Instant::now();
        let mut active_time = Duration::ZERO;
        thread::spawn(move || {
            let stop = |why: WatchdogStop| {
                *stop_reason.lock().unwrap_or_else(|p| p.into_inner()) = Some(why);
                terminate_process_group(pid, DEFAULT_KILL_GRACE);
            };
            while !done.load(Ordering::Acquire) {
                let cancelled = cancel_flag.as_ref();
                if cancelled.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                    return stop(WatchdogStop::Cancelled);
                }
                let now = Instant::now();
                let elapsed = now.duration_since(last_check);
                last_check = now;
                if awaiting_approval.load(Ordering::Acquire)
                    || run_id
                        .as_deref()
                        .is_some_and(crate::permissions::WaitingForUser::is_waiting)
                {
                    last_activity_ms.store(awake_ms(), Ordering::Relaxed);
                    thread::sleep(Duration::from_millis(50));
                    continue;
                }
                active_time += elapsed;
                if let Some(wall) = limits.wall.filter(|wall| active_time >= *wall) {
                    return stop(WatchdogStop::WallTimeout(wall.as_secs().max(1)));
                }
                // Long tools still count against the wall deadline, but silence while
                // waiting for a tool result does not indicate a stalled model.
                if pending_tools.load(Ordering::Relaxed) > 0 {
                    last_activity_ms.store(awake_ms(), Ordering::Relaxed);
                }
                if let Some(idle) = limits.idle {
                    let last = last_activity_ms.load(Ordering::Relaxed);
                    let silent_ms = awake_ms().saturating_sub(last);
                    if Duration::from_millis(silent_ms) >= idle {
                        return stop(WatchdogStop::IdleTimeout(idle.as_secs().max(1)));
                    }
                }
                thread::sleep(Duration::from_millis(50));
            }
        })
    };

    let mut end = TurnEnd {
        completed: false,
        failure: None,
    };
    let mut read_err = None;
    let mut circles = circles::Circles::default();
    let mut in_circles = None;
    let mut waiting_lines = match stream {
        Stream::Dialog(turn) => turn.waiting_lines(),
        Stream::Lines(_) => Vec::new(),
    }
    .into_iter();
    loop {
        let silence = match stream {
            Stream::Dialog(turn) => turn.ends_with_silence(),
            Stream::Lines(_) => None,
        };
        let next = match (waiting_lines.next(), silence) {
            (Some(line), _) => Some(Ok(line)),
            (None, None) => match process.lines.recv_timeout(Duration::from_millis(300)) {
                Ok(line) => Some(line),
                Err(RecvTimeoutError::Timeout) => {
                    if let Stream::Dialog(turn) = stream {
                        pass_on_what_the_user_adds(&mut **turn);
                        turn.quiet(on_event);
                    }
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => None,
            },
            (None, Some(silence)) => match process.lines.recv_timeout(silence) {
                Ok(line) => Some(line),
                Err(RecvTimeoutError::Timeout) if pending_tools.load(Ordering::Relaxed) > 0 => {
                    continue
                }
                Err(RecvTimeoutError::Timeout) => {
                    end.completed = true;
                    on_event(AgentEvent::Completed { summary: None });
                    break;
                }
                Err(RecvTimeoutError::Disconnected) => None,
            },
        };
        let line = match next {
            Some(Ok(line)) => line,
            Some(Err(err)) => {
                read_err = Some(err);
                break;
            }
            None => break,
        };
        let mut brake = None;
        let mut pass_on = |event: AgentEvent| {
            brake = circles.see(&event).or(brake.take());
            match &event {
                AgentEvent::ToolCall { .. } => {
                    pending_tools.fetch_add(1, Ordering::Relaxed);
                }
                AgentEvent::ToolResult { .. } => {
                    // Only this reader updates the counter.
                    let count = pending_tools.load(Ordering::Relaxed);
                    pending_tools.store(count.saturating_sub(1), Ordering::Relaxed);
                }
                AgentEvent::Failed { message } => end.failure = Some(message.clone()),
                _ => {}
            }
            if matches!(event, AgentEvent::ToolCall { .. }) {
                process.first_call.get_or_insert_with(Instant::now);
            }
            on_event(event);
        };
        match stream {
            Stream::Lines(parse_line) => parse_line(&line).into_iter().for_each(&mut pass_on),
            Stream::Dialog(turn) => {
                if turn.receive(&line, &awaiting_approval, &mut pass_on)? {
                    end.completed = true;
                    break;
                }
            }
        }
        match brake {
            None => {}
            Some(circles::Brake::Warn(text)) => {
                if let Stream::Dialog(turn) = stream {
                    if turn.add(&text) {
                        on_event(AgentEvent::Notice { text, again: true });
                    }
                }
            }
            Some(circles::Brake::Stop(why)) => {
                in_circles = Some(why);
                break;
            }
        }
    }
    drop(done_guard);
    let _ = watchdog.join();
    let stop = stop_reason.lock().ok().and_then(|mut stop| stop.take());
    if let Some(stop) = stop {
        kill_process_group_immediate(pid);
        process.guard.terminate_and_wait();
        let timed_out = |kind: &str, timeout_secs| AdapterError::TimedOut {
            kind: format!("{binary} {kind} timeout"),
            timeout_secs,
        };
        return Err(match stop {
            WatchdogStop::Cancelled => AdapterError::Cancelled,
            WatchdogStop::WallTimeout(secs) => timed_out("wall", secs),
            WatchdogStop::IdleTimeout(secs) => timed_out("idle", secs),
        });
    }
    if crate::tools::is_run_cancelled() {
        return Err(AdapterError::Cancelled);
    }
    if let Some(why) = in_circles {
        kill_process_group_immediate(pid);
        process.guard.terminate_and_wait();
        return Err(AdapterError::InCircles(why));
    }
    match read_err {
        Some(err) => Err(AdapterError::Io(err)),
        None => Ok(end),
    }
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
    /// Set while Claude refuses requests until a time it knows.
    pub(crate) limit_resets_at: Option<i64>,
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
            "rate_limit_event" => {
                self.limit_resets_at = limits::of_claude(&val["rate_limit_info"]);
                Vec::new()
            }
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
                    cli: ProviderId::CLAUDE,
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
                    cli: super::ProviderId::CLAUDE,
                    model: Some("opus".into()),
                    session_id: Some("s1".into()),
                },
            ),
            (
                r#"{"type":"started","cli":"claude","model":null,"session_id":null}"#,
                E::Started {
                    cli: super::ProviderId::CLAUDE,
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
        adapter_kind: ProviderId,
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
            ProviderId::CLAUDE => ProgramAgent::with_binary(ProviderId::CLAUDE, bin.clone())
                .with_effort(effort)
                .run(&req, &mut |_| {}),
            ProviderId::AGY => ProgramAgent::with_binary(ProviderId::AGY, bin.clone())
                .with_effort(effort)
                .run(&req, &mut |_| {}),
            ProviderId::OPENCODE => {
                let mut adapter = ProgramAgent::with_binary(ProviderId::OPENCODE, bin.clone())
                    .with_model(opencode_model.to_owned())
                    .with_effort(effort);
                if let Some(home) = opencode_home {
                    adapter = adapter.with_home(home.to_path_buf());
                }
                adapter.run(&req, &mut |_| {})
            }
            ProviderId::CODEX => {
                let mut adapter = ProgramAgent::with_binary(ProviderId::CODEX, bin.clone())
                    .with_model("gpt-6.3-astra");
                adapter = adapter.with_effort(effort);
                adapter.run_with_session(&req, Some("session-id"), &mut |_| {})
            }
            other => panic!("unsupported {other}"),
        };
        let args = std::fs::read_to_string(&out).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);
        args
    }

    #[cfg(unix)]
    fn recorded_args(adapter_kind: ProviderId, effort: Option<EffortLevel>) -> String {
        recorded_args_with_opencode(adapter_kind, effort, "opencode/test-model", None)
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
        let args = recorded_args(ProviderId::CODEX, Some(EffortLevel::High));
        assert!(
            args.contains(
                "-c\nmodel_reasoning_effort=\"high\"\n--model\ngpt-6.3-astra\nresume\nsession-id"
            ),
            "{args}"
        );
        assert!(!recorded_args(ProviderId::CODEX, None).contains("model_reasoning_effort"));
    }

    #[test]
    fn opencode_medium_effort_falls_back_to_supported_variant_for_deepseek() {
        let home =
            std::env::temp_dir().join(format!("dingo-opencode-home-{}", uuid::Uuid::new_v4()));
        write_opencode_models_cache(&home);
        let adapter = ProgramAgent::new(ProviderId::OPENCODE)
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
        let adapter = ProgramAgent::new(ProviderId::OPENCODE)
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
        let adapter = ProgramAgent::new(ProviderId::OPENCODE)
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
        assert_eq!(
            fresh["permission"],
            serde_json::json!({}),
            "its own subagents work"
        );

        let merged: Value = serde_json::from_str(&opencode_permission_config(
            Some(r#"{"theme":"dark","permission":{"bash":"allow"}}"#),
            false,
        ))
        .expect("parse merged");
        assert_eq!(merged["theme"], "dark");
        assert_eq!(merged["permission"], serde_json::json!({"bash": "allow"}));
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
        assert_eq!(cfg["permission"], serde_json::json!({"bash": "allow"}));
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
    fn claude_gets_the_configured_effort_flag() {
        let with = recorded_args(ProviderId::CLAUDE, Some(EffortLevel::XHigh));
        assert!(with.contains("--effort\nxhigh\n"), "{with}");
        let without = recorded_args(ProviderId::CLAUDE, None);
        assert!(!without.contains("--effort"), "{without}");
    }
    use super::*;

    #[test]
    fn new_provider_kinds_parse_and_codex_jsonl_parses() {
        for (name, expected) in [
            ("openai", ProviderId::OPENAI),
            ("openrouter", ProviderId::OPENROUTER),
            ("deepseek", ProviderId::DEEPSEEK),
            ("ollama", ProviderId::OLLAMA),
            ("anthropic", ProviderId::ANTHROPIC),
            ("claude-api", ProviderId::ANTHROPIC),
            ("refuseless", ProviderId::REFUSELESS),
            ("refuse-less", ProviderId::REFUSELESS),
            ("codex", ProviderId::CODEX),
        ] {
            assert_eq!(name.parse::<ProviderId>(), Ok(expected));
        }

        let started = parse_codex_line(r#"{"type":"thread.started","thread_id":"th_123"}"#);
        assert!(matches!(
            started.first(),
            Some(AgentEvent::Started { cli: ProviderId::CODEX, session_id: Some(s), .. }) if s == "th_123"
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
                cli: ProviderId::CLAUDE,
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
        assert_eq!(ProviderId::CLAUDE.to_string(), "claude");
        assert_eq!(ProviderId::OPENCODE.to_string(), "opencode");
        assert_eq!("claude".parse::<ProviderId>(), Ok(ProviderId::CLAUDE));
        assert_eq!("opencode".parse::<ProviderId>(), Ok(ProviderId::OPENCODE));
        assert_eq!("gemini".parse::<ProviderId>(), Ok(ProviderId::ANTIGRAVITY));
        assert!("unknown".parse::<ProviderId>().is_err());
    }

    #[test]
    fn parses_claude_stream_json_events() {
        assert_eq!(
            parse_claude_line(r#"{"type":"system","subtype":"init","model":"claude-opus-5-5"}"#),
            vec![AgentEvent::Started {
                cli: ProviderId::CLAUDE,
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
            r#"printf '\377\376bad-utf8\n{"type":"assistant","message":{"content":[{"type":"text","text":"alive"}]}}\n'"#,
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
            parse_claude_line,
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
            parse_claude_line,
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
            r#"printf '{"type":"assistant","message":{"content":[{"type":"text","text":"hi"}]}}\n'; sleep 30"#,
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
            parse_claude_line,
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

    /// Reads the lines of Claude and keeps what it is told.
    #[cfg(unix)]
    #[derive(Default)]
    struct Listens {
        parser: ClaudeStreamParser,
        heard: Vec<String>,
    }

    #[cfg(unix)]
    impl live::Dialog for Listens {
        fn open(&mut self, _: live::Input) -> Result<(), AdapterError> {
            Ok(())
        }
        fn ask(&mut self, _: live::Ask) {}
        fn add(&mut self, text: &str) -> bool {
            self.heard.push(text.to_owned());
            true
        }
        fn session(&self) -> Option<&str> {
            None
        }
        fn close(&mut self) {}
        fn receive(
            &mut self,
            line: &str,
            _: &AtomicBool,
            emit: &mut dyn FnMut(AgentEvent),
        ) -> Result<bool, AdapterError> {
            self.parser.parse_line(line).into_iter().for_each(emit);
            Ok(line.contains(r#""type":"result""#))
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_agent_in_circles_is_warned_and_then_stopped() {
        let turn = |times: usize| {
            let step = concat!(
                r#"{"type":"assistant","message":{"id":"m","content":[{"type":"tool_use","id":"t","name":"Bash","input":{"command":"cargo test"}}]}}"#,
                "\n",
                r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t","is_error":true,"content":"no such crate"}]}}"#,
                "\n"
            );
            let end = r#"{"type":"result","subtype":"success","result":"done"}"#;
            let mut cmd = Command::new("sh");
            cmd.args(["-c", "printf '%s\n' \"$1\"; sleep 30", "sh"])
                .arg(format!("{}{end}", step.repeat(times)))
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let limits = Limits {
                wall: Some(Duration::from_secs(20)),
                idle: None,
            };
            let mut listens = Listens::default();
            let mut events = Vec::new();
            let stream = Stream::Dialog(&mut listens);
            let ended = run_cli_stream("sh", cmd, None, limits, stream, &mut |e| events.push(e));
            let notices = events
                .iter()
                .filter(|event| matches!(event, AgentEvent::Notice { .. }))
                .count();
            assert_eq!(
                notices,
                listens.heard.len(),
                "the user sees the warning too"
            );
            (ended.map(drop), listens.heard)
        };
        let (ended, heard) = turn(1);
        assert!(ended.is_ok() && heard.is_empty(), "{ended:?} {heard:?}");
        let (ended, heard) = turn(3);
        assert!(ended.is_ok(), "it found the way out: {ended:?}");
        assert_eq!(heard.len(), 1, "{heard:?}");

        let started = Instant::now();
        let (ended, heard) = turn(9);
        assert_eq!(heard.len(), 1, "{heard:?}");
        assert!(heard[0].contains("cargo test"), "{heard:?}");
        let err = ended.expect_err("stopped");
        assert!(matches!(err, AdapterError::InCircles(_)), "{err:?}");
        assert!(!err.is_retryable());
        assert!(err.to_string().contains("4 times in a row"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn adapter_for_with_model_does_not_mutate_process_env() {
        let before_claude = std::env::var("DINGO_CLAUDE_MODEL").ok();
        let before_ag = std::env::var("DINGO_ANTIGRAVITY_MODEL").ok();
        let _c = adapter_for_with_model(ProviderId::CLAUDE_OAUTH, Some("claude-opus-4-6"));
        let _a = adapter_for_with_model(ProviderId::ANTIGRAVITY, Some("gemini-4-neon-high"));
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
    fn codex_reasoning_becomes_thinking_events() {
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
    fn claude_is_asked_for_readable_thinking() {
        let claude = recorded_args(ProviderId::CLAUDE, None);
        let lines: Vec<&str> = claude.lines().collect();
        let at = lines.iter().position(|l| *l == "--settings").expect("flag");
        let settings: Value = serde_json::from_str(lines[at + 1]).unwrap();
        assert_eq!(settings["showThinkingSummaries"], true);
    }

    /// What a stub CLI got for `request`: its arguments, its stdin, and the instruction file.
    #[cfg(unix)]
    fn received(kind: ProviderId, request: &AdapterRequest) -> (Vec<String>, String, String) {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("dingo-received-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("fake-cli");
        // It answers before it reads, as a CLI that logs its start does.
        let script =
            "#!/bin/sh\ncd \"$(dirname \"$0\")\"\nhead -c 200000 /dev/zero | tr '\\0' '\\n'\n\
             printf '%s\\n' \"$@\" > args\n: > file\n\
             case \"$*\" in\n\
             *stream-json*) STUB_LOG=stdin; converse claude ;;\n\
             acp*) STUB_LOG=stdin; converse acp ;;\n\
             *) cat > stdin ;;\nesac\n\
             while [ $# -gt 0 ]; do\n\
             [ \"$1\" = --append-system-prompt-file ] && cat \"$2\" > file\n\
             [ \"$1\" = --mcp-config ] && { echo; cat \"$2\"; echo; ls -l \"$2\"; } > servers\n\
             shift\ndone\ncat servers >> args 2>/dev/null\n:\n";
        let script = script.replacen(
            "#!/bin/sh\n",
            concat!("#!/bin/sh\n", include_str!("../tests/common/live_cli.sh")),
            1,
        );
        std::fs::write(&bin, script).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let request = AdapterRequest {
            working_dir: dir.clone(),
            ..request.clone()
        };
        let limit = Some(Duration::from_secs(20));
        let ran = match kind {
            ProviderId::CLAUDE => ProgramAgent::with_binary(ProviderId::CLAUDE, bin)
                .with_timeouts(limit, None)
                .run(&request, &mut |_| {}),
            ProviderId::OPENCODE => ProgramAgent::with_binary(ProviderId::OPENCODE, bin)
                .with_timeouts(limit, None)
                .run(&request, &mut |_| {}),
            ProviderId::CODEX => ProgramAgent::with_binary(ProviderId::CODEX, bin)
                .with_timeouts(limit, None)
                .run(&request, &mut |_| {}),
            ProviderId::AGY => ProgramAgent::with_binary(ProviderId::AGY, bin)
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
        let (_, stdin, _) = received(ProviderId::CODEX, &request);
        assert!(stdin == request.prompt, "codex got {} bytes", stdin.len());
        let as_json = serde_json::to_string(&request.prompt).unwrap();
        for kind in [ProviderId::CLAUDE, ProviderId::OPENCODE, ProviderId::AGY] {
            let (args, stdin, _) = received(kind, &request);
            assert!(stdin.contains(&as_json), "{kind} got {} bytes", stdin.len());
            assert!(!args.iter().any(|arg| arg.contains("first line")), "{kind}");
        }
    }

    /// Every program of the user can list the arguments, and the servers can hold keys.
    #[cfg(unix)]
    #[test]
    fn the_servers_reach_claude_in_a_private_file_that_is_deleted() {
        let request = AdapterRequest {
            prompt: "hi".to_owned(),
            working_dir: PathBuf::new(),
            role_instructions: None,
        };
        let (lines, _, _) = received(ProviderId::CLAUDE, &request);
        let end = lines.iter().rposition(|line| line.is_empty()).unwrap();
        let (args, file) = lines.split_at(end);
        assert!(!args.iter().any(|a| a.contains("mcpServers")), "{args:?}");
        let servers: Value = serde_json::from_str(&file[1]).expect("servers as JSON");
        assert!(servers["mcpServers"].is_object());
        let listing = file.last().unwrap();
        assert!(listing.starts_with("-rw-------"), "{listing}");
        let at = args.iter().position(|a| a == "--mcp-config").unwrap();
        assert!(!std::path::Path::new(&args[at + 1]).exists());
    }

    #[test]
    fn a_cli_is_started_again_only_when_its_servers_change() {
        let way = |servers: &str| {
            let file = InstructionFile::write(servers, "json").unwrap();
            let mut cmd = Command::new("claude");
            cmd.arg("--mcp-config").arg(&file.0).arg("--verbose");
            way_to_start(&cmd, Some("turn-1"), Mode::Ask)
        };
        assert_eq!(way("{\"a\":\"turn-1\"}"), way("{\"a\":\"turn-1\"}"));
        assert_ne!(way("{\"a\":1}"), way("{\"a\":2}"));
        assert!(way("{\"a\":1}").contains("--verbose"));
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
        let (args, _, file) = received(ProviderId::CLAUDE, &request(long.clone()));
        assert!(file == long.trim(), "got {} bytes", file.len());
        let at = args.iter().position(|a| a == "--append-system-prompt-file");
        let path = &args[at.expect("file argument") + 1];
        assert!(!std::path::Path::new(path).exists(), "{path} is left over");

        let (args, _, file) = received(ProviderId::CLAUDE, &request("Be brief.".to_owned()));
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
        let (args, stdin, _) = received(
            ProviderId::CODEX,
            &request("Say \"yes\".\nBe brief.".into()),
        );
        let setting = args
            .iter()
            .find_map(|arg| arg.strip_prefix("developer_instructions="))
            .expect("instructions setting");
        let parsed: toml::Table = format!("text={setting}").parse().unwrap();
        assert_eq!(parsed["text"].as_str(), Some("Say \"yes\".\nBe brief."));
        assert_eq!(stdin, "hi");

        // Longer than an argument may be.
        let long = "Follow the rules.\n".repeat(20_000);
        let (args, stdin, _) = received(ProviderId::CODEX, &request(long.clone()));
        assert!(!args.iter().any(|arg| arg.contains("Follow the rules")));
        assert!(stdin == format!("{}\n\nhi", long.trim()));
    }

    #[cfg(unix)]
    #[test]
    fn thinking_counts_as_activity_for_the_idle_timeout() {
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(r#"for i in 1 2 3 4 5; do echo '{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"still on it"}]}}'; sleep 0.3; done"#)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut thoughts = 0;
        run_streaming_command_with_timeouts(
            "sh",
            cmd,
            "",
            None,
            Some(Duration::from_millis(900)),
            parse_claude_line,
            &mut |event| thoughts += usize::from(event == thinking("still on it")),
        )
        .expect("a model that keeps thinking is not idle");
        assert_eq!(thoughts, 5);
    }
}
