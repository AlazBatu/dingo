//! Subscription OAuth providers (Claude Code token, Antigravity) driving a native tool harness.

use std::env;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::process::Command;
use std::sync::atomic::Ordering;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use thiserror::Error;
use uuid::Uuid;

use crate::adapter::{AdapterError, AdapterRequest, AgentEvent, CliAdapter, CliKind};
use crate::antigravity_client::{
    apply_common_headers, build_generate_content_payload_with_thinking, discover_project_id,
    fetch_available_models, gemini_thinking_level, http_agent, normalize_model_id,
    resolve_base_url, select_default_model, DEFAULT_HTTP_CONNECT_SECS, DEFAULT_HTTP_READ_SECS,
};
use crate::config::EffortLevel;
#[cfg(target_os = "macos")]
use crate::process::{run_command_capture, RunCommandOptions};
use crate::tools::{anthropic_tool_schemas, execute_tool, gemini_tool_schemas};

const CLAUDE_OAUTH_BETA: &str = "claude-code-20250219,oauth-2025-04-20,context-1m-2025-08-07,interleaved-thinking-2025-05-14,thinking-token-count-2026-05-13,context-management-2025-06-27,prompt-caching-scope-2026-01-05,mid-conversation-system-2026-04-07,per-turn-control-2026-07-01,mid-conversation-tool-changes-2026-07-01,inline-tools-2026-09-15,advisor-tool-2026-03-01,effort-2025-11-24,extended-cache-ttl-2025-04-11";
const CLAUDE_API_VERSION: &str = "2023-06-01";
const CLAUDE_CLI_USER_AGENT: &str = "claude-cli/2.1.292 (external, sdk-cli)";
const CLAUDE_BILLING_SYSTEM_BLOCK: &str =
    "x-anthropic-billing-header: cc_version=2.1.292.c59; cc_entrypoint=sdk-cli;";
const CLAUDE_METADATA_USER_ID: &str = "{\"session_source\":\"sdk-cli\"}";
const CLAUDE_OAUTH_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const CLAUDE_REFRESH_URL: &str = "https://console.anthropic.com/v1/oauth/token";
const DEFAULT_CLAUDE_MODEL: &str = "claude-sonnet-5-5";
/// Extra model round-trips allowed past the tool-call budget so the model can read the
/// "budget reached" error and write a final summary instead of being cut off mid-task.
const TOOL_TURN_GRACE: usize = 8;
/// Turn cap when no run context exists (no tool-call budget to derive it from).
const FALLBACK_TOOL_TURNS: usize = 88;
/// Safety cap when the tool-call budget is disabled (`max_tool_calls = 0`).
const UNLIMITED_BUDGET_TOOL_TURNS: usize = 1000;
const TOKEN_EXPIRY_MARGIN_MS: i64 = 5 * 60 * 1000;

/// Returns the model round-trip cap for one tool loop.
///
/// Derived from `[defaults].max_tool_calls` (every tool turn spends at least one call, so the
/// call budget is the effective limit) plus a small grace window for the final summary.
fn max_tool_turns() -> usize {
    match crate::tools::current_run_context().map(|ctx| ctx.max_tool_calls) {
        Some(0) => UNLIMITED_BUDGET_TOOL_TURNS,
        Some(calls) => (calls as usize).saturating_add(TOOL_TURN_GRACE),
        None => FALLBACK_TOOL_TURNS,
    }
}

/// Maximum bytes kept per tool output before appending to API conversation history (16 KB).
pub const MAX_TOOL_OUTPUT_BYTES: usize = 16 * 1024;

/// Maximum automatic continuation turns when Claude stops with `stop_reason == "max_tokens"`.
pub const MAX_MAX_TOKENS_CONTINUATIONS: usize = 3;

const HARNESS_SYSTEM_PROMPT: &str =
    "You are a focused coding agent working in a project directory. \
Use the provided tools (read, write, edit, bash, grep) to inspect and change files. \
Make minimal changes that satisfy the request, then verify them (tests/build) before finishing. \
When you are done, reply with a short plain-text summary.";

#[derive(Debug, Error)]
pub enum ProviderError {
    #[error("no Claude Code OAuth credentials found (log in with `claude` first)")]
    ClaudeCredentialsMissing,

    #[error("cannot parse stored credentials: {0}")]
    CredentialParse(String),

    #[error("keychain access failed: {0}")]
    Keychain(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("HTTP error: {0}")]
    Http(String),

    #[error("API error (HTTP {status}): {body}")]
    Api { status: u16, body: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StoredTokens {
    #[serde(default, alias = "accessToken")]
    access_token: String,
    #[serde(default, alias = "refreshToken")]
    refresh_token: String,
    #[serde(default, alias = "expiresAt")]
    expires_at_ms: i64,
}

fn now_ms() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(i64::MAX)
}

/// Keychain service name used to store user-supplied provider API keys.
pub const API_KEY_KEYCHAIN_SERVICE: &str = "dingo-api-key";

fn read_keychain(service: &str, account: Option<&str>) -> Result<String, ProviderError> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (service, account);
        Err(ProviderError::Keychain(
            "OS keychain lookup is only supported on macOS; set the API key via environment variable or config file"
                .to_owned(),
        ))
    }
    #[cfg(target_os = "macos")]
    {
        let mut cmd = Command::new("security");
        cmd.args(["find-generic-password", "-s", service, "-w"]);
        if let Some(account) = account {
            cmd.args(["-a", account]);
        }
        let opts = RunCommandOptions {
            wall_timeout: Some(Duration::from_secs(10)),
            ..RunCommandOptions::default()
        };
        let output = run_command_capture(cmd, &opts, None)?;
        if output.timed_out {
            return Err(ProviderError::Keychain(
                "security keychain lookup timed out".to_owned(),
            ));
        }
        if !output.success() {
            return Err(ProviderError::Keychain(output.stderr.trim().to_owned()));
        }
        Ok(output.stdout.trim().to_owned())
    }
}

/// Reads a provider API key stored in macOS Keychain under [`API_KEY_KEYCHAIN_SERVICE`].
pub fn read_provider_api_key(provider: &str) -> Option<String> {
    let account = provider.trim().to_ascii_lowercase();
    if account.is_empty() {
        return None;
    }
    read_keychain(API_KEY_KEYCHAIN_SERVICE, Some(&account))
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

/// Stores or updates a provider API key in macOS Keychain under [`API_KEY_KEYCHAIN_SERVICE`].
pub fn write_provider_api_key(provider: &str, api_key: &str) -> Result<(), ProviderError> {
    let account = provider.trim().to_ascii_lowercase();
    let secret = api_key.trim();
    if account.is_empty() || secret.is_empty() {
        return Err(ProviderError::Keychain(
            "provider and api key must not be empty".to_owned(),
        ));
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (account, secret);
        Err(ProviderError::Keychain(
            "OS keychain is only supported on macOS; use an environment variable instead"
                .to_owned(),
        ))
    }
    #[cfg(target_os = "macos")]
    {
        let mut cmd = Command::new("security");
        cmd.args([
            "add-generic-password",
            "-U",
            "-s",
            API_KEY_KEYCHAIN_SERVICE,
            "-a",
            &account,
            "-w",
            secret,
        ]);
        let opts = RunCommandOptions {
            wall_timeout: Some(Duration::from_secs(10)),
            ..RunCommandOptions::default()
        };
        let output = run_command_capture(cmd, &opts, None)?;
        if output.timed_out {
            return Err(ProviderError::Keychain(
                "security keychain write timed out".to_owned(),
            ));
        }
        if !output.success() {
            return Err(ProviderError::Keychain(output.stderr.trim().to_owned()));
        }
        Ok(())
    }
}

/// Removes a stored provider API key from macOS Keychain.
pub fn delete_provider_api_key(provider: &str) -> Result<(), ProviderError> {
    let account = provider.trim().to_ascii_lowercase();
    if account.is_empty() {
        return Err(ProviderError::Keychain(
            "provider must not be empty".to_owned(),
        ));
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = account;
        Err(ProviderError::Keychain(
            "OS keychain is only supported on macOS; use an environment variable instead"
                .to_owned(),
        ))
    }
    #[cfg(target_os = "macos")]
    {
        let mut cmd = Command::new("security");
        cmd.args([
            "delete-generic-password",
            "-s",
            API_KEY_KEYCHAIN_SERVICE,
            "-a",
            &account,
        ]);
        let opts = RunCommandOptions {
            wall_timeout: Some(Duration::from_secs(10)),
            ..RunCommandOptions::default()
        };
        let output = run_command_capture(cmd, &opts, None)?;
        if output.timed_out {
            return Err(ProviderError::Keychain(
                "security keychain delete timed out".to_owned(),
            ));
        }
        if !output.success() {
            return Err(ProviderError::Keychain(output.stderr.trim().to_owned()));
        }
        Ok(())
    }
}

fn read_claude_credentials() -> Result<StoredTokens, ProviderError> {
    let raw = match read_keychain("Claude Code-credentials", None) {
        Ok(raw) => raw,
        Err(_) => {
            let path = home_path(".claude/.credentials.json")?;
            fs::read_to_string(&path).map_err(|_| ProviderError::ClaudeCredentialsMissing)?
        }
    };
    let value: Value =
        serde_json::from_str(&raw).map_err(|e| ProviderError::CredentialParse(e.to_string()))?;
    let oauth = value
        .get("claudeAiOauth")
        .cloned()
        .unwrap_or_else(|| value.clone());
    let tokens: StoredTokens =
        serde_json::from_value(oauth).map_err(|e| ProviderError::CredentialParse(e.to_string()))?;
    if tokens.access_token.is_empty() {
        return Err(ProviderError::ClaudeCredentialsMissing);
    }
    Ok(tokens)
}

fn claude_cache_path() -> Result<PathBuf, ProviderError> {
    Ok(data_dir()?.join("claude-oauth-token.json"))
}

fn load_cached_tokens(path: &Path) -> Option<StoredTokens> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

static CLAUDE_REFRESH_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static ANTIGRAVITY_REFRESH_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

/// Atomically writes a secret token file with `0600` file permissions and `0700` parent dir.
fn write_secret_file_atomic(path: &Path, content: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("token");
    let tmp_path = path.with_file_name(format!(".{file_name}.tmp.{}.{nanos}", std::process::id()));
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp_path)?;
    file.write_all(content.as_bytes())?;
    let _ = file.sync_all();
    drop(file);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&tmp_path, path)?;
    Ok(())
}

fn store_cached_tokens(path: &Path, tokens: &StoredTokens) -> Result<(), ProviderError> {
    let serialized =
        serde_json::to_string(tokens).map_err(|e| ProviderError::CredentialParse(e.to_string()))?;
    write_secret_file_atomic(path, &serialized)?;
    Ok(())
}

fn store_antigravity_cached(path: &Path, tokens: &AntigravityTokens) -> Result<(), ProviderError> {
    let serialized =
        serde_json::to_string(tokens).map_err(|e| ProviderError::CredentialParse(e.to_string()))?;
    write_secret_file_atomic(path, &serialized)?;
    Ok(())
}

fn data_dir() -> Result<PathBuf, ProviderError> {
    crate::config::resolve_data_dir().map_err(|_| ProviderError::ClaudeCredentialsMissing)
}

fn home_path(relative: &str) -> Result<PathBuf, ProviderError> {
    let home = crate::config::user_home_dir().ok_or(ProviderError::ClaudeCredentialsMissing)?;
    Ok(home.join(relative))
}

fn refresh_claude_tokens(tokens: &StoredTokens) -> Result<StoredTokens, ProviderError> {
    let body = format!(
        "grant_type=refresh_token&refresh_token={}&client_id={}",
        tokens.refresh_token, CLAUDE_OAUTH_CLIENT_ID
    );
    let agent = http_agent(DEFAULT_HTTP_CONNECT_SECS, 30);
    let response = agent
        .post(CLAUDE_REFRESH_URL)
        .set("content-type", "application/x-www-form-urlencoded")
        .send_string(&body)
        .map_err(|err| match err {
            ureq::Error::Status(code, resp) => ProviderError::Api {
                status: code,
                body: resp.into_string().unwrap_or_default(),
            },
            other => ProviderError::Http(other.to_string()),
        })?;
    let payload: Value = response.into_json()?;
    let access_token = payload
        .get("access_token")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let refresh_token = payload
        .get("refresh_token")
        .and_then(Value::as_str)
        .unwrap_or(&tokens.refresh_token)
        .to_owned();
    let expires_in = payload
        .get("expires_in")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if access_token.is_empty() {
        return Err(ProviderError::CredentialParse(
            "refresh response missing access_token".to_owned(),
        ));
    }
    Ok(StoredTokens {
        access_token,
        refresh_token,
        expires_at_ms: now_ms() + expires_in * 1000,
    })
}

fn pick_claude_tokens(
    cached: Option<StoredTokens>,
    keychain: Option<StoredTokens>,
) -> Option<StoredTokens> {
    match (cached, keychain) {
        (Some(cache), Some(key)) => {
            if key.refresh_token != cache.refresh_token || key.expires_at_ms >= cache.expires_at_ms
            {
                Some(key)
            } else {
                Some(cache)
            }
        }
        (cache, key) => key.or(cache),
    }
}

/// Resolves Claude Code subscription tokens, consulting keychain on every call and
/// serializing refreshes with a lock + keychain retry on rotation races.
pub fn resolve_claude_tokens() -> Result<StoredTokens, ProviderError> {
    let _lock = CLAUDE_REFRESH_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let cache_path = claude_cache_path()?;
    let cached = load_cached_tokens(&cache_path);
    let keychain = read_claude_credentials().ok();
    let mut tokens =
        pick_claude_tokens(cached, keychain).ok_or(ProviderError::ClaudeCredentialsMissing)?;

    if tokens.expires_at_ms - now_ms() < TOKEN_EXPIRY_MARGIN_MS {
        if tokens.refresh_token.is_empty() {
            tokens = read_claude_credentials()?;
        }
        match refresh_claude_tokens(&tokens) {
            Ok(refreshed) => {
                tokens = refreshed;
                store_cached_tokens(&cache_path, &tokens)?;
            }
            Err(refresh_err) => {
                // Claude Code CLI may have rotated the refresh token in keychain.
                let fresh_kc = read_claude_credentials().map_err(|_| refresh_err)?;
                if fresh_kc.expires_at_ms - now_ms() >= TOKEN_EXPIRY_MARGIN_MS {
                    tokens = fresh_kc;
                } else if !fresh_kc.refresh_token.is_empty()
                    && fresh_kc.refresh_token != tokens.refresh_token
                {
                    tokens = refresh_claude_tokens(&fresh_kc)?;
                } else {
                    return Err(ProviderError::CredentialParse(
                        "Claude OAuth refresh failed; run `claude` to re-authenticate".to_owned(),
                    ));
                }
                store_cached_tokens(&cache_path, &tokens)?;
            }
        }
    }
    Ok(tokens)
}

/// Lists the models this account can use, with the API key or subscription token that is
/// already configured.
pub(crate) fn fetch_claude_models() -> Result<Value, AdapterError> {
    let api_key = env::var("ANTHROPIC_API_KEY")
        .ok()
        .map(|key| key.trim().to_owned())
        .filter(|key| !key.is_empty())
        .or_else(|| read_provider_api_key("anthropic"));
    let auth = match api_key {
        Some(key) => vec![("x-api-key", key)],
        None => {
            let tokens = resolve_claude_tokens()
                .map_err(|e| AdapterError::ExecutionFailed(e.to_string()))?;
            vec![
                ("authorization", format!("Bearer {}", tokens.access_token)),
                ("anthropic-beta", "oauth-2025-04-20".to_owned()),
            ]
        }
    };
    fetch_claude_models_from("https://api.anthropic.com", &auth)
}

fn fetch_claude_models_from(
    base_url: &str,
    auth: &[(&str, String)],
) -> Result<Value, AdapterError> {
    let mut request = http_agent(3, 5)
        .get(&format!("{base_url}/v1/models?limit=1000"))
        .set("anthropic-version", CLAUDE_API_VERSION);
    for (name, value) in auth {
        request = request.set(name, value);
    }
    Ok(request.call().map_err(http_error)?.into_json()?)
}

/// Candidate Google OAuth clients shipped inside the `agy` binary (id, secret).
const ANTIGRAVITY_OAUTH_CLIENTS: &[(&str, &str)] = &[
    (
        concat!(
            "1098991175725-",
            "mdu1oe5cbbe1ckggsebo",
            "bh94toiap657.apps.",
            "googleusercontent",
            ".com"
        ),
        concat!("GOCSPX-", "9YQWpF7RWDC0QTdj-", "YxKMwR0ZtsX"),
    ),
    (
        concat!(
            "884354919052-",
            "36trc1jjb3tguiac32ov",
            "6cod268c5blh.apps.",
            "googleusercontent",
            ".com"
        ),
        concat!("GOCSPX-", "K58FWR486LdLJ1mL", "B8sXC4z6qDAf"),
    ),
    (
        concat!(
            "1071006060591-",
            "tmhssin2h21lcre235",
            "vtolojh4g403ep.apps.",
            "googleusercontent",
            ".com"
        ),
        concat!("GOCSPX-", "j7Rn4pvpwI9-bk-J", "0bgEy70PW4-5"),
    ),
];

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct AntigravityTokens {
    access_token: String,
    #[serde(default)]
    refresh_token: String,
    #[serde(default)]
    expires_at_ms: i64,
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    client_secret: String,
}

/// Parses the `agy` CLI keychain payload (`go-keyring-base64:<base64 json>`).
fn parse_agy_keychain_payload(raw: &str) -> Result<AntigravityTokens, ProviderError> {
    let json_text = if let Some(encoded) = raw.strip_prefix("go-keyring-base64:") {
        let decoded = decode_base64(encoded)
            .map_err(|e| ProviderError::CredentialParse(format!("agy keychain decode: {e}")))?;
        String::from_utf8(decoded)
            .map_err(|e| ProviderError::CredentialParse(format!("agy keychain utf8: {e}")))?
    } else if raw.starts_with('{') {
        raw.to_owned()
    } else {
        return Ok(AntigravityTokens {
            access_token: raw.to_owned(),
            ..AntigravityTokens::default()
        });
    };

    let value: Value = serde_json::from_str(&json_text)
        .map_err(|e| ProviderError::CredentialParse(e.to_string()))?;
    let token = value.get("token").cloned().unwrap_or_else(|| value.clone());
    let expires_at_ms = token
        .get("expiry")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339_ms);
    Ok(AntigravityTokens {
        access_token: token
            .get("access_token")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        refresh_token: token
            .get("refresh_token")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        expires_at_ms: expires_at_ms.unwrap_or(0),
        client_id: String::new(),
        client_secret: String::new(),
    })
}

fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::new();
    let bytes: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace() && *b != b'=')
        .collect();
    let mut buffer: u32 = 0;
    let mut bits = 0u32;
    for byte in bytes {
        let value = TABLE
            .iter()
            .position(|c| *c == byte)
            .ok_or_else(|| format!("invalid base64 byte {byte}"))? as u32;
        buffer = (buffer << 6) | value;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buffer >> bits) & 0xFF) as u8);
        }
    }
    Ok(out)
}

/// Minimal RFC 3339 timestamp parser returning unix milliseconds.
fn parse_rfc3339_ms(input: &str) -> Option<i64> {
    let (date, rest) = input.split_once('T')?;
    let time = rest.trim_end_matches(['Z', '+', '-']);
    let time = time.split(&['+', '-'][..]).next()?;
    let mut parts = date.split('-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: i64 = parts.next()?.parse().ok()?;
    let day: i64 = parts.next()?.parse().ok()?;
    let mut time_parts = time.split(':');
    let hour: i64 = time_parts.next()?.parse().ok()?;
    let minute: i64 = time_parts.next()?.parse().ok()?;
    let second_and_frac = time_parts.next().unwrap_or("0");
    let second: i64 = second_and_frac
        .split('.')
        .next()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    // Days since 1970-01-01 (Howard Hinnant's days_from_civil).
    let (y, m) = if month <= 2 {
        (year - 1, month + 9)
    } else {
        (year, month - 3)
    };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = (days * 86400) + hour * 3600 + minute * 60 + second;
    Some(secs * 1000)
}

fn antigravity_cache_path() -> Result<PathBuf, ProviderError> {
    Ok(data_dir()?.join("antigravity-token.json"))
}

fn load_antigravity_cached(path: &Path) -> Option<AntigravityTokens> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn refresh_antigravity_tokens(
    tokens: &AntigravityTokens,
) -> Result<AntigravityTokens, ProviderError> {
    let candidates: Vec<(&str, &str)> = if !tokens.client_id.is_empty() {
        vec![(tokens.client_id.as_str(), tokens.client_secret.as_str())]
    } else {
        ANTIGRAVITY_OAUTH_CLIENTS.to_vec()
    };

    let agent = http_agent(DEFAULT_HTTP_CONNECT_SECS, 30);
    for (client_id, client_secret) in candidates {
        let body = format!(
            "grant_type=refresh_token&refresh_token={}&client_id={}&client_secret={}",
            tokens.refresh_token, client_id, client_secret
        );
        let response = match agent
            .post("https://oauth2.googleapis.com/token")
            .set("content-type", "application/x-www-form-urlencoded")
            .send_string(&body)
        {
            Ok(response) => response,
            Err(_) => continue,
        };
        let payload: Value = match response.into_json() {
            Ok(payload) => payload,
            Err(_) => continue,
        };
        let access_token = payload
            .get("access_token")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if access_token.is_empty() {
            continue;
        }
        let expires_in = payload
            .get("expires_in")
            .and_then(Value::as_i64)
            .unwrap_or(3600);
        return Ok(AntigravityTokens {
            access_token,
            refresh_token: payload
                .get("refresh_token")
                .and_then(Value::as_str)
                .unwrap_or(&tokens.refresh_token)
                .to_owned(),
            expires_at_ms: now_ms() + expires_in * 1000,
            client_id: client_id.to_owned(),
            client_secret: client_secret.to_owned(),
        });
    }

    Err(ProviderError::CredentialParse(
        "antigravity token refresh failed for all known clients; run `agy auth login`".to_owned(),
    ))
}

/// Chooses between the dingo refresh cache and the keychain entry. A keychain token
/// from a different refresh token is a new login and wins; otherwise the later expiry wins.
fn pick_antigravity_tokens(
    cached: Option<AntigravityTokens>,
    keychain: Option<AntigravityTokens>,
) -> Option<AntigravityTokens> {
    match (cached, keychain) {
        (Some(cache), Some(key)) => {
            let new_login =
                !key.refresh_token.is_empty() && key.refresh_token != cache.refresh_token;
            if new_login || key.expires_at_ms >= cache.expires_at_ms {
                Some(key)
            } else {
                Some(cache)
            }
        }
        (cache, key) => key.or(cache),
    }
}

/// Resolves the Antigravity bearer token from env, dingo cache, or the `agy` keychain entry.
pub fn resolve_antigravity_token() -> Result<String, ProviderError> {
    if let Some(token) = env::var("ANTIGRAVITY_ACCESS_TOKEN")
        .ok()
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())
    {
        return Ok(token);
    }

    let _lock = ANTIGRAVITY_REFRESH_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let cache_path = antigravity_cache_path()?;
    let cached = load_antigravity_cached(&cache_path);
    // Always consult the keychain so a fresh Antigravity login replaces an old cached token.
    let keychain = match read_keychain("gemini", Some("antigravity")) {
        Ok(raw) => match parse_agy_keychain_payload(&raw) {
            Ok(tokens) => Some(tokens),
            Err(err) if cached.is_none() => return Err(err),
            Err(_) => None,
        },
        Err(err) if cached.is_none() => return Err(err),
        Err(_) => None,
    };

    let mut tokens =
        pick_antigravity_tokens(cached, keychain).ok_or(ProviderError::ClaudeCredentialsMissing)?;
    if tokens.access_token.is_empty() {
        return Err(ProviderError::CredentialParse(
            "no access_token found; run `agy auth login`".to_owned(),
        ));
    }

    if tokens.expires_at_ms - now_ms() < TOKEN_EXPIRY_MARGIN_MS && !tokens.refresh_token.is_empty()
    {
        tokens = refresh_antigravity_tokens(&tokens)?;
        let _ = store_antigravity_cached(&cache_path, &tokens);
    }

    Ok(tokens.access_token)
}

/// Parses an HTTP `Retry-After` header value (in seconds) into a [`Duration`].
pub fn parse_retry_after_header(value: &str) -> Option<Duration> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(secs) = trimmed.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    trimmed
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(Duration::from_secs_f64)
}

/// Classifies an HTTP status code + optional `Retry-After` header into [`AdapterError`].
pub fn classify_http_status(
    status: u16,
    retry_after_header: Option<&str>,
    body: &str,
) -> AdapterError {
    let trimmed = body.trim();
    match status {
        429 => AdapterError::RateLimited {
            retry_after: retry_after_header.and_then(parse_retry_after_header),
            message: if trimmed.is_empty() {
                "HTTP 429 Too Many Requests".to_owned()
            } else {
                format!("HTTP 429: {trimmed}")
            },
        },
        500 | 502 | 503 | 504 | 529 => AdapterError::Transient(if trimmed.is_empty() {
            format!("HTTP {status}")
        } else {
            format!("HTTP {status}: {trimmed}")
        }),
        _ => AdapterError::ProcessFailed {
            binary: "api".to_owned(),
            exit_code: Some(i32::from(status)),
            stderr: body.to_owned(),
        },
    }
}

fn http_error(err: ureq::Error) -> AdapterError {
    match err {
        ureq::Error::Status(code, resp) => {
            let retry_after = resp.header("retry-after").map(ToOwned::to_owned);
            let body = resp.into_string().unwrap_or_default();
            classify_http_status(code, retry_after.as_deref(), &body)
        }
        ureq::Error::Transport(t) => AdapterError::Transient(t.to_string()),
    }
}

/// Truncates a tool output string to at most `max_bytes` on a UTF-8 char boundary.
pub fn truncate_tool_output(output: &str, max_bytes: usize) -> String {
    if output.len() <= max_bytes {
        return output.to_owned();
    }
    let omitted = output.len().saturating_sub(max_bytes);
    let marker = format!("\n...[tool output truncated: {omitted} bytes omitted]...");
    if max_bytes <= marker.len() {
        let mut end = max_bytes.min(output.len());
        while end > 0 && !output.is_char_boundary(end) {
            end -= 1;
        }
        return output[..end].to_owned();
    }
    let budget = max_bytes - marker.len();
    let mut end = budget.min(output.len());
    while end > 0 && !output.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{marker}", &output[..end])
}

/// Maintains a single rolling Anthropic `cache_control: {"type": "ephemeral"}` breakpoint
/// on the last content block of the latest message, removing any earlier message breakpoints.
pub fn apply_sliding_cache_control(messages: &mut [Value]) {
    for msg in messages.iter_mut() {
        if let Some(obj) = msg.as_object_mut() {
            obj.remove("cache_control");
        }
        if let Some(blocks) = msg.get_mut("content").and_then(Value::as_array_mut) {
            for block in blocks.iter_mut() {
                if let Some(obj) = block.as_object_mut() {
                    obj.remove("cache_control");
                }
            }
        }
    }

    let Some(last_msg) = messages.last_mut() else {
        return;
    };
    let Some(content) = last_msg.get_mut("content") else {
        return;
    };
    match content {
        Value::String(text) => {
            let text_owned = std::mem::take(text);
            *content = json!([{
                "type": "text",
                "text": text_owned,
                "cache_control": { "type": "ephemeral" },
            }]);
        }
        Value::Array(blocks) => {
            if let Some(last_obj) = blocks.iter_mut().rev().find_map(Value::as_object_mut) {
                last_obj.insert("cache_control".to_owned(), json!({ "type": "ephemeral" }));
            }
        }
        _ => {}
    }
}

/// Action to take for a Claude Messages API `stop_reason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaudeStopAction {
    Finish,
    ExecuteTools,
    ContinueMaxTokens,
    ContinuePauseTurn,
    Refusal,
}

/// Classifies Claude's `stop_reason` together with whether `tool_use` blocks were returned.
pub fn classify_claude_stop_reason(
    stop_reason: Option<&str>,
    has_tool_uses: bool,
) -> ClaudeStopAction {
    match stop_reason {
        Some("refusal") => ClaudeStopAction::Refusal,
        Some("tool_use") => {
            if has_tool_uses {
                ClaudeStopAction::ExecuteTools
            } else {
                ClaudeStopAction::Finish
            }
        }
        Some("max_tokens") => ClaudeStopAction::ContinueMaxTokens,
        Some("pause_turn") => ClaudeStopAction::ContinuePauseTurn,
        Some("end_turn") | Some("stop_sequence") => {
            if has_tool_uses {
                ClaudeStopAction::ExecuteTools
            } else {
                ClaudeStopAction::Finish
            }
        }
        _ => {
            if has_tool_uses {
                ClaudeStopAction::ExecuteTools
            } else {
                ClaudeStopAction::Finish
            }
        }
    }
}

/// Splits Gemini response `parts` into `(visible_text, thoughts)`.
///
/// Parts marked with `"thought": true` are collected into `thoughts` and excluded from
/// `visible_text` so internal model reasoning never leaks into final assistant output.
pub fn split_gemini_parts(parts: &[Value]) -> (String, String) {
    let mut visible = String::new();
    let mut thoughts = String::new();

    for part in parts {
        let Some(text) = part.get("text").and_then(Value::as_str) else {
            continue;
        };
        if text.is_empty() {
            continue;
        }
        let is_thought = part.get("thought") == Some(&Value::Bool(true));
        let target = if is_thought {
            &mut thoughts
        } else {
            &mut visible
        };
        if !target.is_empty() {
            target.push('\n');
        }
        target.push_str(text);
    }

    (visible, thoughts)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ApiSessionHistory {
    provider: String,
    messages: Vec<Value>,
}

fn validate_session_id(session_id: &str) -> Option<&str> {
    let trimmed = session_id.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return None;
    }
    if trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        Some(trimmed)
    } else {
        None
    }
}

fn api_sessions_dir(override_dir: Option<&Path>) -> Option<PathBuf> {
    if let Some(dir) = override_dir {
        return Some(dir.to_path_buf());
    }
    if let Some(ctx) = crate::tools::current_run_context() {
        return Some(ctx.data_dir.join("api_sessions"));
    }
    data_dir().ok().map(|d| d.join("api_sessions"))
}

/// Saves serialized API conversation history under `<sessions_dir>/<session_id>.json` with `0600` perms.
pub fn save_api_session_history(
    sessions_dir: &Path,
    session_id: &str,
    provider: &str,
    messages: &[Value],
) -> Result<(), ProviderError> {
    let Some(valid_id) = validate_session_id(session_id) else {
        return Err(ProviderError::CredentialParse(format!(
            "invalid api session id '{session_id}'"
        )));
    };
    let payload = ApiSessionHistory {
        provider: provider.to_owned(),
        messages: messages.to_vec(),
    };
    let json = serde_json::to_string(&payload)
        .map_err(|e| ProviderError::CredentialParse(e.to_string()))?;
    let path = sessions_dir.join(format!("{valid_id}.json"));
    write_secret_file_atomic(&path, &json)?;
    Ok(())
}

/// Loads previously persisted API conversation history for `session_id` if provider matches.
pub fn load_api_session_history(
    sessions_dir: &Path,
    session_id: &str,
    expected_provider: &str,
) -> Option<Vec<Value>> {
    let valid_id = validate_session_id(session_id)?;
    let path = sessions_dir.join(format!("{valid_id}.json"));
    let raw = fs::read_to_string(path).ok()?;
    let parsed: ApiSessionHistory = serde_json::from_str(&raw).ok()?;
    if parsed.provider != expected_provider {
        return None;
    }
    Some(parsed.messages)
}

/// Claude 5 and later think even when the request has no `thinking` config, so sending the
/// adaptive config only makes the summary readable. On older models it would turn thinking on.
fn claude_thinks_by_default(model: &str) -> bool {
    model
        .strip_prefix("claude-")
        .and_then(|rest| rest.split_once('-'))
        .filter(|(family, _)| family.bytes().all(|b| b.is_ascii_alphabetic()))
        .and_then(|(_, version)| version.split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|major| major.parse::<u32>().ok())
        .is_some_and(|major| major >= 5)
}

fn is_cancelled() -> bool {
    crate::tools::current_run_context()
        .and_then(|ctx| ctx.cancel_flag)
        .is_some_and(|flag| flag.load(Ordering::Relaxed))
}

/// Adapter that drives Anthropic Messages API with Claude Code subscription OAuth.
pub struct ClaudeOauthAdapter {
    model: String,
    effort: Option<EffortLevel>,
    /// When `true`, authenticates directly with `ANTHROPIC_API_KEY` (`x-api-key`) instead
    /// of Claude Code subscription OAuth (`CliKind::Anthropic`).
    api_key_mode: bool,
    tokens_override: Option<StoredTokens>,
    base_url_override: Option<String>,
    http_connect_secs: u64,
    http_read_secs: u64,
    session_dir_override: Option<PathBuf>,
    persist_sessions: bool,
}

impl ClaudeOauthAdapter {
    pub fn new() -> Self {
        Self::with_model(None)
    }

    pub fn with_model(model: Option<String>) -> Self {
        let resolved_model = model
            .map(|m| m.trim().to_owned())
            .filter(|m| !m.is_empty())
            .or_else(|| {
                env::var("DINGO_CLAUDE_MODEL")
                    .ok()
                    .map(|m| m.trim().to_owned())
                    .filter(|m| !m.is_empty())
            })
            .unwrap_or_else(|| DEFAULT_CLAUDE_MODEL.to_owned());
        Self {
            model: resolved_model,
            effort: None,
            api_key_mode: false,
            tokens_override: None,
            base_url_override: None,
            http_connect_secs: DEFAULT_HTTP_CONNECT_SECS,
            http_read_secs: DEFAULT_HTTP_READ_SECS,
            session_dir_override: None,
            persist_sessions: true,
        }
    }

    /// Creates an adapter backed directly by `ANTHROPIC_API_KEY` (`CliKind::Anthropic`)
    /// without requiring Claude Code subscription OAuth credentials.
    pub fn with_api_key_model(model: Option<String>) -> Self {
        let mut adapter = Self::with_model(model);
        adapter.api_key_mode = true;
        adapter
    }

    /// Sets the reasoning effort, sent as `output_config.effort` (`None` = model default).
    pub fn with_effort(mut self, effort: Option<EffortLevel>) -> Self {
        self.effort = effort;
        self
    }

    pub fn with_timeouts(mut self, connect_secs: u64, read_secs: u64) -> Self {
        self.http_connect_secs = connect_secs.max(1);
        self.http_read_secs = read_secs.max(1);
        self
    }

    pub fn with_session_dir(mut self, dir: PathBuf) -> Self {
        self.session_dir_override = Some(dir);
        self.persist_sessions = true;
        self
    }

    pub fn with_test_setup(tokens: StoredTokens, base_url: String, model: String) -> Self {
        Self {
            model,
            effort: None,
            api_key_mode: false,
            tokens_override: Some(tokens),
            base_url_override: Some(base_url),
            http_connect_secs: DEFAULT_HTTP_CONNECT_SECS,
            http_read_secs: DEFAULT_HTTP_READ_SECS,
            session_dir_override: None,
            persist_sessions: false,
        }
    }

    fn call_api(&self, system: &[Value], messages: &[Value]) -> Result<Value, AdapterError> {
        let base_url = self
            .base_url_override
            .clone()
            .unwrap_or_else(|| "https://api.anthropic.com".to_owned());

        let mut tools = anthropic_tool_schemas();
        if let Some(last_tool) = tools.last_mut().and_then(Value::as_object_mut) {
            last_tool.insert("cache_control".to_owned(), json!({ "type": "ephemeral" }));
        }

        let mut body = json!({
            "model": self.model,
            "max_tokens": 8192,
            "system": system,
            "messages": messages,
            "tools": tools,
        });
        if !self.api_key_mode {
            body["metadata"] = json!({
                "user_id": CLAUDE_METADATA_USER_ID,
            });
        }
        if let Some(level) = crate::adapter::effort_cli_arg(self.effort) {
            body["output_config"] = json!({ "effort": level });
        }
        if claude_thinks_by_default(&self.model) {
            body["thinking"] = json!({ "type": "adaptive", "display": "summarized" });
        }

        let agent = http_agent(self.http_connect_secs, self.http_read_secs);
        let response = if self.api_key_mode {
            let api_key = env::var("ANTHROPIC_API_KEY")
                .ok()
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
                .ok_or_else(|| AdapterError::ProcessFailed {
                    binary: "anthropic".to_owned(),
                    exit_code: None,
                    stderr: "missing API key: set environment variable ANTHROPIC_API_KEY"
                        .to_owned(),
                })?;
            let url = format!("{base_url}/v1/messages");
            agent
                .post(&url)
                .set("x-api-key", &api_key)
                .set("anthropic-version", CLAUDE_API_VERSION)
                .set("content-type", "application/json")
                .send_json(body)
                .map_err(http_error)?
        } else {
            let tokens = match &self.tokens_override {
                Some(tokens) => tokens.clone(),
                None => resolve_claude_tokens().map_err(|e| AdapterError::ProcessFailed {
                    binary: "claude-oauth".to_owned(),
                    exit_code: None,
                    stderr: e.to_string(),
                })?,
            };
            let url = format!("{base_url}/v1/messages?beta=true");
            agent
                .post(&url)
                .set("authorization", &format!("Bearer {}", tokens.access_token))
                .set("anthropic-version", CLAUDE_API_VERSION)
                .set("anthropic-beta", CLAUDE_OAUTH_BETA)
                .set("user-agent", CLAUDE_CLI_USER_AGENT)
                .set("x-app", "cli")
                .set("content-type", "application/json")
                .send_json(body)
                .map_err(http_error)?
        };

        let payload: Value = response.into_json().map_err(|e| {
            AdapterError::Io(std::io::Error::other(format!("bad JSON from API: {e}")))
        })?;
        Ok(payload)
    }

    fn persist_history(&self, session_id: &str, messages: &[Value]) {
        if !self.persist_sessions {
            return;
        }
        if let Some(dir) = api_sessions_dir(self.session_dir_override.as_deref()) {
            let _ = save_api_session_history(&dir, session_id, "claude-oauth", messages);
        }
    }
}

impl Default for ClaudeOauthAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl CliAdapter for ClaudeOauthAdapter {
    fn kind(&self) -> CliKind {
        if self.api_key_mode {
            CliKind::Anthropic
        } else {
            CliKind::ClaudeOauth
        }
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
        if is_cancelled() {
            return Err(AdapterError::Cancelled);
        }

        let mut system = HARNESS_SYSTEM_PROMPT.to_owned();
        if let Some(instructions) = request
            .role_instructions
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            system.push_str("\n\nRole instructions:\n");
            system.push_str(instructions);
        }
        // Keep total cache_control breakpoints <= 4:
        // 1 on system prompt, 1 on last tool schema, 1 sliding on latest message.
        let system_blocks = vec![
            json!({
                "type": "text",
                "text": CLAUDE_BILLING_SYSTEM_BLOCK,
            }),
            json!({
                "type": "text",
                "text": system,
                "cache_control": { "type": "ephemeral" },
            }),
        ];

        let session_id = resume_session_id
            .and_then(validate_session_id)
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("api-{}", Uuid::new_v4()));

        let mut messages: Vec<Value> = if resume_session_id.is_some() {
            api_sessions_dir(self.session_dir_override.as_deref())
                .and_then(|dir| load_api_session_history(&dir, &session_id, "claude-oauth"))
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        // Avoid two consecutive user turns if a prior session ended mid-turn.
        if messages
            .last()
            .and_then(|m| m.get("role"))
            .and_then(Value::as_str)
            == Some("user")
        {
            messages.pop();
        }
        messages.push(json!({
            "role": "user",
            "content": request.prompt,
        }));

        let mut final_text = String::new();
        let mut max_tokens_continuations = 0usize;

        on_event(AgentEvent::Started {
            cli: CliKind::ClaudeOauth,
            model: Some(self.model.clone()),
            session_id: Some(session_id.clone()),
        });

        let max_turns = max_tool_turns();
        for _turn in 0..max_turns {
            if is_cancelled() {
                return Err(AdapterError::Cancelled);
            }

            apply_sliding_cache_control(&mut messages);
            let response = self.call_api(&system_blocks, &messages)?;
            if let Some(err_type) = response.get("type").and_then(Value::as_str) {
                if err_type == "error" {
                    let api_err_type = response
                        .pointer("/error/type")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    return Err(match api_err_type {
                        "rate_limit_error" => AdapterError::RateLimited {
                            retry_after: None,
                            message: response.to_string(),
                        },
                        "overloaded_error" | "api_error" => {
                            AdapterError::Transient(response.to_string())
                        }
                        _ => AdapterError::ProcessFailed {
                            binary: "claude-oauth".to_owned(),
                            exit_code: None,
                            stderr: response.to_string(),
                        },
                    });
                }
            }

            if let Some(usage) = response.get("usage") {
                let input = usage
                    .get("input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let cache_read = usage
                    .get("cache_read_input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let cache_write = usage
                    .get("cache_creation_input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let output = usage
                    .get("output_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                on_event(AgentEvent::Usage {
                    input_tokens: input,
                    output_tokens: output,
                    cache_read_tokens: cache_read,
                    cache_write_tokens: cache_write,
                    cumulative: false,
                });
            }

            let content = response
                .get("content")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();

            let mut tool_uses: Vec<(String, String, Value)> = Vec::new();
            for block in &content {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(text) = block.get("text").and_then(Value::as_str) {
                            on_event(AgentEvent::TextDelta {
                                text: format!("{text}\n"),
                            });
                            final_text.push_str(text);
                            final_text.push('\n');
                        }
                    }
                    Some("thinking" | "redacted_thinking") => {
                        on_event(crate::adapter::claude_thinking_event(block));
                    }
                    Some("tool_use") => {
                        let id = block
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or("tool")
                            .to_owned();
                        let name = block
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("tool")
                            .to_owned();
                        let input = block.get("input").cloned().unwrap_or(json!({}));
                        on_event(AgentEvent::ToolCall {
                            name: name.clone(),
                            input: input.clone(),
                        });
                        tool_uses.push((id, name, input));
                    }
                    _ => {}
                }
            }

            let stop_reason = response.get("stop_reason").and_then(Value::as_str);
            match classify_claude_stop_reason(stop_reason, !tool_uses.is_empty()) {
                ClaudeStopAction::Refusal => {
                    return Err(AdapterError::ExecutionFailed(
                        "Model refused the request".to_owned(),
                    ));
                }
                ClaudeStopAction::Finish => {
                    if !content.is_empty() {
                        messages.push(json!({ "role": "assistant", "content": content }));
                    }
                    self.persist_history(&session_id, &messages);
                    on_event(AgentEvent::Completed {
                        summary: Some(final_text.trim().to_owned()),
                    });
                    return Ok(());
                }
                ClaudeStopAction::ContinueMaxTokens => {
                    if !content.is_empty() {
                        messages.push(json!({ "role": "assistant", "content": content }));
                    }
                    if max_tokens_continuations < MAX_MAX_TOKENS_CONTINUATIONS {
                        max_tokens_continuations += 1;
                        messages.push(json!({
                            "role": "user",
                            "content": "Continue from where you left off.",
                        }));
                        continue;
                    }
                    self.persist_history(&session_id, &messages);
                    on_event(AgentEvent::Completed {
                        summary: Some(final_text.trim().to_owned()),
                    });
                    return Ok(());
                }
                ClaudeStopAction::ContinuePauseTurn => {
                    if !content.is_empty() {
                        messages.push(json!({ "role": "assistant", "content": content }));
                    }
                    messages.push(json!({
                        "role": "user",
                        "content": "Continue.",
                    }));
                    continue;
                }
                ClaudeStopAction::ExecuteTools => {
                    let mut results = Vec::with_capacity(tool_uses.len());
                    for (id, name, input) in &tool_uses {
                        if is_cancelled() {
                            return Err(AdapterError::Cancelled);
                        }
                        let tool_output = execute_tool(&request.working_dir, name, input);
                        on_event(AgentEvent::ToolResult {
                            name: name.clone(),
                            output: tool_output.output.clone(),
                            is_error: tool_output.is_error,
                        });
                        let clipped_output =
                            truncate_tool_output(&tool_output.output, MAX_TOOL_OUTPUT_BYTES);
                        results.push(json!({
                            "type": "tool_result",
                            "tool_use_id": id,
                            "content": clipped_output,
                            "is_error": tool_output.is_error,
                        }));
                    }

                    messages.push(json!({ "role": "assistant", "content": content }));
                    messages.push(json!({ "role": "user", "content": results }));
                }
            }
        }

        on_event(AgentEvent::Failed {
            message: format!(
                "tool loop exceeded {max_turns} turns (raise [defaults].max_tool_calls to allow more)"
            ),
        });
        Ok(())
    }
}

/// Adapter that drives Google's Cloud Code (Antigravity) endpoint with subscription OAuth.
pub struct AntigravityAdapter {
    model: String,
    effort: Option<EffortLevel>,
    token_override: Option<String>,
    base_url_override: Option<String>,
    http_connect_secs: u64,
    http_read_secs: u64,
    project_id_override: Option<String>,
    discover_project: bool,
    session_dir_override: Option<PathBuf>,
    persist_sessions: bool,
}

impl AntigravityAdapter {
    pub fn new() -> Self {
        Self::with_model(None)
    }

    pub fn with_model(model: Option<String>) -> Self {
        let resolved_model = model
            .map(|m| normalize_model_id(&m))
            .filter(|m| !m.is_empty())
            .or_else(|| {
                env::var("DINGO_ANTIGRAVITY_MODEL")
                    .ok()
                    .map(|m| normalize_model_id(&m))
                    .filter(|m| !m.is_empty())
            })
            .unwrap_or_default();
        Self {
            model: resolved_model,
            effort: None,
            token_override: None,
            base_url_override: None,
            http_connect_secs: DEFAULT_HTTP_CONNECT_SECS,
            http_read_secs: DEFAULT_HTTP_READ_SECS,
            project_id_override: None,
            discover_project: true,
            session_dir_override: None,
            persist_sessions: true,
        }
    }

    /// Sets the configured reasoning effort, sent as Gemini `thinkingLevel` (`None` = model default).
    pub fn with_effort(mut self, effort: Option<EffortLevel>) -> Self {
        self.effort = effort;
        self
    }

    pub fn with_timeouts(mut self, connect_secs: u64, read_secs: u64) -> Self {
        self.http_connect_secs = connect_secs.max(1);
        self.http_read_secs = read_secs.max(1);
        self
    }

    pub fn with_project_discovery(mut self, enabled: bool) -> Self {
        self.discover_project = enabled;
        self
    }

    pub fn with_project_id(mut self, project_id: Option<String>) -> Self {
        self.project_id_override = project_id
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        self
    }

    pub fn with_session_dir(mut self, dir: PathBuf) -> Self {
        self.session_dir_override = Some(dir);
        self.persist_sessions = true;
        self
    }

    pub fn with_test_setup(token: String, base_url: String, model: String) -> Self {
        Self {
            model: normalize_model_id(&model),
            effort: None,
            token_override: Some(token),
            base_url_override: Some(base_url),
            http_connect_secs: DEFAULT_HTTP_CONNECT_SECS,
            http_read_secs: DEFAULT_HTTP_READ_SECS,
            project_id_override: None,
            discover_project: false,
            session_dir_override: None,
            persist_sessions: false,
        }
    }

    fn token(&self) -> Result<String, AdapterError> {
        if let Some(token) = &self.token_override {
            return Ok(token.clone());
        }
        resolve_antigravity_token().map_err(|e| AdapterError::ProcessFailed {
            binary: "antigravity".to_owned(),
            exit_code: None,
            stderr: e.to_string(),
        })
    }

    fn base_url(&self) -> String {
        resolve_base_url(self.base_url_override.as_deref())
    }

    fn resolve_project_id(
        &self,
        agent: &ureq::Agent,
        base_url: &str,
        token: &str,
    ) -> Option<String> {
        if self.project_id_override.is_some() {
            return self.project_id_override.clone();
        }
        if !self.discover_project {
            return None;
        }
        discover_project_id(agent, base_url, token)
    }

    fn discover_model(
        &self,
        agent: &ureq::Agent,
        base_url: &str,
        token: &str,
        project_id: Option<&str>,
    ) -> Result<String, AdapterError> {
        if !self.model.is_empty() {
            return Ok(self.model.clone());
        }
        let payload = fetch_available_models(agent, base_url, token, project_id)
            .map_err(|e| http_error(*e))?;
        Ok(select_default_model(&payload))
    }

    #[allow(clippy::too_many_arguments)]
    fn call_api(
        &self,
        agent: &ureq::Agent,
        base_url: &str,
        token: &str,
        model: &str,
        project_id: Option<&str>,
        system: &str,
        contents: &[Value],
    ) -> Result<Value, AdapterError> {
        let url = format!(
            "{}/v1internal:generateContent",
            base_url.trim_end_matches('/')
        );
        let thinking_level =
            crate::adapter::effort_cli_arg(self.effort).and_then(gemini_thinking_level);
        let body = build_generate_content_payload_with_thinking(
            model,
            project_id,
            system,
            contents,
            Value::Array(gemini_tool_schemas()),
            thinking_level,
        );

        let response = apply_common_headers(agent.post(&url), token)
            .send_json(body)
            .map_err(http_error)?;

        let payload: Value = response.into_json().map_err(|e| {
            AdapterError::Io(std::io::Error::other(format!("bad JSON from API: {e}")))
        })?;
        Ok(payload)
    }

    fn persist_history(&self, session_id: &str, contents: &[Value]) {
        if !self.persist_sessions {
            return;
        }
        if let Some(dir) = api_sessions_dir(self.session_dir_override.as_deref()) {
            let _ = save_api_session_history(&dir, session_id, "antigravity", contents);
        }
    }
}

impl Default for AntigravityAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl CliAdapter for AntigravityAdapter {
    fn kind(&self) -> CliKind {
        CliKind::Antigravity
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
        if is_cancelled() {
            return Err(AdapterError::Cancelled);
        }

        let token = self.token()?;
        let base_url = self.base_url();
        let agent = http_agent(self.http_connect_secs, self.http_read_secs);
        let project_id = self.resolve_project_id(&agent, &base_url, &token);
        let model = self.discover_model(&agent, &base_url, &token, project_id.as_deref())?;

        let mut system = HARNESS_SYSTEM_PROMPT.to_owned();
        if let Some(instructions) = request
            .role_instructions
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            system.push_str("\n\nRole instructions:\n");
            system.push_str(instructions);
        }

        let session_id = resume_session_id
            .and_then(validate_session_id)
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("api-{}", Uuid::new_v4()));

        let mut contents: Vec<Value> = if resume_session_id.is_some() {
            api_sessions_dir(self.session_dir_override.as_deref())
                .and_then(|dir| load_api_session_history(&dir, &session_id, "antigravity"))
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        if contents
            .last()
            .and_then(|m| m.get("role"))
            .and_then(Value::as_str)
            == Some("user")
        {
            contents.pop();
        }
        contents.push(json!({
            "role": "user",
            "parts": [{ "text": request.prompt }],
        }));

        let mut final_text = String::new();
        on_event(AgentEvent::Started {
            cli: CliKind::Antigravity,
            model: Some(model.clone()),
            session_id: Some(session_id.clone()),
        });

        let max_turns = max_tool_turns();
        for _turn in 0..max_turns {
            if is_cancelled() {
                return Err(AdapterError::Cancelled);
            }

            let response = self.call_api(
                &agent,
                &base_url,
                &token,
                &model,
                project_id.as_deref(),
                &system,
                &contents,
            )?;

            if let Some(err_obj) = response.get("error") {
                let message = err_obj
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("antigravity API error")
                    .to_owned();
                let code = err_obj.get("code").and_then(Value::as_u64).unwrap_or(0);
                let status_str = err_obj.get("status").and_then(Value::as_str).unwrap_or("");
                if code == 429 || status_str.eq_ignore_ascii_case("RESOURCE_EXHAUSTED") {
                    return Err(AdapterError::RateLimited {
                        retry_after: None,
                        message,
                    });
                }
                if matches!(code, 500 | 502 | 503 | 504)
                    || status_str.eq_ignore_ascii_case("UNAVAILABLE")
                    || status_str.eq_ignore_ascii_case("INTERNAL")
                {
                    return Err(AdapterError::Transient(message));
                }
                return Err(AdapterError::ProcessFailed {
                    binary: "antigravity".to_owned(),
                    exit_code: (code > 0).then_some(code as i32),
                    stderr: message,
                });
            }

            let mut thought_tokens = 0;
            if let Some(usage) = response
                .pointer("/response/usageMetadata")
                .or_else(|| response.get("usageMetadata"))
            {
                let input = usage
                    .get("promptTokenCount")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let cache_read = usage
                    .get("cachedContentTokenCount")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                thought_tokens = usage
                    .get("thoughtsTokenCount")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let output = usage
                    .get("candidatesTokenCount")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    + thought_tokens;
                on_event(AgentEvent::Usage {
                    // promptTokenCount includes cache hits. Dingo tracks them separately.
                    input_tokens: input.saturating_sub(cache_read),
                    output_tokens: output,
                    cache_read_tokens: cache_read,
                    cache_write_tokens: 0,
                    cumulative: false,
                });
            }

            let parts = response
                .pointer("/response/candidates/0/content/parts")
                .or_else(|| response.pointer("/candidates/0/content/parts"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();

            let (visible_text, thoughts) = split_gemini_parts(&parts);
            let thoughts = thoughts.trim();
            if !thoughts.is_empty() || thought_tokens > 0 {
                on_event(AgentEvent::Thinking {
                    text: thoughts.to_owned(),
                });
            }
            if !visible_text.is_empty() {
                on_event(AgentEvent::TextDelta {
                    text: format!("{visible_text}\n"),
                });
                final_text.push_str(&visible_text);
                final_text.push('\n');
            }

            let mut function_calls: Vec<(String, Value)> = Vec::new();
            for part in &parts {
                if let Some(call) = part.get("functionCall") {
                    let name = call
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("tool")
                        .to_owned();
                    let args = call.get("args").cloned().unwrap_or(json!({}));
                    on_event(AgentEvent::ToolCall {
                        name: name.clone(),
                        input: args.clone(),
                    });
                    function_calls.push((name, args));
                }
            }

            // Preserve the original raw `parts` array verbatim (including `thought` and
            // `thoughtSignature` fields) in model conversation history.
            if !parts.is_empty() {
                contents.push(json!({ "role": "model", "parts": parts }));
            }

            if function_calls.is_empty() {
                self.persist_history(&session_id, &contents);
                on_event(AgentEvent::Completed {
                    summary: Some(final_text.trim().to_owned()),
                });
                return Ok(());
            }

            let mut response_parts = Vec::with_capacity(function_calls.len());
            for (name, args) in &function_calls {
                if is_cancelled() {
                    return Err(AdapterError::Cancelled);
                }
                let tool_output = execute_tool(&request.working_dir, name, args);
                on_event(AgentEvent::ToolResult {
                    name: name.clone(),
                    output: tool_output.output.clone(),
                    is_error: tool_output.is_error,
                });
                let clipped_output =
                    truncate_tool_output(&tool_output.output, MAX_TOOL_OUTPUT_BYTES);
                response_parts.push(json!({
                    "functionResponse": {
                        "name": name,
                        "response": {
                            "output": clipped_output,
                            "isError": tool_output.is_error,
                        },
                    }
                }));
            }
            contents.push(json!({ "role": "user", "parts": response_parts }));
        }

        on_event(AgentEvent::Failed {
            message: format!(
                "tool loop exceeded {max_turns} turns (raise [defaults].max_tool_calls to allow more)"
            ),
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn_ctx(max_tool_calls: u32) -> crate::tools::ToolRunContext {
        crate::tools::ToolRunContext {
            run_id: "turns".to_owned(),
            data_dir: std::env::temp_dir(),
            project_root: std::env::temp_dir(),
            read_only: false,
            max_tool_calls,
            cancel_flag: None,
            permission_policy: Default::default(),
            approval_handler: None,
            actor: crate::actor::ActorContext::user(),
        }
    }

    #[test]
    fn tool_turn_cap_follows_the_tool_call_budget() {
        assert_eq!(max_tool_turns(), FALLBACK_TOOL_TURNS);
        {
            let _g = crate::tools::enter_run_context(turn_ctx(80));
            assert_eq!(max_tool_turns(), 80 + TOOL_TURN_GRACE);
        }
        {
            let _g = crate::tools::enter_run_context(turn_ctx(0));
            assert_eq!(max_tool_turns(), UNLIMITED_BUDGET_TOOL_TURNS);
        }
    }

    #[test]
    fn parse_rfc3339_ms_counts_from_unix_epoch() {
        assert_eq!(parse_rfc3339_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_rfc3339_ms("2000-03-01T00:00:00Z"),
            Some(951_868_800_000)
        );
        assert_eq!(
            parse_rfc3339_ms("2026-12-06T12:10:24Z"),
            Some(1_796_559_024_000)
        );
    }

    fn ag_tokens(access: &str, refresh: &str, expires_at_ms: i64) -> AntigravityTokens {
        AntigravityTokens {
            access_token: access.to_owned(),
            refresh_token: refresh.to_owned(),
            expires_at_ms,
            ..Default::default()
        }
    }

    #[test]
    fn antigravity_keychain_relogin_beats_cache() {
        let cache = ag_tokens("cached", "old-refresh", 2_000);
        let relogin = ag_tokens("fresh", "new-refresh", 1_000);
        let picked = pick_antigravity_tokens(Some(cache.clone()), Some(relogin)).unwrap();
        assert_eq!(picked.access_token, "fresh");

        let stale_keychain = ag_tokens("keychain", "old-refresh", 1_000);
        let picked = pick_antigravity_tokens(Some(cache.clone()), Some(stale_keychain)).unwrap();
        assert_eq!(picked.access_token, "cached");

        assert_eq!(
            pick_antigravity_tokens(Some(cache), None)
                .unwrap()
                .access_token,
            "cached"
        );
        assert!(pick_antigravity_tokens(None, None).is_none());
    }

    #[test]
    fn claude_keychain_fresh_or_rotated_token_beats_cache() {
        let cache = StoredTokens {
            access_token: "cached".to_owned(),
            refresh_token: "old-r".to_owned(),
            expires_at_ms: 2_000,
        };
        let rotated = StoredTokens {
            access_token: "rotated".to_owned(),
            refresh_token: "new-r".to_owned(),
            expires_at_ms: 1_000,
        };
        assert_eq!(
            pick_claude_tokens(Some(cache.clone()), Some(rotated))
                .unwrap()
                .access_token,
            "rotated"
        );
        let stale = StoredTokens {
            access_token: "stale".to_owned(),
            refresh_token: "old-r".to_owned(),
            expires_at_ms: 1_000,
        };
        assert_eq!(
            pick_claude_tokens(Some(cache), Some(stale))
                .unwrap()
                .access_token,
            "cached"
        );
    }

    #[cfg(unix)]
    #[test]
    fn write_secret_file_atomic_sets_0600_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = env::temp_dir().join(format!(
            "dingo-sec-test-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let path = dir.join("token.json");
        write_secret_file_atomic(&path, r#"{"access_token":"secret"}"#).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = fs::remove_dir_all(&dir);
    }
    use std::io::{Read, Write};
    use std::thread;

    /// Per-test scratch directory so tool calls never share state through the global temp dir.
    fn unique_work_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("dingo-adapter-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create work dir");
        dir
    }

    fn read_http_request(socket: &mut std::net::TcpStream) {
        // Bound every mock-server read so a stalled client fails the test instead of hanging it.
        let _ = socket.set_read_timeout(Some(std::time::Duration::from_secs(10)));
        let mut req = Vec::new();
        let mut chunk = [0u8; 4096];
        let mut header_end = None;
        let mut content_length = 0usize;
        while let Ok(n) = socket.read(&mut chunk) {
            if n == 0 {
                break;
            }
            req.extend_from_slice(&chunk[..n]);
            if header_end.is_none() {
                if let Some(pos) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = Some(pos + 4);
                    let headers = String::from_utf8_lossy(&req[..pos]);
                    for line in headers.lines() {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.eq_ignore_ascii_case("content-length") {
                                content_length = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                }
            }
            if let Some(end) = header_end {
                if req.len() >= end + content_length {
                    break;
                }
            }
        }
    }

    /// Spawns a one-shot HTTP server that answers every request with `response_body`.
    fn spawn_mock_server(response_body: &'static str, status_line: &'static str) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let port = listener.local_addr().expect("addr").port();
        thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                read_http_request(&mut stream);
                let response = format!(
                    "HTTP/1.1 {status_line}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{response_body}",
                    response_body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        format!("http://127.0.0.1:{port}")
    }

    #[test]
    fn parses_claude_credentials_wrapper_shape() {
        let raw = r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-x","refreshToken":"sk-ant-ort01-y","expiresAt":9999999999999,"scopes":["user:inference"]}}"#;
        let value: Value = serde_json::from_str(raw).expect("parse");
        let oauth = value.get("claudeAiOauth").cloned().unwrap_or(value);
        let tokens: StoredTokens = serde_json::from_value(oauth).expect("map tokens");
        assert_eq!(tokens.access_token, "sk-ant-oat01-x");
        assert_eq!(tokens.refresh_token, "sk-ant-ort01-y");
    }

    #[test]
    fn claude_adapter_completes_without_tool_calls() {
        let body = r#"{"type":"message","role":"assistant","content":[{"type":"text","text":"All done."}],"usage":{"input_tokens":10,"output_tokens":5,"cache_read_input_tokens":100,"cache_creation_input_tokens":2}}"#;
        let base_url = spawn_mock_server(body, "200 OK");
        let adapter = ClaudeOauthAdapter::with_test_setup(
            StoredTokens {
                access_token: "tok".to_owned(),
                refresh_token: "rtok".to_owned(),
                expires_at_ms: i64::MAX,
            },
            base_url,
            "claude-sonnet-4-5".to_owned(),
        );

        let mut events = Vec::new();
        let result = adapter.run(
            &AdapterRequest {
                prompt: "say done".to_owned(),
                working_dir: unique_work_dir(),
                role_instructions: None,
            },
            &mut |event| events.push(event),
        );
        assert!(result.is_ok());
        assert!(matches!(events[0], AgentEvent::Started { .. }));
        assert!(events.iter().any(|e| matches!(
            e,
            AgentEvent::Usage {
                cache_read_tokens: 100,
                ..
            }
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            AgentEvent::Completed { summary: Some(text) } if text.contains("All done")
        )));
    }

    #[test]
    fn claude_adapter_executes_tools_and_loops() {
        let response1 = r#"{"type":"message","role":"assistant","content":[{"type":"tool_use","id":"t1","name":"bash","input":{"command":"echo hi"}}],"usage":{"input_tokens":10,"output_tokens":5}}"#;
        let response2 = r#"{"type":"message","role":"assistant","content":[{"type":"text","text":"Ran the command."}],"usage":{"input_tokens":10,"output_tokens":5}}"#;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        thread::spawn(move || {
            let mut socket = listener.accept().expect("accept").0;
            read_http_request(&mut socket);
            let _ = socket.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{response1}",
                    response1.len()
                )
                .as_bytes(),
            );
            let _ = socket.flush();
            drop(socket);
            let mut socket2 = listener.accept().expect("accept").0;
            read_http_request(&mut socket2);
            let _ = socket2.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{response2}",
                    response2.len()
                )
                .as_bytes(),
            );
            let _ = socket2.flush();
        });

        let adapter = ClaudeOauthAdapter::with_test_setup(
            StoredTokens {
                access_token: "tok".to_owned(),
                refresh_token: "rtok".to_owned(),
                expires_at_ms: i64::MAX,
            },
            format!("http://127.0.0.1:{port}"),
            "claude-sonnet-4-5".to_owned(),
        );

        let work_dir = unique_work_dir();
        let mut events = Vec::new();
        adapter
            .run(
                &AdapterRequest {
                    prompt: "run echo".to_owned(),
                    working_dir: work_dir,
                    role_instructions: None,
                },
                &mut |event| events.push(event),
            )
            .expect("run");

        assert!(events.iter().any(|e| matches!(
            e,
            AgentEvent::ToolCall { name, .. } if name == "bash"
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            AgentEvent::ToolResult { name, output, is_error: false }
                if name == "bash" && output.contains("hi")
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            AgentEvent::Completed { summary: Some(text) } if text.contains("Ran the command")
        )));
    }

    #[test]
    fn antigravity_adapter_parses_function_call_flow() {
        let models_body = r#"{"models":{"gemini-3.8-flash-tiered":{},"gemini-3.1-flash-lite":{}}}"#;
        let response1 = r#"{"response":{"candidates":[{"content":{"parts":[{"functionCall":{"name":"read","args":{"path":"README.md"}}}]}}],"usageMetadata":{"promptTokenCount":50,"candidatesTokenCount":10}}}"#;
        let response2 = r#"{"response":{"candidates":[{"content":{"parts":[{"text":"Read the file."}]}}],"usageMetadata":{"promptTokenCount":50,"candidatesTokenCount":20,"cachedContentTokenCount":30}}}"#;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        thread::spawn(move || {
            let respond = |socket: &mut std::net::TcpStream, body: &str| {
                read_http_request(socket);
                let _ = socket.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
                let _ = socket.flush();
            };
            let mut s1 = listener.accept().expect("accept").0;
            respond(&mut s1, models_body);
            drop(s1);
            let mut s2 = listener.accept().expect("accept").0;
            respond(&mut s2, response1);
            drop(s2);
            let mut s3 = listener.accept().expect("accept").0;
            respond(&mut s3, response2);
        });

        let adapter = AntigravityAdapter::with_test_setup(
            "agy-token".to_owned(),
            format!("http://127.0.0.1:{port}"),
            String::new(),
        );

        let work_dir = unique_work_dir();
        let mut events = Vec::new();
        adapter
            .run(
                &AdapterRequest {
                    prompt: "read readme".to_owned(),
                    working_dir: work_dir,
                    role_instructions: None,
                },
                &mut |event| events.push(event),
            )
            .expect("run");

        assert!(events.iter().any(|e| matches!(
            e,
            AgentEvent::Started { model: Some(m), .. } if m == "gemini-3.8-flash-tiered"
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            AgentEvent::ToolCall { name, .. } if name == "read"
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            AgentEvent::Usage {
                // 50 prompt tokens, 30 of them cached.
                input_tokens: 20,
                cache_read_tokens: 30,
                ..
            }
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            AgentEvent::Completed { summary: Some(text) } if text.contains("Read the file")
        )));
    }

    #[test]
    fn antigravity_token_from_json_env_style_payload() {
        let value = json!({ "access_token": "abc", "refresh_token": "def" });
        let token = value
            .pointer("/access_token")
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert_eq!(token, "abc");
    }

    #[test]
    fn sliding_cache_control_keeps_only_last_message_breakpoint() {
        let mut messages = vec![
            json!({
                "role": "user",
                "content": [{ "type": "text", "text": "turn 1", "cache_control": { "type": "ephemeral" } }]
            }),
            json!({
                "role": "assistant",
                "content": [{ "type": "text", "text": "reply 1", "cache_control": { "type": "ephemeral" } }]
            }),
            json!({
                "role": "user",
                "content": "turn 2"
            }),
        ];
        apply_sliding_cache_control(&mut messages);

        assert!(messages[0]["content"][0].get("cache_control").is_none());
        assert!(messages[1]["content"][0].get("cache_control").is_none());
        assert_eq!(
            messages[2]["content"][0]["cache_control"],
            json!({ "type": "ephemeral" })
        );
        assert_eq!(messages[2]["content"][0]["text"], "turn 2");

        // Append another array-content turn and verify breakpoint moves to the new tail only.
        messages.push(json!({
            "role": "user",
            "content": [
                { "type": "tool_result", "tool_use_id": "t1", "content": "a" },
                { "type": "tool_result", "tool_use_id": "t2", "content": "b" }
            ]
        }));
        apply_sliding_cache_control(&mut messages);
        assert!(messages[2]["content"][0].get("cache_control").is_none());
        assert!(messages[3]["content"][0].get("cache_control").is_none());
        assert_eq!(
            messages[3]["content"][1]["cache_control"],
            json!({ "type": "ephemeral" })
        );
    }

    #[test]
    fn claude_stop_reason_classification_and_tool_truncation() {
        assert_eq!(
            classify_claude_stop_reason(Some("end_turn"), false),
            ClaudeStopAction::Finish
        );
        assert_eq!(
            classify_claude_stop_reason(Some("stop_sequence"), false),
            ClaudeStopAction::Finish
        );
        assert_eq!(
            classify_claude_stop_reason(Some("tool_use"), true),
            ClaudeStopAction::ExecuteTools
        );
        assert_eq!(
            classify_claude_stop_reason(Some("max_tokens"), false),
            ClaudeStopAction::ContinueMaxTokens
        );
        assert_eq!(
            classify_claude_stop_reason(Some("pause_turn"), false),
            ClaudeStopAction::ContinuePauseTurn
        );
        assert_eq!(
            classify_claude_stop_reason(Some("refusal"), false),
            ClaudeStopAction::Refusal
        );

        let big = "a".repeat(MAX_TOOL_OUTPUT_BYTES + 4096);
        let clipped = truncate_tool_output(&big, MAX_TOOL_OUTPUT_BYTES);
        assert!(clipped.len() <= MAX_TOOL_OUTPUT_BYTES);
        assert!(clipped.contains("truncated"));
        assert_eq!(
            truncate_tool_output("short", MAX_TOOL_OUTPUT_BYTES),
            "short"
        );
    }

    #[test]
    fn claude_adapter_handles_max_tokens_pause_turn_and_refusal() {
        // 1) max_tokens -> auto-continue -> end_turn
        let r1 = r#"{"type":"message","role":"assistant","stop_reason":"max_tokens","content":[{"type":"text","text":"Part 1"}],"usage":{"input_tokens":10,"output_tokens":5}}"#;
        let r2 = r#"{"type":"message","role":"assistant","stop_reason":"pause_turn","content":[{"type":"text","text":"Part 2"}],"usage":{"input_tokens":20,"output_tokens":5}}"#;
        let r3 = r#"{"type":"message","role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"Part 3"}],"usage":{"input_tokens":30,"output_tokens":5}}"#;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        thread::spawn(move || {
            for body in [r1, r2, r3] {
                let mut s = listener.accept().expect("accept").0;
                read_http_request(&mut s);
                let _ = s.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
                let _ = s.flush();
            }
        });
        let adapter = ClaudeOauthAdapter::with_test_setup(
            StoredTokens {
                access_token: "tok".to_owned(),
                refresh_token: "rtok".to_owned(),
                expires_at_ms: i64::MAX,
            },
            format!("http://127.0.0.1:{port}"),
            "claude-sonnet-4-5".to_owned(),
        );
        let mut events = Vec::new();
        adapter
            .run(
                &AdapterRequest {
                    prompt: "write long output".to_owned(),
                    working_dir: unique_work_dir(),
                    role_instructions: None,
                },
                &mut |e| events.push(e),
            )
            .expect("continue flow");
        assert!(events.iter().any(|e| matches!(
            e,
            AgentEvent::Completed { summary: Some(s) } if s.contains("Part 1") && s.contains("Part 2") && s.contains("Part 3")
        )));

        // 2) refusal -> ExecutionFailed
        let refusal_body = r#"{"type":"message","role":"assistant","stop_reason":"refusal","content":[{"type":"text","text":"Cannot comply"}],"usage":{"input_tokens":10,"output_tokens":2}}"#;
        let base_url = spawn_mock_server(refusal_body, "200 OK");
        let refusal_adapter = ClaudeOauthAdapter::with_test_setup(
            StoredTokens {
                access_token: "tok".to_owned(),
                refresh_token: "rtok".to_owned(),
                expires_at_ms: i64::MAX,
            },
            base_url,
            "claude-sonnet-4-5".to_owned(),
        );
        let err = refusal_adapter
            .run(
                &AdapterRequest {
                    prompt: "bad".to_owned(),
                    working_dir: unique_work_dir(),
                    role_instructions: None,
                },
                &mut |_| {},
            )
            .expect_err("refusal must error");
        assert!(matches!(err, AdapterError::ExecutionFailed(_)));
    }

    #[test]
    fn gemini_thought_separation_and_thought_signature_preservation() {
        let parts = vec![
            json!({ "text": "internal chain of thought", "thought": true }),
            json!({ "text": "Visible answer.", "thoughtSignature": "sig-abc-123" }),
        ];
        let (visible, thoughts) = split_gemini_parts(&parts);
        assert_eq!(visible, "Visible answer.");
        assert_eq!(thoughts, "internal chain of thought");

        // End-to-end check: thought does not leak into TextDelta/Completed, and raw parts with
        // thoughtSignature are preserved verbatim in the subsequent request's contents.
        let response1 = r#"{"response":{"candidates":[{"content":{"parts":[{"text":"secret thinking","thought":true},{"functionCall":{"name":"bash","args":{"command":"echo ok"}},"thoughtSignature":"sig-xyz"}]}}],"usageMetadata":{"promptTokenCount":40,"candidatesTokenCount":10}}}"#;
        let response2 = r#"{"response":{"candidates":[{"content":{"parts":[{"text":"thinking 2","thought":true},{"text":"Final visible reply."}]}}],"usageMetadata":{"promptTokenCount":50,"candidatesTokenCount":12}}}"#;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let captured_req2 = std::sync::Arc::new(Mutex::new(String::new()));
        let captured_clone = std::sync::Arc::clone(&captured_req2);

        thread::spawn(move || {
            let mut s1 = listener.accept().expect("accept").0;
            read_http_request(&mut s1);
            let _ = s1.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{response1}",
                    response1.len()
                )
                .as_bytes(),
            );
            let _ = s1.flush();
            drop(s1);

            let mut s2 = listener.accept().expect("accept").0;
            let mut req_buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut header_end = None;
            let mut content_length = 0usize;
            while let Ok(n) = s2.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                req_buf.extend_from_slice(&chunk[..n]);
                if header_end.is_none() {
                    if let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = Some(pos + 4);
                        let headers = String::from_utf8_lossy(&req_buf[..pos]);
                        for line in headers.lines() {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.eq_ignore_ascii_case("content-length") {
                                    content_length = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                    }
                }
                if let Some(end) = header_end {
                    if req_buf.len() >= end + content_length {
                        break;
                    }
                }
            }
            if let Ok(mut slot) = captured_clone.lock() {
                *slot = String::from_utf8_lossy(&req_buf).into_owned();
            }
            let _ = s2.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{response2}",
                    response2.len()
                )
                .as_bytes(),
            );
            let _ = s2.flush();
        });

        let adapter = AntigravityAdapter::with_test_setup(
            "tok".to_owned(),
            format!("http://127.0.0.1:{port}"),
            "gemini-3.8-flash-tiered".to_owned(),
        )
        .with_project_id(Some("proj-99".to_owned()));

        let mut events = Vec::new();
        adapter
            .run(
                &AdapterRequest {
                    prompt: "check".to_owned(),
                    working_dir: unique_work_dir(),
                    role_instructions: None,
                },
                &mut |e| events.push(e),
            )
            .expect("run");

        let all_text: String = events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::TextDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(all_text.contains("Final visible reply."));
        assert!(!all_text.contains("secret thinking"));
        assert!(!all_text.contains("thinking 2"));
        let thoughts: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::Thinking { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(thoughts, ["secret thinking", "thinking 2"]);
        assert!(events.iter().all(|e| !matches!(
            e,
            AgentEvent::Completed { summary: Some(s) } if s.contains("thinking")
        )));

        let req2_raw = captured_req2.lock().unwrap().clone();
        assert!(req2_raw.contains("\"thoughtSignature\":\"sig-xyz\""));
        assert!(req2_raw.contains("\"project\":\"proj-99\""));
    }

    #[test]
    fn http_429_retry_after_and_transient_classification() {
        let rl = classify_http_status(429, Some("15"), "rate limited");
        assert!(rl.is_retryable());
        assert_eq!(rl.retry_after(), Some(Duration::from_secs(15)));

        let rl_float = classify_http_status(429, Some("2.5"), "rate limited");
        assert_eq!(rl_float.retry_after(), Some(Duration::from_millis(2500)));

        let tr503 = classify_http_status(503, None, "overloaded");
        assert!(tr503.is_retryable());
        assert!(matches!(tr503, AdapterError::Transient(_)));

        let tr529 = classify_http_status(529, None, "overloaded");
        assert!(tr529.is_retryable());
        assert!(matches!(tr529, AdapterError::Transient(_)));

        let err400 = classify_http_status(400, None, "bad request");
        assert!(!err400.is_retryable());
        assert!(matches!(err400, AdapterError::ProcessFailed { .. }));
    }

    #[test]
    fn api_session_history_save_load_and_resume_round_trip() {
        let dir = env::temp_dir().join(format!("dingo-api-sess-{}", Uuid::new_v4()));
        let msgs = vec![
            json!({"role": "user", "content": "first"}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "reply"}]}),
        ];
        save_api_session_history(&dir, "sess_1", "claude-oauth", &msgs).expect("save history");
        let loaded = load_api_session_history(&dir, "sess_1", "claude-oauth").expect("load");
        assert_eq!(loaded, msgs);
        assert!(load_api_session_history(&dir, "sess_1", "antigravity").is_none());
        assert!(save_api_session_history(&dir, "../evil", "claude-oauth", &msgs).is_err());

        // End-to-end resume test on ClaudeOauthAdapter: second call receives prior messages + delta.
        let r1 = r#"{"type":"message","role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"First reply"}],"usage":{"input_tokens":5,"output_tokens":5}}"#;
        let r2 = r#"{"type":"message","role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"Second reply"}],"usage":{"input_tokens":12,"output_tokens":6}}"#;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let captured_req2 = std::sync::Arc::new(Mutex::new(String::new()));
        let captured_clone = std::sync::Arc::clone(&captured_req2);
        thread::spawn(move || {
            let mut s1 = listener.accept().expect("accept").0;
            read_http_request(&mut s1);
            let _ = s1.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{r1}",
                    r1.len()
                )
                .as_bytes(),
            );
            let _ = s1.flush();
            drop(s1);

            let mut s2 = listener.accept().expect("accept").0;
            let mut req_buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut header_end = None;
            let mut content_length = 0usize;
            while let Ok(n) = s2.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                req_buf.extend_from_slice(&chunk[..n]);
                if header_end.is_none() {
                    if let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = Some(pos + 4);
                        let headers = String::from_utf8_lossy(&req_buf[..pos]);
                        for line in headers.lines() {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.eq_ignore_ascii_case("content-length") {
                                    content_length = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                    }
                }
                if let Some(end) = header_end {
                    if req_buf.len() >= end + content_length {
                        break;
                    }
                }
            }
            if let Ok(mut slot) = captured_clone.lock() {
                *slot = String::from_utf8_lossy(&req_buf).into_owned();
            }
            let _ = s2.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{r2}",
                    r2.len()
                )
                .as_bytes(),
            );
            let _ = s2.flush();
        });

        let adapter = ClaudeOauthAdapter::with_test_setup(
            StoredTokens {
                access_token: "tok".to_owned(),
                refresh_token: "rtok".to_owned(),
                expires_at_ms: i64::MAX,
            },
            format!("http://127.0.0.1:{port}"),
            "claude-sonnet-4-5".to_owned(),
        )
        .with_session_dir(dir.clone());

        let mut events1 = Vec::new();
        adapter
            .run_with_session(
                &AdapterRequest {
                    prompt: "Initial prompt".to_owned(),
                    working_dir: unique_work_dir(),
                    role_instructions: None,
                },
                None,
                &mut |e| events1.push(e),
            )
            .expect("turn 1");

        let sid = events1
            .iter()
            .find_map(|e| match e {
                AgentEvent::Started { session_id, .. } => session_id.clone(),
                _ => None,
            })
            .expect("session_id emitted");

        adapter
            .run_with_session(
                &AdapterRequest {
                    prompt: "Follow-up delta".to_owned(),
                    working_dir: unique_work_dir(),
                    role_instructions: None,
                },
                Some(&sid),
                &mut |_| {},
            )
            .expect("turn 2");

        let req2 = captured_req2.lock().unwrap().clone();
        assert!(req2.contains("Initial prompt"));
        assert!(req2.contains("First reply"));
        assert!(req2.contains("Follow-up delta"));

        let _ = fs::remove_dir_all(&dir);
    }

    /// Answers one request with `body` and hands back the raw request.
    fn answer_once(body: &'static str) -> (String, thread::JoinHandle<String>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        let handle = thread::spawn(move || {
            let mut socket = listener.accept().expect("accept").0;
            socket
                .set_read_timeout(Some(Duration::from_millis(300)))
                .unwrap();
            let mut raw = Vec::new();
            let mut chunk = [0u8; 4096];
            while let Ok(n) = socket.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&chunk[..n]);
            }
            let _ = socket.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            );
            String::from_utf8_lossy(&raw).into_owned()
        });
        (url, handle)
    }

    #[test]
    fn native_claude_reports_thinking_without_mixing_it_into_the_answer() {
        const REPLY: &str = r#"{"content":[{"type":"thinking","thinking":"Check the lock file.","signature":"s"},{"type":"redacted_thinking","data":"x"},{"type":"text","text":"Done."}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":4}}"#;
        for (model, asks_for_summary) in [("claude-opus-5-5", true), ("claude-opus-4-8", false)] {
            let (url, server) = answer_once(REPLY);
            let mut events = Vec::new();
            ClaudeOauthAdapter::with_test_setup(StoredTokens::default(), url, model.to_owned())
                .run(
                    &AdapterRequest {
                        prompt: "go".to_owned(),
                        working_dir: unique_work_dir(),
                        role_instructions: None,
                    },
                    &mut |e| events.push(e),
                )
                .expect("run");
            let request = server.join().expect("server");
            assert_eq!(
                request.contains(r#""display":"summarized""#),
                asks_for_summary,
                "{model}"
            );
            let thinking = |text: &str| AgentEvent::Thinking {
                text: text.to_owned(),
            };
            assert!(events.contains(&thinking("Check the lock file.")));
            assert!(events.contains(&thinking("")));
            assert!(events.contains(&AgentEvent::TextDelta {
                text: "Done.\n".to_owned()
            }));
            assert!(events.contains(&AgentEvent::Completed {
                summary: Some("Done.".to_owned())
            }));
        }
    }

    #[test]
    fn only_models_that_already_think_get_a_thinking_config() {
        for model in [
            "claude-opus-5-6",
            "claude-sonnet-5",
            "claude-haiku-5-5",
            "claude-fable-5-2",
        ] {
            assert!(claude_thinks_by_default(model), "{model}");
        }
        for model in [
            "claude-opus-4-8",
            "claude-sonnet-4-5-20250929",
            "claude-3-7-sonnet-latest",
            "opus",
            "glm-5",
        ] {
            assert!(!claude_thinks_by_default(model), "{model}");
        }
    }

    #[test]
    fn claude_model_list_uses_the_given_credential() {
        let (url, server) = answer_once(r#"{"data":[{"id":"claude-opus-5-6"}]}"#);
        let payload =
            fetch_claude_models_from(&url, &[("x-api-key", "test-key".to_owned())]).expect("list");
        assert_eq!(payload["data"][0]["id"], "claude-opus-5-6");
        let request = server.join().expect("server").to_ascii_lowercase();
        assert!(
            request.starts_with("get /v1/models?limit=1000 "),
            "{request}"
        );
        assert!(request.contains("x-api-key: test-key"));
        assert!(request.contains("anthropic-version: "));
    }
}
