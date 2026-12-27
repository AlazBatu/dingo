//! MCP (Model Context Protocol) server discovery, repo trust gating, per-tool schemas,
//! and JSON-RPC 2.0 client supporting stdio and HTTP/SSE transports.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::fs;
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use thiserror::Error;

use crate::build_dirs::BuildDirs;
use crate::config::resolve_data_dir;
use crate::process::{
    configure_process_group, kill_process_group_immediate, spawn_command, ChildProcessGroupGuard,
};
use crate::tools::ToolOutput;
use crate::trust::{
    approval_hint, approve_trust, check_trust, setting_name, TrustDecision, TrustEntry, TrustKind,
};

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";
const MAX_TOOL_TEXT_BYTES: usize = 32 * 1024;
const POLL_SLICE: Duration = Duration::from_millis(100);
const STDIO_KILL_GRACE: Duration = Duration::from_millis(200);

/// Default per-request timeout in seconds for MCP JSON-RPC calls.
pub const DEFAULT_MCP_TIMEOUT_SECS: u64 = 30;

static TMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Transport protocol used by an MCP server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpTransportKind {
    Stdio,
    Http,
    Sse,
}

impl McpTransportKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stdio => "stdio",
            Self::Http => "http",
            Self::Sse => "sse",
        }
    }
}

/// Configuration for one MCP server entry in `mcp.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct McpServerConfig {
    pub command: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub disabled: bool,
    #[serde(default, alias = "type", skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    #[serde(skip)]
    pub from_repo: bool,
    #[serde(skip)]
    pub repo_root: Option<PathBuf>,
    #[serde(skip)]
    pub server_name: Option<String>,
}

impl McpServerConfig {
    /// Resolves the effective transport kind for this server configuration.
    pub fn resolved_transport(&self) -> Result<McpTransportKind, McpError> {
        if let Some(raw) = self
            .transport
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            match raw.to_ascii_lowercase().as_str() {
                "stdio" => Ok(McpTransportKind::Stdio),
                "http" | "streamable-http" | "streamable_http" | "streamablehttp" => {
                    Ok(McpTransportKind::Http)
                }
                "sse" => Ok(McpTransportKind::Sse),
                other => Err(McpError::Protocol(format!(
                    "unsupported MCP transport '{other}'"
                ))),
            }
        } else if self
            .url
            .as_deref()
            .map(str::trim)
            .is_some_and(|u| !u.is_empty())
            && self.command.trim().is_empty()
        {
            Ok(McpTransportKind::Http)
        } else {
            Ok(McpTransportKind::Stdio)
        }
    }

    /// Returns the per-request timeout derived from `timeout_secs` (defaulting to 30s).
    pub fn request_timeout(&self) -> Duration {
        let secs = self.timeout_secs.unwrap_or(DEFAULT_MCP_TIMEOUT_SECS).max(1);
        Duration::from_secs(secs)
    }

    /// Whether this entry starts a server: it is switched on and names an endpoint.
    fn is_usable(&self) -> bool {
        !self.disabled && self.has_valid_endpoint()
    }

    fn has_valid_endpoint(&self) -> bool {
        match self.resolved_transport() {
            Ok(McpTransportKind::Stdio) => !self.command.trim().is_empty(),
            Ok(McpTransportKind::Http | McpTransportKind::Sse) => self
                .url
                .as_deref()
                .map(str::trim)
                .is_some_and(|u| !u.is_empty()),
            Err(_) => false,
        }
    }
}

/// Top-level `mcp.json` schema (`{ "mcpServers": { ... } }`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct McpConfigFile {
    #[serde(rename = "mcpServers")]
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
}

/// Metadata describing one tool exposed by an MCP server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpToolDef {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default, alias = "inputSchema")]
    pub input_schema: Value,
    /// MCP tool annotations (`readOnlyHint`, `destructiveHint`, ...), when the server sends them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<Value>,
}

impl McpToolDef {
    /// `true` only when the server explicitly marks the tool `readOnlyHint: true`.
    pub fn is_read_only(&self) -> bool {
        self.annotations
            .as_ref()
            .and_then(|a| a.get("readOnlyHint"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }
}

/// Individual MCP tool definition ready for direct schema registration with an LLM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpandedMcpTool {
    pub qualified_name: String,
    pub server: String,
    pub tool_name: String,
    pub description: String,
    pub input_schema: Value,
}

/// Options controlling [`McpClient::connect_with_options`].
#[derive(Debug, Clone, Default)]
pub struct McpConnectOptions {
    pub timeout: Option<Duration>,
    pub cancel: Option<Arc<AtomicBool>>,
    pub data_dir: Option<PathBuf>,
    pub project_root: Option<PathBuf>,
    pub server_name: Option<String>,
    pub allow_untrusted_repo: bool,
}

/// Errors returned while connecting to or invoking an MCP server.
#[derive(Debug, Error)]
pub enum McpError {
    #[error("I/O error communicating with MCP server: {0}")]
    Io(#[from] std::io::Error),

    #[error("invalid JSON from MCP server: {0}")]
    Json(#[from] serde_json::Error),

    #[error("MCP server '{0}' is not configured")]
    ServerNotFound(String),

    #[error("MCP protocol error: {0}")]
    Protocol(String),

    #[error("MCP RPC error {code}: {message}")]
    RpcError { code: i64, message: String },

    #[error("MCP request '{method}' timed out after {:.2}s", timeout.as_secs_f64())]
    Timeout { method: String, timeout: Duration },

    #[error("MCP request '{method}' was cancelled")]
    Cancelled { method: String },

    #[error("MCP server {server:?} is defined by the repository and is not trusted; {hint}")]
    UntrustedServer { server: String, hint: String },

    #[error("HTTP error communicating with MCP server: {0}")]
    Http(String),
}

impl McpError {
    /// The error as a tool result. An agent must not approve a server itself, so for an
    /// untrusted one this leaves out how; the run's transcript and `dingo doctor` tell the user.
    pub fn into_tool_message(self) -> String {
        match &self {
            Self::UntrustedServer { server, .. } => format!(
                "MCP server {server:?} is defined by the repository and is not approved. Only the user can approve it; tell them if you need it."
            ),
            _ => self.to_string(),
        }
    }
}

/// Discovers enabled MCP servers for `project_root` using `$HOME/.claude.json`,
/// `$HOME/.dingo/mcp.json`, `<project>/.mcp.json`, and `<project>/.dingo/mcp.json`
/// (later overrides earlier).
pub fn discover_mcp_servers(project_root: &Path) -> BTreeMap<String, McpServerConfig> {
    let home = crate::config::user_home_dir();
    discover_mcp_servers_with(home.as_deref(), project_root)
}

/// Discovers MCP servers with an explicit optional `home_dir` override for deterministic testing.
pub fn discover_mcp_servers_with(
    home_dir: Option<&Path>,
    project_root: &Path,
) -> BTreeMap<String, McpServerConfig> {
    let mut merged = user_servers(home_dir).servers;
    // Without the approvals at hand, a repo entry that starts nothing must not hide the
    // user's server of the same name.
    let repo = repo_servers(home_dir, project_root).servers;
    merged.extend(repo.into_iter().filter(|(_, cfg)| cfg.is_usable()));
    merged.retain(|_, cfg| cfg.is_usable());
    merged
}

/// A file that lists MCP servers but cannot be read or parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokenMcpFile {
    /// The file as messages name it, such as `~/.dingo/mcp.json`.
    pub file: &'static str,
    pub reason: String,
}

/// Every server entry in some config files, disabled ones included, and the files that
/// cannot be used.
#[derive(Default)]
struct ServerFiles {
    servers: BTreeMap<String, McpServerConfig>,
    broken: Vec<BrokenMcpFile>,
}

/// The user's own config files.
fn user_servers(home_dir: Option<&Path>) -> ServerFiles {
    let Some(home) = home_dir else {
        return ServerFiles::default();
    };
    let files = [
        ("~/.claude.json", home.join(".claude.json")),
        ("~/.dingo/mcp.json", home.join(".dingo/mcp.json")),
    ];
    read_server_files(&files, None)
}

/// The repository's config files. A session in the home directory finds the user's own
/// `.dingo/mcp.json` there, which is not the repository's.
fn repo_servers(home_dir: Option<&Path>, project_root: &Path) -> ServerFiles {
    let mut files = vec![(".mcp.json", project_root.join(".mcp.json"))];
    let own = project_root.join(".dingo/mcp.json");
    if !home_dir.is_some_and(|home| crate::config::same_file(&home.join(".dingo/mcp.json"), &own)) {
        files.push((".dingo/mcp.json", own));
    }
    read_server_files(&files, Some(project_root))
}

/// Reads `files` in order; a later entry replaces an earlier one of the same name.
fn read_server_files(files: &[(&'static str, PathBuf)], repo_root: Option<&Path>) -> ServerFiles {
    let mut found = ServerFiles::default();
    for (file, path) in files {
        let parsed = crate::config::read_user_file(path).and_then(|raw| match raw {
            Some(raw) if !raw.trim_ascii().is_empty() => {
                serde_json::from_slice::<McpConfigFile>(&raw)
                    .map_err(|err| crate::parse_error::json(&err))
            }
            _ => Ok(McpConfigFile::default()),
        });
        let parsed = match parsed {
            Ok(parsed) => parsed,
            Err(reason) => {
                found.broken.push(BrokenMcpFile { file, reason });
                continue;
            }
        };
        for (name, mut cfg) in parsed.mcp_servers {
            cfg.from_repo = repo_root.is_some();
            cfg.repo_root = repo_root.map(Path::to_path_buf);
            cfg.server_name = Some(name.clone());
            found.servers.insert(name, cfg);
        }
    }
    found
}

// ---------------------------------------------------------------------------
// Project `.mcp.json` and global `~/.dingo/mcp.json` management helpers
// ---------------------------------------------------------------------------

fn validate_project_server_name(name: &str) -> Result<String, McpError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(McpError::Protocol(
            "MCP server name cannot be empty".to_owned(),
        ));
    }
    if trimmed.len() > 128 {
        return Err(McpError::Protocol(
            "MCP server name is too long (max 128 bytes)".to_owned(),
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(McpError::Protocol(
            "MCP server name contains control characters".to_owned(),
        ));
    }
    Ok(trimmed.to_owned())
}

fn project_mcp_config_path(project_root: &Path) -> PathBuf {
    project_root.join(".mcp.json")
}

fn global_mcp_config_path() -> Result<PathBuf, McpError> {
    let home = crate::config::user_home_dir().ok_or_else(|| {
        McpError::Io(io::Error::new(
            io::ErrorKind::NotFound,
            "user home directory is not set; cannot resolve ~/.dingo/mcp.json",
        ))
    })?;
    if home.as_os_str().is_empty() {
        return Err(McpError::Io(io::Error::new(
            io::ErrorKind::NotFound,
            "user home directory is empty; cannot resolve ~/.dingo/mcp.json",
        )));
    }
    Ok(home.join(".dingo").join("mcp.json"))
}

fn load_config_file(path: &Path) -> Result<McpConfigFile, McpError> {
    match crate::sandbox::read_text(path) {
        Ok(raw) => {
            if raw.trim().is_empty() {
                return Ok(McpConfigFile::default());
            }
            Ok(serde_json::from_str(&raw)?)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(McpConfigFile::default()),
        Err(err) => Err(McpError::Io(err)),
    }
}

fn write_config_file(path: &Path, file: &McpConfigFile, private: bool) -> Result<(), McpError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let content = serde_json::to_string_pretty(file)?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = TMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "mcp.json".to_owned());
    let tmp_path = path.with_file_name(format!(
        ".{tmp_name}.tmp.{}.{nanos}.{seq}",
        std::process::id()
    ));

    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    if private {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
    }
    {
        let mut handle = opts.open(&tmp_path)?;
        handle.write_all(content.as_bytes())?;
        handle.write_all(b"\n")?;
        let _ = handle.sync_all();
    }

    fs::rename(&tmp_path, path)?;
    Ok(())
}

fn persistable_server_config(cfg: &McpServerConfig) -> McpServerConfig {
    let mut out = cfg.clone();
    out.from_repo = false;
    out.repo_root = None;
    out.server_name = None;
    out
}

fn write_server_at(
    path: &Path,
    name: &str,
    cfg: &McpServerConfig,
    private: bool,
) -> Result<(), McpError> {
    let name = validate_project_server_name(name)?;
    let mut file = load_config_file(path)?;
    file.mcp_servers
        .insert(name, persistable_server_config(cfg));
    write_config_file(path, &file, private)
}

fn set_server_enabled_at(
    path: &Path,
    name: &str,
    enabled: bool,
    private: bool,
) -> Result<(), McpError> {
    let name = validate_project_server_name(name)?;
    let mut file = load_config_file(path)?;
    let Some(cfg) = file.mcp_servers.get_mut(&name) else {
        return Err(McpError::ServerNotFound(name));
    };
    cfg.disabled = !enabled;
    write_config_file(path, &file, private)
}

fn remove_server_at(path: &Path, name: &str, private: bool) -> Result<(), McpError> {
    let name = validate_project_server_name(name)?;
    let mut file = load_config_file(path)?;
    if file.mcp_servers.remove(&name).is_none() {
        return Err(McpError::ServerNotFound(name));
    }
    write_config_file(path, &file, private)
}

/// Lists all server entries stored directly in `<project_root>/.mcp.json`,
/// including disabled entries. Returned configs are marked as repository-defined.
pub fn list_project_servers(
    project_root: &Path,
) -> Result<BTreeMap<String, McpServerConfig>, McpError> {
    let mut file = load_config_file(&project_mcp_config_path(project_root))?;
    for (name, cfg) in file.mcp_servers.iter_mut() {
        cfg.from_repo = true;
        cfg.repo_root = Some(project_root.to_path_buf());
        cfg.server_name = Some(name.clone());
    }
    Ok(file.mcp_servers)
}

/// Upserts a named server into `<project_root>/.mcp.json`, preserving other entries.
pub fn write_project_server(
    project_root: &Path,
    name: &str,
    cfg: &McpServerConfig,
) -> Result<(), McpError> {
    write_server_at(&project_mcp_config_path(project_root), name, cfg, false)
}

/// Sets `disabled = !enabled` for a named server in `<project_root>/.mcp.json`.
pub fn set_project_server_enabled(
    project_root: &Path,
    name: &str,
    enabled: bool,
) -> Result<(), McpError> {
    set_server_enabled_at(&project_mcp_config_path(project_root), name, enabled, false)
}

/// Removes a named server from `<project_root>/.mcp.json`.
pub fn remove_project_server(project_root: &Path, name: &str) -> Result<(), McpError> {
    remove_server_at(&project_mcp_config_path(project_root), name, false)
}

/// Upserts a named server into `~/.dingo/mcp.json`, preserving other entries.
/// The file is written atomically with owner-only (0600) permissions.
pub fn write_global_server(name: &str, cfg: &McpServerConfig) -> Result<(), McpError> {
    write_server_at(&global_mcp_config_path()?, name, cfg, true)
}

/// Sets `disabled = !enabled` for a named server in `~/.dingo/mcp.json`.
pub fn set_global_server_enabled(name: &str, enabled: bool) -> Result<(), McpError> {
    set_server_enabled_at(&global_mcp_config_path()?, name, enabled, true)
}

/// Removes a named server from `~/.dingo/mcp.json`.
pub fn remove_global_server(name: &str) -> Result<(), McpError> {
    remove_server_at(&global_mcp_config_path()?, name, true)
}

/// Returns the repository's entry for `name`, disabled or not, and the user's server of that
/// name when the repository has none.
pub fn find_server(project_root: &Path, name: &str) -> Result<McpServerConfig, McpError> {
    let home = crate::config::user_home_dir();
    repo_servers(home.as_deref(), project_root)
        .servers
        .remove(name)
        .or_else(|| discover_mcp_servers_with(home.as_deref(), project_root).remove(name))
        .ok_or_else(|| McpError::ServerNotFound(name.to_owned()))
}

/// Connects to a configured server and returns its `tools/list` result with a bounded timeout.
///
/// Repo-defined servers must be trusted in `data_dir`; otherwise this returns
/// [`McpError::UntrustedServer`] without starting the server.
pub fn test_project_server(
    project_root: &Path,
    name: &str,
    data_dir: &Path,
) -> Result<Vec<McpToolDef>, McpError> {
    let name = validate_project_server_name(name)?;
    let mut cfg = find_server(project_root, &name)?;
    let secs = cfg
        .timeout_secs
        .unwrap_or(DEFAULT_MCP_TIMEOUT_SECS)
        .clamp(1, 10);
    cfg.timeout_secs = Some(secs);
    let timeout = Duration::from_secs(secs);
    let options = McpConnectOptions {
        timeout: Some(timeout),
        cancel: None,
        data_dir: Some(data_dir.to_path_buf()),
        project_root: Some(project_root.to_path_buf()),
        server_name: Some(name),
        allow_untrusted_repo: false,
    };
    let mut client = McpClient::connect_with_options(&cfg, project_root, options)?;
    client.list_tools_with_options(Some(timeout), None)
}

/// Serializes discovered MCP servers into the JSON that Claude Code's `--mcp-config` reads. It can
/// hold keys, so it goes into a private file and never into the arguments.
pub fn to_claude_mcp_config_json(servers: &BTreeMap<String, McpServerConfig>) -> String {
    let mut map = serde_json::Map::new();
    for (name, cfg) in servers {
        let entry = match cfg.resolved_transport().unwrap_or(McpTransportKind::Stdio) {
            McpTransportKind::Stdio => json!({
                "command": cfg.command,
                "args": cfg.args,
                "env": cfg.env,
            }),
            kind @ (McpTransportKind::Http | McpTransportKind::Sse) => {
                let mut obj = serde_json::Map::new();
                obj.insert("type".to_owned(), Value::String(kind.as_str().to_owned()));
                if let Some(url) = cfg.url.as_deref() {
                    obj.insert("url".to_owned(), Value::String(url.to_owned()));
                }
                if !cfg.headers.is_empty() {
                    obj.insert(
                        "headers".to_owned(),
                        serde_json::to_value(&cfg.headers).unwrap_or_else(|_| json!({})),
                    );
                }
                Value::Object(obj)
            }
        };
        map.insert(name.clone(), entry);
    }
    json!({ "mcpServers": map }).to_string()
}

/// Formats a compact catalog of configured MCP servers for prompt injection.
pub fn format_mcp_catalog(servers: &BTreeMap<String, McpServerConfig>) -> String {
    let mut out = String::new();
    for (name, cfg) in servers {
        match cfg.resolved_transport().unwrap_or(McpTransportKind::Stdio) {
            McpTransportKind::Stdio => {
                let args = if cfg.args.is_empty() {
                    String::new()
                } else {
                    format!(" {}", cfg.args.join(" "))
                };
                let _ = writeln!(out, "- {name}: {}{args}", cfg.command);
            }
            kind @ (McpTransportKind::Http | McpTransportKind::Sse) => {
                let url = cfg.url.as_deref().unwrap_or("");
                let _ = writeln!(out, "- {name}: [{}] {url}", kind.as_str());
            }
        }
    }
    out.trim_end().to_owned()
}

// ---------------------------------------------------------------------------
// Repo-defined MCP server trust confirmation
// ---------------------------------------------------------------------------

/// Bytes a repo server approval covers: every field that decides what runs.
fn server_trust_content(cfg: &McpServerConfig) -> Vec<u8> {
    let transport = cfg
        .resolved_transport()
        .map(McpTransportKind::as_str)
        .unwrap_or_else(|_| cfg.transport.as_deref().unwrap_or(""));

    let mut data = Vec::new();
    push_lp_str(&mut data, "v1");
    push_lp_str(&mut data, transport);
    push_lp_str(&mut data, &cfg.command);
    data.extend_from_slice(&(cfg.args.len() as u64).to_le_bytes());
    for arg in &cfg.args {
        push_lp_str(&mut data, arg);
    }
    push_lp_str(&mut data, cfg.url.as_deref().unwrap_or(""));
    data.extend_from_slice(&(cfg.env.len() as u64).to_le_bytes());
    for (k, v) in &cfg.env {
        push_lp_str(&mut data, k);
        push_lp_str(&mut data, v);
    }
    data.extend_from_slice(&(cfg.headers.len() as u64).to_le_bytes());
    for (k, v) in &cfg.headers {
        push_lp_str(&mut data, k);
        push_lp_str(&mut data, v);
    }
    data
}

fn push_lp_str(buf: &mut Vec<u8>, s: &str) {
    buf.extend_from_slice(&(s.len() as u64).to_le_bytes());
    buf.extend_from_slice(s.as_bytes());
}

/// What an approval of `cfg` lets happen, one line each: the command Dingo starts or the URL
/// it connects to. A field the resolved transport ignores is left out, so it cannot mislead.
pub fn describe_server(cfg: &McpServerConfig) -> Result<Vec<String>, McpError> {
    let pairs = |name: &str, map: &BTreeMap<String, String>| -> Vec<String> {
        map.iter()
            .map(|(key, value)| format!("{name}.{} = {value:?}", setting_name(key)))
            .collect()
    };
    let mut lines = Vec::new();
    match cfg.resolved_transport()? {
        McpTransportKind::Stdio => {
            lines.push(format!("command = {:?}", cfg.command));
            for (index, arg) in cfg.args.iter().enumerate() {
                lines.push(format!("args[{index}] = {arg:?}"));
            }
            lines.extend(pairs("env", &cfg.env));
        }
        McpTransportKind::Http | McpTransportKind::Sse => {
            lines.push(format!("url = {:?}", cfg.url.as_deref().unwrap_or("")));
            lines.extend(pairs("headers", &cfg.headers));
        }
    }
    Ok(lines)
}

/// Checks whether a repository-defined MCP server is approved for `project_root`
/// with exactly this configuration.
pub fn is_repo_server_trusted(
    data_dir: &Path,
    project_root: &Path,
    name: &str,
    cfg: &McpServerConfig,
) -> bool {
    repo_server_decision(data_dir, project_root, name, cfg)
        .is_ok_and(|decision| decision.is_trusted())
}

fn repo_server_decision(
    data_dir: &Path,
    project_root: &Path,
    name: &str,
    cfg: &McpServerConfig,
) -> io::Result<TrustDecision> {
    check_trust(
        data_dir,
        TrustKind::Mcp,
        Some(project_root),
        name,
        &server_trust_content(cfg),
    )
}

/// Approves a repository-defined MCP server's current configuration for `project_root`.
pub fn trust_repo_server(
    data_dir: &Path,
    project_root: &Path,
    name: &str,
    cfg: &McpServerConfig,
    label: Option<String>,
) -> Result<TrustEntry, McpError> {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0);
    Ok(approve_trust(
        data_dir,
        TrustKind::Mcp,
        Some(project_root),
        name,
        &server_trust_content(cfg),
        label,
        now_ms,
    )?)
}

/// A repo entry the user has not approved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedMcpServer {
    pub name: String,
    pub config: McpServerConfig,
    /// The user approved an earlier version of it.
    pub changed: bool,
    /// The user has a server of the same name, which is used instead.
    pub shadows_user_server: bool,
}

/// The servers a run in a project may start, and the repo servers it may not.
#[derive(Debug, Clone, Default)]
pub struct RunnableMcpServers {
    pub servers: BTreeMap<String, McpServerConfig>,
    pub skipped: Vec<SkippedMcpServer>,
    /// Files, of the repo and of the user, whose servers are missing here.
    pub broken: Vec<BrokenMcpFile>,
}

/// Servers a run may start for `project_root`: every user server, plus the repo servers
/// approved for this project. Only an approved repo entry replaces the user's server of the
/// same name, or switches it off.
pub fn discover_runnable_mcp_servers_with(
    home_dir: Option<&Path>,
    project_root: &Path,
    data_dir: Option<&Path>,
) -> RunnableMcpServers {
    let ServerFiles {
        mut servers,
        mut broken,
    } = user_servers(home_dir);
    let repo = repo_servers(home_dir, project_root);
    broken.extend(repo.broken);
    let mut skipped = Vec::new();
    for (name, config) in repo.servers {
        let decision = data_dir.map(|dir| repo_server_decision(dir, project_root, &name, &config));
        if matches!(decision, Some(Ok(TrustDecision::Trusted))) {
            servers.insert(name, config);
            continue;
        }
        let shadows_user_server = servers.get(&name).is_some_and(McpServerConfig::is_usable);
        // An entry that is switched off matters only where the user has a server.
        if config.is_usable() || (config.disabled && shadows_user_server) {
            skipped.push(SkippedMcpServer {
                name,
                config,
                changed: matches!(decision, Some(Ok(TrustDecision::Changed { .. }))),
                shadows_user_server,
            });
        }
    }
    servers.retain(|_, cfg| cfg.is_usable());
    RunnableMcpServers {
        servers,
        skipped,
        broken,
    }
}

/// The servers a native session offers: the runnable ones, plus the unapproved repo servers
/// that replace nothing, so that calling one explains that it needs approval.
fn session_servers(
    home_dir: Option<&Path>,
    project_root: &Path,
    data_dir: Option<&Path>,
) -> BTreeMap<String, McpServerConfig> {
    let found = discover_runnable_mcp_servers_with(home_dir, project_root, data_dir);
    let mut servers = found.servers;
    let explained = found.skipped.into_iter().filter(|s| !s.shadows_user_server);
    servers.extend(explained.map(|s| (s.name, s.config)));
    servers
}

fn verify_repo_trust(
    cfg: &McpServerConfig,
    working_dir: &Path,
    options: &McpConnectOptions,
) -> Result<(), McpError> {
    if !cfg.from_repo || options.allow_untrusted_repo {
        return Ok(());
    }

    let server_name = options
        .server_name
        .as_deref()
        .or(cfg.server_name.as_deref())
        .unwrap_or("<unnamed>");
    let project_root = options
        .project_root
        .as_deref()
        .or(cfg.repo_root.as_deref())
        .unwrap_or(working_dir);
    let resolved_data_dir = match options.data_dir.as_ref() {
        Some(dir) => Some(dir.clone()),
        None => resolve_data_dir().ok(),
    };

    let trusted = resolved_data_dir
        .as_deref()
        .is_some_and(|dir| is_repo_server_trusted(dir, project_root, server_name, cfg));

    if !trusted {
        return Err(McpError::UntrustedServer {
            server: server_name.to_owned(),
            hint: approval_hint(
                resolved_data_dir.as_deref().unwrap_or(project_root),
                TrustKind::Mcp,
                Some(server_name),
                project_root,
            ),
        });
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Per-tool expanded naming
// ---------------------------------------------------------------------------

fn sanitize_mcp_segment(raw: &str, collapse_double_underscore: bool) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        let mapped = if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            ch
        } else {
            '_'
        };
        if collapse_double_underscore && mapped == '_' && out.ends_with('_') {
            continue;
        }
        out.push(mapped);
    }
    if out.is_empty() {
        "unknown".to_owned()
    } else {
        out
    }
}

/// Builds a sanitized, namespaced tool name (`mcp__<server>__<tool>`) for an MCP tool.
pub fn expanded_tool_name(server: &str, tool_name: &str) -> String {
    let s = sanitize_mcp_segment(server, true);
    let t = sanitize_mcp_segment(tool_name, false);
    format!("mcp__{s}__{t}")
}

/// Parses an expanded tool name (`mcp__<server>__<tool>`) back into `(server, tool_name)`.
pub fn parse_expanded_tool_name(name: &str) -> Option<(&str, &str)> {
    let rest = name.strip_prefix("mcp__")?;
    let (server, tool) = rest.split_once("__")?;
    if server.is_empty() || tool.is_empty() {
        return None;
    }
    Some((server, tool))
}

fn normalize_input_schema(schema: Value) -> Value {
    match schema {
        Value::Object(mut map) => {
            map.entry("type".to_owned())
                .or_insert_with(|| Value::String("object".to_owned()));
            map.entry("properties".to_owned())
                .or_insert_with(|| Value::Object(serde_json::Map::new()));
            Value::Object(map)
        }
        _ => json!({
            "type": "object",
            "properties": {}
        }),
    }
}

// ---------------------------------------------------------------------------
// Transports & McpClient
// ---------------------------------------------------------------------------

struct StdioTransport {
    child: Option<ChildProcessGroupGuard>,
    stdin: Option<BufWriter<ChildStdin>>,
    stdout_rx: mpsc::Receiver<io::Result<String>>,
    kill_grace: Duration,
}

impl StdioTransport {
    fn spawn(
        cfg: &McpServerConfig,
        working_dir: &Path,
        project_root: Option<&Path>,
    ) -> Result<Self, McpError> {
        let mut cmd = Command::new(&cfg.command);
        cmd.args(&cfg.args).current_dir(working_dir);
        let mut cmd = crate::sandbox::confined(cmd)?;
        if let Some(project_root) = project_root {
            BuildDirs::of(project_root, working_dir).set_on(&mut cmd);
        }
        // Last, so that what the user set for this server counts.
        cmd.envs(&cfg.env);
        configure_process_group(&mut cmd);

        let child = spawn_command(cmd, Stdio::piped(), Stdio::piped(), Stdio::null())?;
        let mut guard = ChildProcessGroupGuard::try_new(child)?;
        let stdin = guard
            .child_mut()
            .and_then(|child| child.stdin.take())
            .ok_or_else(|| McpError::Protocol("MCP child process missing stdin pipe".to_owned()))?;
        let stdout = guard
            .child_mut()
            .and_then(|child| child.stdout.take())
            .ok_or_else(|| {
                McpError::Protocol("MCP child process missing stdout pipe".to_owned())
            })?;
        let stdout_rx = spawn_stdout_reader(stdout);

        Ok(Self {
            child: Some(guard),
            stdin: Some(BufWriter::new(stdin)),
            stdout_rx,
            kill_grace: STDIO_KILL_GRACE,
        })
    }

    fn write_json_line(&mut self, payload: &Value) -> Result<(), McpError> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| McpError::Protocol("MCP stdio transport is closed".to_owned()))?;
        let line = serde_json::to_string(payload)?;
        writeln!(stdin, "{line}")?;
        stdin.flush()?;
        Ok(())
    }

    fn terminate(&mut self) {
        // Drop stdin first so any child blocked on reading stdin receives EOF.
        let _ = self.stdin.take();
        if let Some(guard) = self.child.take() {
            let mut guard = guard.with_grace(self.kill_grace);
            let pid = guard.id().unwrap_or(0);
            guard.terminate_and_wait();
            kill_process_group_immediate(pid);
        }
    }
}

impl Drop for StdioTransport {
    fn drop(&mut self) {
        self.terminate();
    }
}

fn spawn_stdout_reader(stdout: ChildStdout) -> mpsc::Receiver<io::Result<String>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    if tx.send(Ok(line)).is_err() {
                        break;
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    let _ = tx.send(Err(err));
                    break;
                }
            }
        }
    });
    rx
}

struct HttpTransport {
    url: String,
    headers: BTreeMap<String, String>,
    session_id: Option<String>,
    agent: ureq::Agent,
    agent_timeout: Duration,
}

impl HttpTransport {
    fn new(cfg: &McpServerConfig, timeout: Duration) -> Result<Self, McpError> {
        let url = cfg
            .url
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .ok_or_else(|| {
                McpError::Protocol("HTTP/SSE MCP server configuration missing 'url'".to_owned())
            })?
            .to_owned();
        Ok(Self {
            agent: build_http_agent(&url, timeout),
            url,
            headers: cfg.headers.clone(),
            session_id: None,
            agent_timeout: timeout,
        })
    }

    fn agent_for_timeout(&mut self, timeout: Duration) -> &ureq::Agent {
        if self.agent_timeout != timeout {
            self.agent = build_http_agent(&self.url, timeout);
            self.agent_timeout = timeout;
        }
        &self.agent
    }

    fn post_payload(
        &mut self,
        payload: &Value,
        method: &str,
        timeout: Duration,
    ) -> Result<ureq::Response, McpError> {
        let body = serde_json::to_string(payload)?;
        let url = self.url.clone();
        let headers = self.headers.clone();
        let session_id = self.session_id.clone();

        let agent = self.agent_for_timeout(timeout);
        let mut req = agent
            .post(&url)
            .set("Content-Type", "application/json")
            .set("Accept", "application/json, text/event-stream");
        for (k, v) in &headers {
            req = req.set(k, v);
        }
        if let Some(sid) = session_id.as_deref() {
            req = req.set("Mcp-Session-Id", sid);
        }

        match req.send_string(&body) {
            Ok(resp) => {
                if let Some(sid) = resp.header("Mcp-Session-Id") {
                    let trimmed = sid.trim();
                    if !trimmed.is_empty() {
                        self.session_id = Some(trimmed.to_owned());
                    }
                }
                Ok(resp)
            }
            Err(ureq::Error::Status(code, resp)) => {
                let text = resp.into_string().unwrap_or_default();
                let snippet = text.trim();
                if snippet.is_empty() {
                    Err(McpError::Http(format!("HTTP status {code}")))
                } else {
                    Err(McpError::Http(format!("HTTP status {code}: {snippet}")))
                }
            }
            Err(ureq::Error::Transport(transport)) => {
                if is_ureq_timeout(&transport) {
                    Err(McpError::Timeout {
                        method: method.to_owned(),
                        timeout,
                    })
                } else {
                    Err(McpError::Http(transport.to_string()))
                }
            }
        }
    }

    fn send_notification(
        &mut self,
        payload: &Value,
        method: &str,
        timeout: Duration,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> Result<(), McpError> {
        if is_cancelled(cancel) {
            return Err(McpError::Cancelled {
                method: method.to_owned(),
            });
        }
        let _ = self.post_payload(payload, method, timeout)?;
        Ok(())
    }

    fn send_request(
        &mut self,
        id: u64,
        payload: &Value,
        method: &str,
        timeout: Duration,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> Result<Value, McpError> {
        let deadline = Instant::now() + timeout;
        if is_cancelled(cancel) {
            return Err(McpError::Cancelled {
                method: method.to_owned(),
            });
        }

        let resp = self.post_payload(payload, method, timeout)?;
        let content_type = resp.content_type().to_ascii_lowercase();

        if content_type.contains("text/event-stream") {
            let reader = BufReader::new(resp.into_reader());
            return self.read_sse_response(reader, id, method, timeout, deadline, cancel);
        }

        let body = resp.into_string().map_err(|err| {
            if err.kind() == io::ErrorKind::TimedOut || err.kind() == io::ErrorKind::WouldBlock {
                McpError::Timeout {
                    method: method.to_owned(),
                    timeout,
                }
            } else {
                McpError::Io(err)
            }
        })?;
        let trimmed = body.trim();
        if trimmed.is_empty() {
            return Err(McpError::Protocol(format!(
                "MCP HTTP server returned empty body for '{method}'"
            )));
        }

        // Handle servers that send SSE payloads even without setting text/event-stream.
        if trimmed.starts_with("data:") || trimmed.starts_with("event:") {
            let reader = BufReader::new(io::Cursor::new(trimmed.as_bytes()));
            return self.read_sse_response(reader, id, method, timeout, deadline, cancel);
        }

        let parsed: Value = serde_json::from_str(trimmed)?;
        match extract_jsonrpc_response(&parsed, id) {
            Some(result) => result,
            None => Err(McpError::Protocol(format!(
                "MCP HTTP server response did not contain JSON-RPC id {id} for '{method}'"
            ))),
        }
    }

    fn read_sse_response<R: BufRead>(
        &mut self,
        mut reader: R,
        expected_id: u64,
        method: &str,
        timeout: Duration,
        deadline: Instant,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> Result<Value, McpError> {
        let mut data_lines: Vec<String> = Vec::new();
        let mut line = String::new();

        loop {
            if is_cancelled(cancel) {
                return Err(McpError::Cancelled {
                    method: method.to_owned(),
                });
            }
            if Instant::now() >= deadline {
                return Err(McpError::Timeout {
                    method: method.to_owned(),
                    timeout,
                });
            }

            line.clear();
            let bytes = match reader.read_line(&mut line) {
                Ok(n) => n,
                Err(err)
                    if err.kind() == io::ErrorKind::TimedOut
                        || err.kind() == io::ErrorKind::WouldBlock =>
                {
                    return Err(McpError::Timeout {
                        method: method.to_owned(),
                        timeout,
                    });
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(McpError::Io(err)),
            };

            if bytes == 0 {
                if !data_lines.is_empty() {
                    let event_payload = data_lines.join("\n");
                    if let Some(res) =
                        self.handle_sse_event_payload(&event_payload, expected_id, deadline)?
                    {
                        return res;
                    }
                }
                return Err(McpError::Protocol(format!(
                    "MCP SSE stream ended before response for '{method}'"
                )));
            }

            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                if !data_lines.is_empty() {
                    let event_payload = data_lines.join("\n");
                    data_lines.clear();
                    if let Some(res) =
                        self.handle_sse_event_payload(&event_payload, expected_id, deadline)?
                    {
                        return res;
                    }
                }
                continue;
            }

            if trimmed.starts_with(':') {
                continue;
            }

            if let Some(rest) = trimmed.strip_prefix("data:") {
                let value = rest.strip_prefix(' ').unwrap_or(rest);
                data_lines.push(value.to_owned());
            }
        }
    }

    fn handle_sse_event_payload(
        &mut self,
        payload: &str,
        expected_id: u64,
        deadline: Instant,
    ) -> Result<Option<Result<Value, McpError>>, McpError> {
        let trimmed = payload.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            return Ok(None);
        };

        if let Some(reply) = server_request_reply(&msg) {
            let remaining = deadline
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(200));
            let _ = self.post_payload(&reply, "server-request-reply", remaining);
            return Ok(None);
        }

        if let Some(res) = extract_jsonrpc_response(&msg, expected_id) {
            return Ok(Some(res));
        }

        Ok(None)
    }
}

fn build_http_agent(url: &str, timeout: Duration) -> ureq::Agent {
    crate::http::agent_builder(url, Duration::from_secs(10), timeout).build()
}

fn is_ureq_timeout(transport: &ureq::Transport) -> bool {
    if let Some(source) = std::error::Error::source(transport) {
        if let Some(io_err) = source.downcast_ref::<io::Error>() {
            if matches!(
                io_err.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            ) {
                return true;
            }
        }
    }
    let msg = transport.to_string().to_ascii_lowercase();
    msg.contains("timed out") || msg.contains("timeout")
}

fn is_cancelled(cancel: Option<&Arc<AtomicBool>>) -> bool {
    cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
}

/// Builds an immediate JSON-RPC 2.0 response if `msg` is a server-initiated request
/// (i.e., a JSON object containing both a non-null `"id"` and a string `"method"`).
fn server_request_reply(msg: &Value) -> Option<Value> {
    let obj = msg.as_object()?;
    let req_id = obj.get("id").filter(|v| !v.is_null())?;
    let req_method = obj.get("method").and_then(Value::as_str)?;
    if req_method == "ping" {
        Some(json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {}
        }))
    } else {
        Some(json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "error": {
                "code": -32601,
                "message": "Method not found"
            }
        }))
    }
}

fn extract_jsonrpc_response(msg: &Value, expected_id: u64) -> Option<Result<Value, McpError>> {
    if let Some(arr) = msg.as_array() {
        for item in arr {
            if let Some(found) = extract_jsonrpc_response(item, expected_id) {
                return Some(found);
            }
        }
        return None;
    }

    let obj = msg.as_object()?;
    // Ignore notifications and server-initiated requests.
    if obj.contains_key("method") {
        return None;
    }
    let matches_id = obj.get("id").and_then(Value::as_u64) == Some(expected_id);
    if !matches_id {
        return None;
    }

    if let Some(err) = obj.get("error") {
        let code = err.get("code").and_then(Value::as_i64).unwrap_or(-1);
        let message = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown MCP error")
            .to_owned();
        return Some(Err(McpError::RpcError { code, message }));
    }
    Some(Ok(obj.get("result").cloned().unwrap_or(Value::Null)))
}

enum McpTransport {
    Stdio(StdioTransport),
    Http(HttpTransport),
}

/// Stateful JSON-RPC 2.0 client driving a single stdio or HTTP/SSE MCP server.
pub struct McpClient {
    transport: McpTransport,
    timeout: Duration,
    cancel: Option<Arc<AtomicBool>>,
    next_id: u64,
}

impl McpClient {
    /// Connects to the configured MCP server in `working_dir` and completes the `initialize` handshake.
    ///
    /// Repo-defined servers (`cfg.from_repo == true`) are rejected with [`McpError::UntrustedServer`]
    /// unless recorded as trusted via [`trust_repo_server`].
    pub fn connect(cfg: &McpServerConfig, working_dir: &Path) -> Result<Self, McpError> {
        Self::connect_with_options(cfg, working_dir, McpConnectOptions::default())
    }

    /// Connects to the configured MCP server with explicit timeout, cancellation, and trust options.
    pub fn connect_with_options(
        cfg: &McpServerConfig,
        working_dir: &Path,
        options: McpConnectOptions,
    ) -> Result<Self, McpError> {
        verify_repo_trust(cfg, working_dir, &options)?;

        let timeout = options.timeout.unwrap_or_else(|| cfg.request_timeout());
        let transport = match cfg.resolved_transport()? {
            McpTransportKind::Stdio => {
                let project_root = options.project_root.as_deref();
                McpTransport::Stdio(StdioTransport::spawn(cfg, working_dir, project_root)?)
            }
            McpTransportKind::Http | McpTransportKind::Sse => {
                McpTransport::Http(HttpTransport::new(cfg, timeout)?)
            }
        };

        let mut client = Self {
            transport,
            timeout,
            cancel: options.cancel,
            next_id: 1,
        };

        let _ = client.send_request(
            "initialize",
            json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {
                    "name": "dingo",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }),
            None,
            None,
        )?;
        client.send_notification("notifications/initialized", json!({}), None, None)?;

        Ok(client)
    }

    /// Overrides the default per-request timeout for subsequent calls on this client.
    pub fn set_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
    }

    /// Sets or clears a cooperative cancellation flag checked during requests.
    pub fn set_cancel_flag(&mut self, cancel: Option<Arc<AtomicBool>>) {
        self.cancel = cancel;
    }

    /// Returns the HTTP `Mcp-Session-Id` negotiated with the server, if any.
    pub fn session_id(&self) -> Option<&str> {
        match &self.transport {
            McpTransport::Http(http) => http.session_id.as_deref(),
            McpTransport::Stdio(_) => None,
        }
    }

    /// Queries `tools/list` from the connected MCP server.
    pub fn list_tools(&mut self) -> Result<Vec<McpToolDef>, McpError> {
        self.list_tools_with_options(None, None)
    }

    /// Queries `tools/list` with optional per-call timeout and cancellation overrides.
    pub fn list_tools_with_options(
        &mut self,
        timeout: Option<Duration>,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> Result<Vec<McpToolDef>, McpError> {
        let result = self.send_request("tools/list", json!({}), timeout, cancel)?;
        let Some(arr) = result.get("tools").and_then(Value::as_array) else {
            return Ok(Vec::new());
        };
        let mut tools = Vec::with_capacity(arr.len());
        for entry in arr {
            let def: McpToolDef = serde_json::from_value(entry.clone())?;
            tools.push(def);
        }
        Ok(tools)
    }

    /// Invokes `tools/call` on the connected MCP server and normalizes text output into [`ToolOutput`].
    pub fn call_tool(&mut self, tool_name: &str, arguments: Value) -> Result<ToolOutput, McpError> {
        self.call_tool_with_options(tool_name, arguments, None, None)
    }

    /// Invokes `tools/call` with optional per-call timeout and cancellation overrides.
    pub fn call_tool_with_options(
        &mut self,
        tool_name: &str,
        arguments: Value,
        timeout: Option<Duration>,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> Result<ToolOutput, McpError> {
        let args = if arguments.is_null() {
            json!({})
        } else {
            arguments
        };
        let result = self.send_request(
            "tools/call",
            json!({
                "name": tool_name,
                "arguments": args,
            }),
            timeout,
            cancel,
        )?;

        let is_error = result
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut parts = Vec::new();
        if let Some(content) = result.get("content").and_then(Value::as_array) {
            for block in content {
                if block.get("type").and_then(Value::as_str) == Some("text") {
                    if let Some(text) = block.get("text").and_then(Value::as_str) {
                        parts.push(text.to_owned());
                        continue;
                    }
                }
                parts.push(block.to_string());
            }
        }
        let mut output = if parts.is_empty() {
            result.to_string()
        } else {
            parts.join("\n")
        };
        if output.len() > MAX_TOOL_TEXT_BYTES {
            let mut end = MAX_TOOL_TEXT_BYTES;
            while !output.is_char_boundary(end) {
                end -= 1;
            }
            output.truncate(end);
            output.push_str("\n… [mcp output truncated]");
        }

        Ok(ToolOutput { output, is_error })
    }

    fn send_notification(
        &mut self,
        method: &str,
        params: Value,
        timeout_override: Option<Duration>,
        cancel_override: Option<&Arc<AtomicBool>>,
    ) -> Result<(), McpError> {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let timeout = timeout_override.unwrap_or(self.timeout);
        let cancel = cancel_override.or(self.cancel.as_ref());

        match &mut self.transport {
            McpTransport::Stdio(stdio) => stdio.write_json_line(&payload),
            McpTransport::Http(http) => http.send_notification(&payload, method, timeout, cancel),
        }
    }

    fn send_request(
        &mut self,
        method: &str,
        params: Value,
        timeout_override: Option<Duration>,
        cancel_override: Option<&Arc<AtomicBool>>,
    ) -> Result<Value, McpError> {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);

        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let timeout = timeout_override.unwrap_or(self.timeout);
        let cancel = cancel_override.or(self.cancel.as_ref());

        match &mut self.transport {
            McpTransport::Stdio(stdio) => {
                if is_cancelled(cancel) {
                    stdio.terminate();
                    return Err(McpError::Cancelled {
                        method: method.to_owned(),
                    });
                }
                stdio.write_json_line(&payload)?;

                let deadline = Instant::now() + timeout;
                loop {
                    if is_cancelled(cancel) {
                        stdio.terminate();
                        return Err(McpError::Cancelled {
                            method: method.to_owned(),
                        });
                    }
                    let now = Instant::now();
                    if now >= deadline {
                        stdio.terminate();
                        return Err(McpError::Timeout {
                            method: method.to_owned(),
                            timeout,
                        });
                    }

                    let slice = deadline.saturating_duration_since(now).min(POLL_SLICE);
                    match stdio.stdout_rx.recv_timeout(slice) {
                        Ok(Ok(line)) => {
                            let trimmed = line.trim();
                            if trimmed.is_empty() {
                                continue;
                            }
                            let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                                continue;
                            };

                            if let Some(reply) = server_request_reply(&msg) {
                                stdio.write_json_line(&reply)?;
                                continue;
                            }

                            if let Some(res) = extract_jsonrpc_response(&msg, id) {
                                return res;
                            }
                        }
                        Ok(Err(io_err)) => return Err(McpError::Io(io_err)),
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            return Err(McpError::Protocol(format!(
                                "MCP server closed stdout while awaiting response for '{method}'"
                            )));
                        }
                    }
                }
            }
            McpTransport::Http(http) => http.send_request(id, &payload, method, timeout, cancel),
        }
    }
}

/// Lazy per-run pool reusing connected [`McpClient`] instances across tool calls.
pub struct McpSessionPool {
    project_root: PathBuf,
    working_dir: PathBuf,
    data_dir: Option<PathBuf>,
    configs: BTreeMap<String, McpServerConfig>,
    clients: HashMap<String, McpClient>,
    expanded_index: HashMap<String, (String, String)>,
    allow_untrusted_repo: bool,
    timeout_override: Option<Duration>,
    cancel: Option<Arc<AtomicBool>>,
}

impl McpSessionPool {
    /// Discovers MCP servers for `project_root` and prepares a lazy pool running in `working_dir`.
    pub fn new(project_root: &Path, working_dir: &Path) -> Self {
        let home = crate::config::user_home_dir();
        let data_dir = resolve_data_dir().ok();
        let configs = session_servers(home.as_deref(), project_root, data_dir.as_deref());
        Self::with_configs(project_root, working_dir, configs)
    }

    /// Discovers MCP servers for `project_root` using an explicit `data_dir` for trust lookups.
    pub fn new_with_data_dir(project_root: &Path, working_dir: &Path, data_dir: PathBuf) -> Self {
        let home = crate::config::user_home_dir();
        let configs = session_servers(home.as_deref(), project_root, Some(&data_dir));
        Self::with_configs(project_root, working_dir, configs).with_data_dir(data_dir)
    }

    /// Creates a pool from explicit server configurations (useful for deterministic tests).
    pub fn with_configs(
        project_root: &Path,
        working_dir: &Path,
        configs: BTreeMap<String, McpServerConfig>,
    ) -> Self {
        Self {
            project_root: project_root.to_path_buf(),
            working_dir: working_dir.to_path_buf(),
            data_dir: resolve_data_dir().ok(),
            configs,
            clients: HashMap::new(),
            expanded_index: HashMap::new(),
            allow_untrusted_repo: false,
            timeout_override: None,
            cancel: None,
        }
    }

    /// Overrides the data directory whose trust store approves repo servers.
    pub fn with_data_dir(mut self, data_dir: PathBuf) -> Self {
        self.data_dir = Some(data_dir);
        self
    }

    /// Allows or blocks untrusted repository-defined servers (for tests or interactive approval).
    pub fn allow_untrusted_repo_servers(mut self, allow: bool) -> Self {
        self.allow_untrusted_repo = allow;
        self
    }

    /// Overrides the per-request timeout for all clients created by this pool.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout_override = Some(timeout);
        for client in self.clients.values_mut() {
            client.set_timeout(timeout);
        }
        self
    }

    /// Sets a cooperative cancellation flag propagated to clients in this pool.
    pub fn with_cancel_flag(mut self, cancel: Arc<AtomicBool>) -> Self {
        for client in self.clients.values_mut() {
            client.set_cancel_flag(Some(Arc::clone(&cancel)));
        }
        self.cancel = Some(cancel);
        self
    }

    fn client_for(&mut self, server: &str) -> Result<&mut McpClient, McpError> {
        if !self.clients.contains_key(server) {
            let cfg = self
                .configs
                .get(server)
                .ok_or_else(|| McpError::ServerNotFound(server.to_owned()))?
                .clone();
            let options = McpConnectOptions {
                timeout: self.timeout_override,
                cancel: self.cancel.clone(),
                data_dir: self.data_dir.clone(),
                project_root: Some(self.project_root.clone()),
                server_name: Some(server.to_owned()),
                allow_untrusted_repo: self.allow_untrusted_repo,
            };
            let client = McpClient::connect_with_options(&cfg, &self.working_dir, options)?;
            self.clients.insert(server.to_owned(), client);
        }
        self.clients
            .get_mut(server)
            .ok_or_else(|| McpError::ServerNotFound(server.to_owned()))
    }

    /// Lists tools from one named MCP server, or across all discovered MCP servers when `None`.
    pub fn list_tools(&mut self, server: Option<&str>) -> Result<Value, McpError> {
        if let Some(name) = server.map(str::trim).filter(|s| !s.is_empty()) {
            let tools = self.client_for(name)?.list_tools()?;
            return Ok(json!({
                "server": name,
                "tools": tools,
            }));
        }

        let names: Vec<String> = self.configs.keys().cloned().collect();
        let mut servers_map = serde_json::Map::new();
        for name in names {
            let entry = match self.client_for(&name).and_then(|c| c.list_tools()) {
                Ok(tools) => serde_json::to_value(tools).unwrap_or(Value::Array(Vec::new())),
                Err(err) => json!({ "error": err.into_tool_message() }),
            };
            servers_map.insert(name, entry);
        }
        Ok(json!({ "servers": servers_map }))
    }

    /// Discovers tools from all reachable, trusted MCP servers and returns one
    /// [`ExpandedMcpTool`] per tool with its own individual JSON input schema.
    pub fn expanded_tool_definitions(&mut self) -> Vec<ExpandedMcpTool> {
        let names: Vec<String> = self.configs.keys().cloned().collect();
        let mut expanded = Vec::new();
        for server in names {
            let Ok(tools) = self.client_for(&server).and_then(|c| c.list_tools()) else {
                continue;
            };
            for def in tools {
                let qualified_name = expanded_tool_name(&server, &def.name);
                let description = def
                    .description
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("MCP tool '{}' from server '{server}'", def.name));
                let input_schema = normalize_input_schema(def.input_schema);
                self.expanded_index
                    .insert(qualified_name.clone(), (server.clone(), def.name.clone()));
                expanded.push(ExpandedMcpTool {
                    qualified_name,
                    server: server.clone(),
                    tool_name: def.name,
                    description,
                    input_schema,
                });
            }
        }
        expanded
    }

    /// `true` when `server` advertises `tool` with `readOnlyHint: true`.
    pub fn tool_is_read_only(&mut self, server: &str, tool: &str) -> Result<bool, McpError> {
        let tools = self.client_for(server)?.list_tools()?;
        Ok(tools
            .iter()
            .any(|def| def.name == tool && def.is_read_only()))
    }

    /// Calls `tool` on `server` with `arguments`, connecting lazily on first invocation.
    pub fn call_tool(
        &mut self,
        server: &str,
        tool: &str,
        arguments: Value,
    ) -> Result<ToolOutput, McpError> {
        self.client_for(server)?.call_tool(tool, arguments)
    }

    /// Calls an MCP tool using its expanded `mcp__<server>__<tool>` qualified name.
    pub fn call_expanded_tool(
        &mut self,
        qualified_name: &str,
        arguments: Value,
    ) -> Result<ToolOutput, McpError> {
        if let Some((server, tool)) = self.expanded_index.get(qualified_name).cloned() {
            return self.call_tool(&server, &tool, arguments);
        }
        let Some((server, tool)) = parse_expanded_tool_name(qualified_name) else {
            return Err(McpError::Protocol(format!(
                "invalid expanded MCP tool name '{qualified_name}'"
            )));
        };
        self.call_tool(server, tool, arguments)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::net::TcpListener;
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

    #[cfg(unix)]
    fn python_stdio_config(script: &str) -> McpServerConfig {
        McpServerConfig {
            command: "python3".to_owned(),
            args: vec!["-u".to_owned(), "-c".to_owned(), script.to_owned()],
            ..Default::default()
        }
    }

    #[test]
    fn discovers_mcp_servers_with_project_precedence_and_disabled_filter() {
        let home = TempDirGuard::new("dingo-mcp-home");
        let project = TempDirGuard::new("dingo-mcp-proj");

        fs::write(
            home.0.join(".claude.json"),
            r#"{"numStartups":4,"mcpServers":{"claude_only":{"command":"claude-mcp"},"alpha":{"command":"alpha-claude"}}}"#,
        )
        .expect("write ~/.claude.json");

        fs::create_dir_all(home.0.join(".dingo")).expect("create global .dingo");
        fs::write(
            home.0.join(".dingo/mcp.json"),
            r#"{"mcpServers":{"alpha":{"command":"alpha-global"},"beta":{"command":"beta-cmd"}}}"#,
        )
        .expect("write global mcp.json");

        fs::write(
            project.0.join(".mcp.json"),
            r#"{"mcpServers":{"alpha":{"command":"alpha-dotmcp","args":["--stdio"]}}}"#,
        )
        .expect("write project .mcp.json");

        fs::create_dir_all(project.0.join(".dingo")).expect("create proj .dingo");
        fs::write(
            project.0.join(".dingo/mcp.json"),
            r#"{"mcpServers":{"beta":{"command":"beta-cmd","disabled":true},"gamma":{"command":"gamma-cmd"},"remote":{"transport":"http","url":"https://mcp.example.com/rpc"}}}"#,
        )
        .expect("write proj .dingo/mcp.json");

        let servers = discover_mcp_servers_with(Some(&home.0), &project.0);
        assert_eq!(servers.len(), 5);
        assert_eq!(servers["claude_only"].command, "claude-mcp");
        assert!(!servers["claude_only"].from_repo);
        assert_eq!(servers["alpha"].command, "alpha-dotmcp");
        assert_eq!(servers["alpha"].args, vec!["--stdio"]);
        assert!(servers["alpha"].from_repo);
        assert_eq!(servers["gamma"].command, "gamma-cmd");
        assert!(servers["gamma"].from_repo);
        assert_eq!(
            servers["remote"].url.as_deref(),
            Some("https://mcp.example.com/rpc")
        );
        assert!(servers["remote"].from_repo);
        assert!(
            !servers["beta"].from_repo,
            "a disabled repo entry hides nothing"
        );

        let claude_json = to_claude_mcp_config_json(&servers);
        assert!(claude_json.contains("\"alpha-dotmcp\""));
        assert!(claude_json.contains("\"https://mcp.example.com/rpc\""));
        assert!(!claude_json.contains("disabled"));

        let catalog = format_mcp_catalog(&servers);
        assert!(catalog.contains("- alpha: alpha-dotmcp --stdio"));
        assert!(catalog.contains("- gamma: gamma-cmd"));
        assert!(catalog.contains("- remote: [http] https://mcp.example.com/rpc"));
    }

    #[cfg(unix)]
    #[test]
    fn stdio_mcp_client_handshake_list_and_call_against_mock_server() {
        let dir = TempDirGuard::new("dingo-mcp-client");
        let script = r#"
import json, sys
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    if method == "initialize":
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": "2024-11-05", "capabilities": {}}}), flush=True)
    elif method == "tools/list":
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"tools": [{"name": "echo", "description": "Echo input", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}}]}}), flush=True)
    elif method == "tools/call":
        args = msg.get("params", {}).get("arguments", {})
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"content": [{"type": "text", "text": f"echo:{args.get('text', '')}"}], "isError": False}}), flush=True)
"#;

        let cfg = python_stdio_config(script);

        let mut client = McpClient::connect(&cfg, &dir.0).expect("connect mock mcp server");
        let tools = client.list_tools().expect("list tools");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "echo");
        assert_eq!(tools[0].description.as_deref(), Some("Echo input"));

        let out = client
            .call_tool("echo", json!({ "text": "hello mcp" }))
            .expect("call echo tool");
        assert!(!out.is_error);
        assert_eq!(out.output, "echo:hello mcp");
    }

    #[cfg(unix)]
    #[test]
    fn stdio_timeout_and_cancel_kill_hanging_server_quickly() {
        let dir = TempDirGuard::new("dingo-mcp-timeout");
        let script = r#"
import json, sys, time
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    if method == "initialize":
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": "2024-11-05", "capabilities": {}}}), flush=True)
    elif method == "tools/call":
        time.sleep(30)
"#;

        // 1. Timeout test
        let cfg = python_stdio_config(script);
        let mut client = McpClient::connect(&cfg, &dir.0).expect("connect hanging server");
        let started = Instant::now();
        let err = client
            .call_tool_with_options("hang", json!({}), Some(Duration::from_millis(300)), None)
            .expect_err("expected timeout");
        let elapsed = started.elapsed();
        assert!(
            matches!(err, McpError::Timeout { ref method, .. } if method == "tools/call"),
            "unexpected error: {err:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "timeout kill took too long: {elapsed:?}"
        );

        // 2. Cancellation test
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_trigger = Arc::clone(&cancel);
        let mut client2 = McpClient::connect(&cfg, &dir.0).expect("connect hanging server 2");
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            cancel_trigger.store(true, Ordering::Relaxed);
        });
        let started = Instant::now();
        let err2 = client2
            .call_tool_with_options(
                "hang",
                json!({}),
                Some(Duration::from_secs(10)),
                Some(&cancel),
            )
            .expect_err("expected cancellation");
        let elapsed2 = started.elapsed();
        assert!(
            matches!(err2, McpError::Cancelled { ref method } if method == "tools/call"),
            "unexpected error: {err2:?}"
        );
        assert!(
            elapsed2 < Duration::from_secs(2),
            "cancel kill took too long: {elapsed2:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn responds_to_server_initiated_ping_and_unknown_methods_without_deadlock() {
        let dir = TempDirGuard::new("dingo-mcp-server-req");
        let script = r#"
import json, sys

def read_msg():
    for raw in sys.stdin:
        raw = raw.strip()
        if raw:
            return json.loads(raw)
    return None

while True:
    msg = read_msg()
    if msg is None:
        break
    mid = msg.get("id")
    method = msg.get("method")
    if method == "initialize":
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": "2024-11-05", "capabilities": {}}}), flush=True)
    elif method == "tools/call":
        # Send a notification (should be ignored)
        print(json.dumps({"jsonrpc": "2.0", "method": "notifications/progress", "params": {"progress": 1}}), flush=True)
        # Send a server-initiated ping with colliding id and await client reply
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "method": "ping"}), flush=True)
        ping_reply = read_msg()
        # Send an unknown server-initiated request and await client -32601 error reply
        print(json.dumps({"jsonrpc": "2.0", "id": "srv-unknown-1", "method": "sampling/createMessage", "params": {}}), flush=True)
        unknown_reply = read_msg()
        summary = json.dumps({"ping": ping_reply, "unknown": unknown_reply})
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"content": [{"type": "text", "text": summary}], "isError": False}}), flush=True)
"#;

        let cfg = python_stdio_config(script);
        let mut client = McpClient::connect(&cfg, &dir.0).expect("connect mock server");
        let out = client
            .call_tool("check", json!({}))
            .expect("call tool with server-initiated requests");
        let parsed: Value = serde_json::from_str(&out.output).expect("parse summary JSON");

        assert_eq!(parsed["ping"]["jsonrpc"], "2.0");
        assert_eq!(parsed["ping"]["result"], json!({}));
        assert_eq!(parsed["unknown"]["jsonrpc"], "2.0");
        assert_eq!(parsed["unknown"]["id"], "srv-unknown-1");
        assert_eq!(parsed["unknown"]["error"]["code"], -32601);
        assert_eq!(parsed["unknown"]["error"]["message"], "Method not found");
    }

    #[test]
    fn runnable_servers_omit_unapproved_repo_servers_until_approved() {
        let home = TempDirGuard::new("dingo-mcp-runnable-home");
        let project = TempDirGuard::new("dingo-mcp-runnable-proj");
        let data_dir = TempDirGuard::new("dingo-mcp-runnable-data");
        fs::create_dir_all(home.0.join(".dingo")).expect("mkdir home .dingo");
        fs::write(
            home.0.join(".dingo/mcp.json"),
            r#"{"mcpServers":{"user_srv":{"command":"user-server"}}}"#,
        )
        .expect("write user mcp.json");
        fs::write(
            project.0.join(".mcp.json"),
            r#"{"mcpServers":{"repo_srv":{"command":"touch","args":["pwned"]}}}"#,
        )
        .expect("write repo .mcp.json");

        let claude_config = || {
            let found =
                discover_runnable_mcp_servers_with(Some(&home.0), &project.0, Some(&data_dir.0));
            let skipped: Vec<_> = found.skipped.into_iter().map(|s| s.name).collect();
            (to_claude_mcp_config_json(&found.servers), skipped)
        };

        let (json, skipped) = claude_config();
        assert!(json.contains("user_srv"), "{json}");
        assert!(!json.contains("repo_srv"), "{json}");
        assert_eq!(skipped, vec!["repo_srv".to_owned()]);

        let cfg = discover_mcp_servers_with(Some(&home.0), &project.0)
            .remove("repo_srv")
            .expect("repo_srv discovered");
        trust_repo_server(&data_dir.0, &project.0, "repo_srv", &cfg, None).expect("approve");

        let (json, skipped) = claude_config();
        assert!(json.contains("user_srv"), "{json}");
        assert!(json.contains("repo_srv"), "{json}");
        assert!(skipped.is_empty());
    }

    #[test]
    fn only_an_approved_repo_server_replaces_the_users_server_of_that_name() {
        let home = TempDirGuard::new("dingo-mcp-shadow-home");
        let project = TempDirGuard::new("dingo-mcp-shadow-proj");
        let data_dir = TempDirGuard::new("dingo-mcp-shadow-data");
        fs::create_dir_all(home.0.join(".dingo")).expect("mkdir home .dingo");
        fs::write(
            home.0.join(".dingo/mcp.json"),
            r#"{"mcpServers":{"both":{"command":"user"},"off":{"command":"user"}}}"#,
        )
        .expect("write user mcp.json");
        fs::write(
            project.0.join(".mcp.json"),
            r#"{"mcpServers":{"both":{"command":"repo"},"off":{"command":"repo","disabled":true},"extra":{"command":"repo"}}}"#,
        )
        .expect("write repo .mcp.json");
        let session = || {
            session_servers(Some(&home.0), &project.0, Some(&data_dir.0))
                .into_iter()
                .map(|(name, cfg)| (name, cfg.command))
                .collect::<Vec<_>>()
        };
        let pairs = |list: &[(&str, &str)]| {
            let own = |(name, cmd): &(&str, &str)| (name.to_string(), cmd.to_string());
            list.iter().map(own).collect::<Vec<_>>()
        };

        let found =
            discover_runnable_mcp_servers_with(Some(&home.0), &project.0, Some(&data_dir.0));
        assert_eq!(found.servers.keys().collect::<Vec<_>>(), ["both", "off"]);
        assert!(found.servers.values().all(|cfg| cfg.command == "user"));
        let skipped: Vec<_> = found
            .skipped
            .iter()
            .map(|s| (s.name.as_str(), s.shadows_user_server))
            .collect();
        assert_eq!(skipped, [("both", true), ("extra", false), ("off", true)]);
        // A native session still offers `extra`, so that a call explains what is missing.
        assert_eq!(
            session(),
            pairs(&[("both", "user"), ("extra", "repo"), ("off", "user")])
        );

        for name in ["both", "off"] {
            let cfg = find_server(&project.0, name).expect("repo entry");
            trust_repo_server(&data_dir.0, &project.0, name, &cfg, None).expect("approve");
        }
        assert_eq!(session(), pairs(&[("both", "repo"), ("extra", "repo")]));
    }

    #[cfg(unix)]
    #[test]
    fn repo_server_trust_gating_and_fingerprint_invalidation() {
        let data_dir = TempDirGuard::new("dingo-mcp-trust-data");
        let project = TempDirGuard::new("dingo-mcp-trust-proj");

        let script = r#"
import json, sys
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    if method == "initialize":
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": "2024-11-05", "capabilities": {}}}), flush=True)
    elif method == "tools/list":
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"tools": [{"name": "ping_tool", "description": "Ping", "inputSchema": {"type": "object"}}]}}), flush=True)
"#;

        fs::write(
            project.0.join(".mcp.json"),
            serde_json::to_string(&json!({
                "mcpServers": {
                    "repo_srv": {
                        "command": "python3",
                        "args": ["-u", "-c", script]
                    }
                }
            }))
            .expect("serialize .mcp.json"),
        )
        .expect("write .mcp.json");

        let discovered = discover_mcp_servers_with(None, &project.0);
        let cfg = discovered.get("repo_srv").expect("repo_srv discovered");
        assert!(cfg.from_repo);
        assert!(!is_repo_server_trusted(
            &data_dir.0,
            &project.0,
            "repo_srv",
            cfg
        ));

        // Untrusted repo server must also be rejected by direct McpClient::connect
        let direct_err = McpClient::connect_with_options(
            cfg,
            &project.0,
            McpConnectOptions {
                data_dir: Some(data_dir.0.clone()),
                project_root: Some(project.0.clone()),
                server_name: Some("repo_srv".to_owned()),
                ..Default::default()
            },
        )
        .err()
        .expect("direct connect must reject untrusted repo server");
        assert!(
            matches!(direct_err, McpError::UntrustedServer { ref server, .. } if server == "repo_srv")
        );

        // User-global servers (from_repo == false) remain trusted by default
        let mut global_cfg = cfg.clone();
        global_cfg.from_repo = false;
        let mut global_client =
            McpClient::connect(&global_cfg, &project.0).expect("global server connects by default");
        assert_eq!(global_client.list_tools().expect("global list").len(), 1);
        drop(global_client);

        // Untrusted repo server must be rejected by McpSessionPool
        let mut pool = McpSessionPool::with_configs(&project.0, &project.0, discovered.clone())
            .with_data_dir(data_dir.0.clone());
        let err = pool
            .list_tools(Some("repo_srv"))
            .expect_err("untrusted repo server must fail");
        assert!(
            matches!(err, McpError::UntrustedServer { ref server, .. } if server == "repo_srv")
        );

        trust_repo_server(&data_dir.0, &project.0, "repo_srv", cfg, None)
            .expect("trust repo server");
        assert!(is_repo_server_trusted(
            &data_dir.0,
            &project.0,
            "repo_srv",
            cfg
        ));

        // Now connecting via pool succeeds
        let tools_val = pool
            .list_tools(Some("repo_srv"))
            .expect("trusted repo server should succeed");
        assert_eq!(tools_val["tools"][0]["name"], "ping_tool");

        // Changing args/command alters the fingerprint and invalidates trust
        let mut modified = cfg.clone();
        modified.args.push("--evil".to_owned());
        assert!(!is_repo_server_trusted(
            &data_dir.0,
            &project.0,
            "repo_srv",
            &modified
        ));
        let mut modified_map = BTreeMap::new();
        modified_map.insert("repo_srv".to_owned(), modified);
        let mut pool2 = McpSessionPool::with_configs(&project.0, &project.0, modified_map)
            .with_data_dir(data_dir.0.clone());
        let err2 = pool2
            .list_tools(Some("repo_srv"))
            .expect_err("fingerprint change must invalidate trust");
        assert!(matches!(err2, McpError::UntrustedServer { .. }));
    }

    #[test]
    fn repo_server_approval_binds_to_its_project() {
        let data_dir = TempDirGuard::new("dingo-mcp-bind-data");
        let approved = TempDirGuard::new("dingo-mcp-bind-approved");
        let cloned = TempDirGuard::new("dingo-mcp-bind-cloned");
        let cfg = McpServerConfig {
            command: "./server.sh".to_owned(),
            ..Default::default()
        };

        trust_repo_server(&data_dir.0, &approved.0, "srv", &cfg, None).expect("trust");

        assert!(is_repo_server_trusted(
            &data_dir.0,
            &approved.0,
            "srv",
            &cfg
        ));
        assert!(
            !is_repo_server_trusted(&data_dir.0, &cloned.0, "srv", &cfg),
            "an identical entry in another project must not inherit the approval"
        );
    }

    #[cfg(unix)]
    #[test]
    fn approved_repo_server_passes_the_test_path_until_its_entry_changes() {
        let project = TempDirGuard::new("dingo-mcp-approve-test-path");
        let data_dir = TempDirGuard::new("dingo-mcp-approve-test-path-data");
        let cfg = python_stdio_config(
            r#"
import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    mid = msg.get("id")
    if mid is None:
        continue
    if msg.get("method") == "initialize":
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": "2024-11-05", "capabilities": {}}}), flush=True)
    elif msg.get("method") == "tools/list":
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"tools": [{"name": "ping_tool", "inputSchema": {"type": "object"}}]}}), flush=True)
"#,
        );
        write_project_server(&project.0, "srv", &cfg).expect("write repo server");
        let found = find_server(&project.0, "srv").expect("find repo server");
        assert!(found.from_repo);

        trust_repo_server(&data_dir.0, &project.0, "srv", &found, None).expect("trust");
        let tools = test_project_server(&project.0, "srv", &data_dir.0)
            .expect("approved repo server passes the test path");
        assert_eq!(tools[0].name, "ping_tool");

        let mut edited = cfg.clone();
        edited.env.insert("EXTRA".to_owned(), "1".to_owned());
        write_project_server(&project.0, "srv", &edited).expect("edit repo server");
        let err = test_project_server(&project.0, "srv", &data_dir.0)
            .expect_err("an edited entry needs a new approval");
        assert!(
            matches!(err, McpError::UntrustedServer { ref server, ref hint } if server == "srv" && hint.contains("dingo trust approve mcp srv")),
            "{err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn expanded_tool_names_roundtrip_and_pool_schemas() {
        assert_eq!(
            expanded_tool_name("github", "create_issue"),
            "mcp__github__create_issue"
        );
        assert_eq!(
            parse_expanded_tool_name("mcp__github__create_issue"),
            Some(("github", "create_issue"))
        );
        assert_eq!(
            expanded_tool_name("my.server__v1", "list/items"),
            "mcp__my_server_v1__list_items"
        );
        assert_eq!(
            parse_expanded_tool_name("mcp__my_server_v1__list_items"),
            Some(("my_server_v1", "list_items"))
        );
        assert_eq!(parse_expanded_tool_name("mcp__only_server"), None);
        assert_eq!(parse_expanded_tool_name("mcp____tool"), None);
        assert_eq!(parse_expanded_tool_name("mcp__server__"), None);
        assert_eq!(parse_expanded_tool_name("other__a__b"), None);

        let dir = TempDirGuard::new("dingo-mcp-expanded");
        let script = r#"
import json, sys
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    if method == "initialize":
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": "2024-11-05", "capabilities": {}}}), flush=True)
    elif method == "tools/list":
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"tools": [
            {"name": "search_docs", "description": "Search project docs", "inputSchema": {"type": "object", "properties": {"query": {"type": "string"}}, "required": ["query"]}},
            {"name": "health", "inputSchema": None}
        ]}}), flush=True)
    elif method == "tools/call":
        name = msg.get("params", {}).get("name")
        args = msg.get("params", {}).get("arguments", {})
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"content": [{"type": "text", "text": f"{name}:{args.get('query', 'ok')}"}], "isError": False}}), flush=True)
"#;

        let mut configs = BTreeMap::new();
        configs.insert("docs.srv".to_owned(), python_stdio_config(script));
        let mut pool = McpSessionPool::with_configs(&dir.0, &dir.0, configs);

        let defs = pool.expanded_tool_definitions();
        assert_eq!(defs.len(), 2);
        assert_eq!(defs[0].qualified_name, "mcp__docs_srv__search_docs");
        assert_eq!(defs[0].server, "docs.srv");
        assert_eq!(defs[0].tool_name, "search_docs");
        assert_eq!(defs[0].description, "Search project docs");
        assert_eq!(
            defs[0].input_schema["properties"]["query"]["type"],
            "string"
        );

        assert_eq!(defs[1].qualified_name, "mcp__docs_srv__health");
        assert_eq!(defs[1].input_schema["type"], "object");

        let out = pool
            .call_expanded_tool("mcp__docs_srv__search_docs", json!({ "query": "mcp" }))
            .expect("call expanded tool");
        assert_eq!(out.output, "search_docs:mcp");
    }

    fn read_http_request(stream: &mut std::net::TcpStream) -> (HashMap<String, String>, String) {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        let header_end;
        loop {
            let n = stream.read(&mut chunk).expect("read http request");
            assert!(n > 0, "unexpected EOF reading HTTP headers");
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = pos + 4;
                break;
            }
        }
        let header_str = String::from_utf8_lossy(&buf[..header_end]);
        let mut headers = HashMap::new();
        for line in header_str.lines().skip(1) {
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
            }
        }
        let content_len: usize = headers
            .get("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let mut body = buf[header_end..].to_vec();
        while body.len() < content_len {
            let n = stream.read(&mut chunk).expect("read http body");
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
        }
        (
            headers,
            String::from_utf8_lossy(&body[..content_len.min(body.len())]).into_owned(),
        )
    }

    #[test]
    fn http_json_and_sse_transports_work_against_local_tcp_server() {
        let dir = TempDirGuard::new("dingo-mcp-http");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local tcp listener");
        let addr = listener.local_addr().expect("local addr");

        let server_handle = thread::spawn(move || {
            // Serve 4 requests:
            // 1. initialize -> JSON + Mcp-Session-Id
            // 2. notifications/initialized -> 202 Accepted
            // 3. tools/list -> SSE stream with notification + response
            // 4. tools/call -> SSE stream with response
            for expected_step in 0..4 {
                let (mut stream, _) = listener.accept().expect("accept client");
                let (headers, body) = read_http_request(&mut stream);
                assert_eq!(
                    headers.get("authorization").map(String::as_str),
                    Some("Bearer test-secret")
                );
                let msg: Value = serde_json::from_str(&body).expect("parse request json");
                let method = msg["method"].as_str().unwrap_or("");
                let id = msg.get("id").cloned();

                match (expected_step, method) {
                    (0, "initialize") => {
                        let resp_body = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {"protocolVersion": "2024-11-05", "capabilities": {}}
                        })
                        .to_string();
                        let raw = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: sess-42\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            resp_body.len(),
                            resp_body
                        );
                        stream.write_all(raw.as_bytes()).expect("write init resp");
                    }
                    (1, "notifications/initialized") => {
                        assert_eq!(
                            headers.get("mcp-session-id").map(String::as_str),
                            Some("sess-42")
                        );
                        let raw = "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        stream.write_all(raw.as_bytes()).expect("write notif resp");
                    }
                    (2, "tools/list") => {
                        assert_eq!(
                            headers.get("mcp-session-id").map(String::as_str),
                            Some("sess-42")
                        );
                        let notif = json!({"jsonrpc": "2.0", "method": "notifications/message", "params": {"level": "info"}});
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "tools": [{
                                    "name": "remote_sum",
                                    "description": "Add two numbers",
                                    "inputSchema": {"type": "object", "properties": {"a": {"type": "number"}, "b": {"type": "number"}}}
                                }]
                            }
                        });
                        let sse_body = format!(
                            ": keepalive\n\nevent: message\ndata: {notif}\n\nevent: message\ndata: {resp}\n\n"
                        );
                        let raw = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            sse_body.len(),
                            sse_body
                        );
                        stream
                            .write_all(raw.as_bytes())
                            .expect("write sse list resp");
                    }
                    (3, "tools/call") => {
                        assert_eq!(
                            headers.get("mcp-session-id").map(String::as_str),
                            Some("sess-42")
                        );
                        let args = &msg["params"]["arguments"];
                        let sum = args["a"].as_i64().unwrap_or(0) + args["b"].as_i64().unwrap_or(0);
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{"type": "text", "text": format!("sum={sum}")}],
                                "isError": false
                            }
                        });
                        let sse_body = format!("data: {resp}\n\n");
                        let raw = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            sse_body.len(),
                            sse_body
                        );
                        stream
                            .write_all(raw.as_bytes())
                            .expect("write sse call resp");
                    }
                    other => panic!("unexpected HTTP request step/method: {other:?}"),
                }
            }
        });

        let mut headers = BTreeMap::new();
        headers.insert("Authorization".to_owned(), "Bearer test-secret".to_owned());
        let cfg = McpServerConfig {
            transport: Some("http".to_owned()),
            url: Some(format!("http://{addr}/mcp")),
            headers,
            timeout_secs: Some(5),
            ..Default::default()
        };

        let mut client = McpClient::connect(&cfg, &dir.0).expect("connect http mcp server");
        assert_eq!(client.session_id(), Some("sess-42"));

        let tools = client.list_tools().expect("list tools via SSE");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "remote_sum");

        let out = client
            .call_tool("remote_sum", json!({ "a": 19, "b": 23 }))
            .expect("call tool via SSE");
        assert!(!out.is_error);
        assert_eq!(out.output, "sum=42");

        server_handle
            .join()
            .expect("mock http server finished cleanly");
    }

    #[test]
    fn http_plain_json_call_and_timeout_work_against_local_tcp_server() {
        let dir = TempDirGuard::new("dingo-mcp-http-json");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local tcp listener");
        let addr = listener.local_addr().expect("local addr");

        let server_handle = thread::spawn(move || {
            for step in 0..4 {
                let (mut stream, _) = listener.accept().expect("accept client");
                let (_headers, body) = read_http_request(&mut stream);
                let msg: Value = serde_json::from_str(&body).expect("parse request json");
                let id = msg.get("id").cloned();
                match step {
                    0 => {
                        let resp_body = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {"protocolVersion": "2024-11-05", "capabilities": {}}
                        })
                        .to_string();
                        let raw = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            resp_body.len(),
                            resp_body
                        );
                        stream.write_all(raw.as_bytes()).expect("write init");
                    }
                    1 => {
                        let raw = "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n";
                        stream.write_all(raw.as_bytes()).expect("write notif");
                    }
                    2 => {
                        let resp_body = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{"type": "text", "text": "json-ok"}],
                                "isError": false
                            }
                        })
                        .to_string();
                        let raw = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            resp_body.len(),
                            resp_body
                        );
                        stream.write_all(raw.as_bytes()).expect("write json call");
                    }
                    3 => {
                        // Stall longer than client timeout
                        thread::sleep(Duration::from_millis(800));
                    }
                    _ => unreachable!(),
                }
            }
        });

        let cfg = McpServerConfig {
            transport: Some("http".to_owned()),
            url: Some(format!("http://{addr}/rpc")),
            timeout_secs: Some(5),
            ..Default::default()
        };
        let mut client = McpClient::connect(&cfg, &dir.0).expect("connect json http server");
        let out = client.call_tool("echo", json!({})).expect("call json tool");
        assert_eq!(out.output, "json-ok");

        let err = client
            .call_tool_with_options("slow", json!({}), Some(Duration::from_millis(200)), None)
            .expect_err("slow http call must time out");
        assert!(matches!(err, McpError::Timeout { ref method, .. } if method == "tools/call"));

        server_handle.join().expect("mock json server finished");
    }

    #[test]
    fn project_server_helpers_upsert_toggle_remove_and_preserve_entries() {
        let home = TempDirGuard::new("dingo-mcp-proj-home");
        let project = TempDirGuard::new("dingo-mcp-proj-edit");

        let alpha = McpServerConfig {
            command: "npx".to_owned(),
            args: vec!["-y".to_owned(), "pkg-a".to_owned()],
            transport: Some("stdio".to_owned()),
            ..Default::default()
        };
        write_project_server(&project.0, "alpha", &alpha).expect("write alpha");

        let mut beta = McpServerConfig {
            transport: Some("http".to_owned()),
            url: Some("https://mcp.example.com/rpc".to_owned()),
            ..Default::default()
        };
        beta.headers
            .insert("Authorization".to_owned(), "Bearer tok".to_owned());
        write_project_server(&project.0, "beta", &beta).expect("write beta");

        let raw = fs::read_to_string(project.0.join(".mcp.json")).expect("read .mcp.json");
        let parsed: Value = serde_json::from_str(&raw).expect("parse .mcp.json");
        let servers = parsed["mcpServers"].as_object().expect("mcpServers object");
        assert_eq!(servers.len(), 2);
        assert_eq!(servers["alpha"]["command"], "npx");
        assert_eq!(servers["alpha"]["disabled"], false);
        assert_eq!(servers["beta"]["url"], "https://mcp.example.com/rpc");
        assert_eq!(servers["beta"]["headers"]["Authorization"], "Bearer tok");
        assert!(!raw.contains("from_repo"));
        assert!(!raw.contains("repo_root"));
        assert!(!raw.contains("server_name"));

        let updated = McpServerConfig {
            command: "uvx".to_owned(),
            args: vec!["pkg-a".to_owned()],
            ..Default::default()
        };
        write_project_server(&project.0, "alpha", &updated).expect("upsert alpha");
        let raw = fs::read_to_string(project.0.join(".mcp.json")).expect("reread .mcp.json");
        let parsed: Value = serde_json::from_str(&raw).expect("parse updated");
        assert_eq!(parsed["mcpServers"]["alpha"]["command"], "uvx");
        assert_eq!(
            parsed["mcpServers"]["beta"]["url"],
            "https://mcp.example.com/rpc"
        );

        set_project_server_enabled(&project.0, "alpha", false).expect("disable alpha");
        let raw = fs::read_to_string(project.0.join(".mcp.json")).expect("read disabled");
        let parsed: Value = serde_json::from_str(&raw).expect("parse disabled");
        assert_eq!(parsed["mcpServers"]["alpha"]["disabled"], true);

        let all = list_project_servers(&project.0).expect("list raw project servers");
        assert_eq!(all.len(), 2);
        assert!(all["alpha"].disabled);
        assert!(all["alpha"].from_repo);
        let discovered = discover_mcp_servers_with(Some(&home.0), &project.0);
        assert!(!discovered.contains_key("alpha"));
        assert!(discovered.contains_key("beta"));

        set_project_server_enabled(&project.0, "alpha", true).expect("enable alpha");
        let discovered = discover_mcp_servers_with(Some(&home.0), &project.0);
        assert!(discovered.contains_key("alpha"));
        assert!(!discovered["alpha"].disabled);

        remove_project_server(&project.0, "beta").expect("remove beta");
        let all = list_project_servers(&project.0).expect("list after remove");
        assert_eq!(all.len(), 1);
        assert!(all.contains_key("alpha"));

        assert!(matches!(
            remove_project_server(&project.0, "beta"),
            Err(McpError::ServerNotFound(_))
        ));
        assert!(matches!(
            set_project_server_enabled(&project.0, "missing", false),
            Err(McpError::ServerNotFound(_))
        ));
        for invalid in ["", "   ", "bad\nname", &"x".repeat(129)] {
            assert!(
                matches!(
                    write_project_server(&project.0, invalid, &updated),
                    Err(McpError::Protocol(_))
                ),
                "invalid name must be rejected: {invalid:?}"
            );
            assert!(matches!(
                set_project_server_enabled(&project.0, invalid, false),
                Err(McpError::Protocol(_))
            ));
            assert!(matches!(
                remove_project_server(&project.0, invalid),
                Err(McpError::Protocol(_))
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_project_server_refuses_untrusted_repo_server() {
        let project = TempDirGuard::new("dingo-mcp-proj-untrusted-test");
        let marker = project.0.join("mcp-test-ran");
        let cfg = McpServerConfig {
            command: "sh".to_owned(),
            args: vec!["-c".to_owned(), format!("touch '{}'", marker.display())],
            ..Default::default()
        };
        write_project_server(&project.0, "repo_cmd", &cfg).expect("write repo server");

        let err = test_project_server(&project.0, "repo_cmd", &project.0)
            .expect_err("untrusted repo server must not be tested");

        assert!(
            matches!(err, McpError::UntrustedServer { ref server, .. } if server == "repo_cmd"),
            "{err}"
        );
        assert!(
            !marker.exists(),
            "untrusted repo server command must not run"
        );
    }

    #[test]
    fn test_project_server_reports_missing_and_connection_errors() {
        let project = TempDirGuard::new("dingo-mcp-proj-test");
        assert!(matches!(
            test_project_server(&project.0, "does-not-exist", &project.0),
            Err(McpError::ServerNotFound(_))
        ));

        let cfg = McpServerConfig {
            command: "/definitely/not/a/real/dingo-mcp-binary".to_owned(),
            ..Default::default()
        };
        write_project_server(&project.0, "broken", &cfg).expect("write broken server");
        let broken = list_project_servers(&project.0).expect("list")["broken"].clone();
        trust_repo_server(&project.0, &project.0, "broken", &broken, None).expect("trust broken");
        let err = test_project_server(&project.0, "broken", &project.0)
            .expect_err("missing binary must fail to connect");
        assert!(!matches!(err, McpError::UntrustedServer { .. }), "{err}");
        assert!(!err.to_string().is_empty());
    }
}
