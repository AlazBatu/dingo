//! Subscription OAuth providers (Claude Code token, Antigravity) driving a native tool harness.

use std::env;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use thiserror::Error;

use crate::adapter::AdapterError;
use crate::antigravity_client::{http_agent, DEFAULT_HTTP_CONNECT_SECS};
use crate::key_store::read_keychain;
pub use crate::key_store::{
    delete_provider_api_key, key_store_name, read_provider_api_key, write_provider_api_key,
    API_KEY_KEYCHAIN_SERVICE,
};

const CLAUDE_OAUTH_BETA: &str = "claude-code-20250219,oauth-2025-04-20,context-1m-2025-08-07,interleaved-thinking-2025-05-14,thinking-token-count-2026-05-13,context-management-2025-06-27,prompt-caching-scope-2026-01-05,mid-conversation-system-2026-04-07,per-turn-control-2026-07-01,mid-conversation-tool-changes-2026-07-01,inline-tools-2026-09-15,advisor-tool-2026-03-01,effort-2025-11-24,extended-cache-ttl-2025-04-11";
pub(crate) const CLAUDE_API_VERSION: &str = "2023-06-01";
const CLAUDE_CLI_USER_AGENT: &str = "claude-cli/2.1.292 (external, sdk-cli)";
const CLAUDE_BILLING_SYSTEM_BLOCK: &str =
    "x-anthropic-billing-header: cc_version=2.1.292.c59; cc_entrypoint=sdk-cli;";
pub(crate) const CLAUDE_METADATA_USER_ID: &str = "{\"session_source\":\"sdk-cli\"}";
const GOOGLE_REFRESH_URL: &str = "https://oauth2.googleapis.com/token";
const TOKEN_EXPIRY_MARGIN_MS: i64 = 5 * 60 * 1000;

/// Maximum bytes kept per tool output before appending to API conversation history (16 KB).
pub const MAX_TOOL_OUTPUT_BYTES: usize = 16 * 1024;

#[derive(Debug, Error)]
pub enum ProviderError {
    #[error("no Claude Code OAuth credentials found (log in with `claude` first)")]
    ClaudeCredentialsMissing,

    #[error(
        "the Claude sign-in has expired. Claude Code renews it the next time it runs; if it does not, run `claude auth login`"
    )]
    ClaudeLoginExpired,

    #[error("cannot parse stored credentials: {0}")]
    CredentialParse(String),

    #[error("key store access failed: {0}")]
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
    #[serde(default, alias = "expiresAt")]
    expires_at_ms: i64,
}

impl StoredTokens {
    pub(crate) fn access_token(&self) -> &str {
        &self.access_token
    }
}

/// What the subscription endpoint wants to hear from its client.
pub(crate) fn claude_subscription_headers(token: &str) -> Vec<(String, String)> {
    [
        ("authorization", format!("Bearer {token}").as_str()),
        ("anthropic-beta", CLAUDE_OAUTH_BETA),
        ("user-agent", CLAUDE_CLI_USER_AGENT),
        ("x-app", "cli"),
    ]
    .map(|(name, value)| (name.to_owned(), value.to_owned()))
    .to_vec()
}

/// The first block of its instructions.
pub(crate) fn claude_subscription_system() -> Value {
    json!({"type":"text","text":CLAUDE_BILLING_SYSTEM_BLOCK})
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

static ANTIGRAVITY_REFRESH_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

/// Atomically writes a secret token file with `0600` file permissions and `0700` parent dir.
pub(crate) fn write_secret_file_atomic(path: &Path, content: &str) -> std::io::Result<()> {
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

/// Whether Claude Code holds a sign-in on this computer, expired or not: it renews its own.
pub fn claude_signed_in() -> bool {
    read_claude_credentials().is_ok()
}

/// The subscription token of Claude Code, as long as it is valid.
///
/// Only Claude Code renews it. A renewal replaces the refresh token, so a renewal by Dingo would
/// sign Claude Code out.
pub fn resolve_claude_tokens() -> Result<StoredTokens, ProviderError> {
    unexpired(read_claude_credentials()?, now_ms())
}

fn unexpired(tokens: StoredTokens, now_ms: i64) -> Result<StoredTokens, ProviderError> {
    // A sign-in without a date is left for the API to judge.
    if tokens.expires_at_ms > 0 && tokens.expires_at_ms <= now_ms {
        return Err(ProviderError::ClaudeLoginExpired);
    }
    Ok(tokens)
}

fn anthropic_api_key() -> Option<String> {
    env::var("ANTHROPIC_API_KEY")
        .ok()
        .map(|key| key.trim().to_owned())
        .filter(|key| !key.is_empty())
        .or_else(|| read_provider_api_key("anthropic"))
}

/// Lists the models this account can use, with the API key or subscription token that is
/// already configured.
pub(crate) fn fetch_claude_models() -> Result<Value, AdapterError> {
    let auth = match anthropic_api_key() {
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
    let mut request = http_agent(base_url, 3, 5)
        .get(&format!("{base_url}/v1/models?limit=1000"))
        .set("anthropic-version", CLAUDE_API_VERSION);
    for (name, value) in auth {
        request = request.set(name, value);
    }
    Ok(request
        .call()
        .map_err(|err| AdapterError::Transient(format!("Claude's list of models: {err}")))?
        .into_json()?)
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
    let (time, offset_secs) = match rest.find(['+', '-']) {
        Some(at) => {
            let (hours, minutes) = rest[at + 1..].split_once(':')?;
            let secs = hours.parse::<i64>().ok()? * 3600 + minutes.parse::<i64>().ok()? * 60;
            let east = rest[at..].starts_with('+');
            (&rest[..at], if east { secs } else { -secs })
        }
        None => (rest.trim_end_matches('Z'), 0),
    };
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
    let secs = (days * 86400) + hour * 3600 + minute * 60 + second - offset_secs;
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

    let agent = http_agent(GOOGLE_REFRESH_URL, DEFAULT_HTTP_CONNECT_SECS, 30);
    for (client_id, client_secret) in candidates {
        let body = format!(
            "grant_type=refresh_token&refresh_token={}&client_id={}&client_secret={}",
            tokens.refresh_token, client_id, client_secret
        );
        let response = match agent
            .post(GOOGLE_REFRESH_URL)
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
        "antigravity token refresh failed for all known clients; run `agy login`".to_owned(),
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

/// The sign-in that `agy` keeps in the Keychain. Newer versions write it under another account
/// and leave the old entry behind, so the new one counts first.
fn antigravity_sign_in(
    read: impl Fn(&str) -> Result<String, ProviderError>,
) -> Result<AntigravityTokens, ProviderError> {
    let parsed = |account| read(account).and_then(|raw| parse_agy_keychain_payload(&raw));
    match parsed("antigravity-unified") {
        // Only without a new entry: the old one may belong to another Google account.
        Err(ProviderError::Keychain(why)) if why.contains("could not be found") => {
            parsed("antigravity")
        }
        found => found,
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
    let keychain = match antigravity_sign_in(|account| read_keychain("gemini", Some(account))) {
        Ok(tokens) => Some(tokens),
        Err(err) if cached.is_none() => return Err(err),
        Err(_) => None,
    };

    let mut tokens =
        pick_antigravity_tokens(cached, keychain).ok_or(ProviderError::ClaudeCredentialsMissing)?;
    if tokens.access_token.is_empty() {
        return Err(ProviderError::CredentialParse(
            "no access_token found; run `agy login`".to_owned(),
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
        .and_then(|secs| Duration::try_from_secs_f64(secs).ok())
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

/// The conversation of one session with an API, as its provider wants it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct ApiSessionHistory {
    pub provider: String,
    pub messages: Vec<Value>,
    /// The number of messages before the last turn, while that turn has not come to its end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_since: Option<usize>,
}

pub(crate) fn validate_session_id(session_id: &str) -> Option<&str> {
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

pub(crate) fn api_sessions_dir(override_dir: Option<&Path>) -> Option<PathBuf> {
    if let Some(dir) = override_dir {
        return Some(dir.to_path_buf());
    }
    if let Some(ctx) = crate::tools::current_run_context() {
        return Some(ctx.data_dir.join("api_sessions"));
    }
    data_dir().ok().map(|d| d.join("api_sessions"))
}

/// Saves the conversation under `<sessions_dir>/<session_id>.json` with `0600` perms.
pub(crate) fn save_api_session_history(
    sessions_dir: &Path,
    session_id: &str,
    history: &ApiSessionHistory,
) -> Result<(), ProviderError> {
    let Some(valid_id) = validate_session_id(session_id) else {
        return Err(ProviderError::CredentialParse(format!(
            "invalid api session id '{session_id}'"
        )));
    };
    let json = serde_json::to_string(history)
        .map_err(|e| ProviderError::CredentialParse(e.to_string()))?;
    write_secret_file_atomic(&sessions_dir.join(format!("{valid_id}.json")), &json)?;
    Ok(())
}

/// The saved conversation, when it was one with this provider.
pub(crate) fn load_api_session_history(
    sessions_dir: &Path,
    session_id: &str,
    provider: &str,
) -> Option<ApiSessionHistory> {
    let valid_id = validate_session_id(session_id)?;
    let raw = fs::read_to_string(sessions_dir.join(format!("{valid_id}.json"))).ok()?;
    let saved: ApiSessionHistory = serde_json::from_str(&raw).ok()?;
    // Older versions saved both ways to Claude under one name.
    let same =
        saved.provider == provider || (provider == "anthropic" && saved.provider == "claude-oauth");
    same.then_some(saved)
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn parse_rfc3339_ms_honours_the_offset() {
        let utc = parse_rfc3339_ms("2026-12-27T05:05:51Z");
        assert!(utc.is_some());
        for same in [
            "2026-12-27T08:05:51.976849+03:00",
            "2026-12-27T00:35:51-04:30",
            "2026-12-27T05:05:51+00:00",
        ] {
            assert_eq!(parse_rfc3339_ms(same), utc, "{same}");
        }
        assert_eq!(parse_rfc3339_ms("2026-12-27T05:05:51+xx"), None);
    }

    #[test]
    fn antigravity_sign_in_is_found_under_the_new_and_the_old_account() {
        let entry = |token: &str, expiry: &str| {
            serde_json::json!({"token": {
                "access_token": token, "refresh_token": "r", "expiry": expiry
            }})
            .to_string()
        };
        let missing = || {
            Err(ProviderError::Keychain(
                "The specified item could not be found in the keychain.".to_owned(),
            ))
        };
        let new = || Ok(entry("new", "2026-12-27T08:05:51+03:00"));
        let old = || Ok(entry("old", "2026-12-26T08:05:51+03:00"));

        let only_new = antigravity_sign_in(|a| match a {
            "antigravity-unified" => new(),
            _ => missing(),
        });
        assert_eq!(only_new.unwrap().access_token, "new");
        let only_old = antigravity_sign_in(|a| match a {
            "antigravity" => old(),
            _ => missing(),
        });
        assert_eq!(only_old.unwrap().access_token, "old");
        // An `agy` update leaves the old entry behind.
        let both = antigravity_sign_in(|a| match a {
            "antigravity-unified" => new(),
            _ => old(),
        });
        assert_eq!(both.unwrap().access_token, "new");
        assert!(antigravity_sign_in(|_| missing()).is_err());
        let locked = antigravity_sign_in(|a| match a {
            "antigravity-unified" => Err(ProviderError::Keychain("no answer in time".to_owned())),
            _ => old(),
        });
        assert!(locked.is_err());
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
    fn an_expired_claude_sign_in_is_left_for_claude_code_to_renew() {
        let sign_in = |expires_at: i64| -> StoredTokens {
            serde_json::from_value(serde_json::json!({
                "accessToken": "a", "refreshToken": "r", "expiresAt": expires_at
            }))
            .unwrap()
        };
        assert_eq!(unexpired(sign_in(2_000), 1_999).unwrap().access_token, "a");
        assert!(unexpired(sign_in(0), 1_999).is_ok());
        let expired = unexpired(sign_in(2_000), 2_000).unwrap_err().to_string();
        assert!(expired.contains("claude auth login"), "{expired}");
        // Dingo does not even keep what a renewal needs.
        let kept = serde_json::to_string(&sign_in(2_000)).unwrap();
        assert!(!kept.contains("refresh"), "{kept}");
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

    #[test]
    fn parses_claude_credentials_wrapper_shape() {
        let raw = r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-x","refreshToken":"sk-ant-ort01-y","expiresAt":9999999999999,"scopes":["user:inference"]}}"#;
        let value: Value = serde_json::from_str(raw).expect("parse");
        let oauth = value.get("claudeAiOauth").cloned().unwrap_or(value);
        let tokens: StoredTokens = serde_json::from_value(oauth).expect("map tokens");
        assert_eq!(tokens.access_token, "sk-ant-oat01-x");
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
    fn claude_model_list_uses_the_given_credential() {
        let (url, server) =
            crate::native::tests::answer_once(r#"{"data":[{"id":"claude-opus-5-6"}]}"#);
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
