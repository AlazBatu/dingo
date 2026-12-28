//! Fail-closed notifications and remote messaging bridge.
//!
//! Configuration lives in `.dingo/notify.toml` (project) with an optional
//! `~/.dingo/notify.toml` fallback. Every remote channel is opt-in and fails closed:
//!
//! * An empty Telegram allowlist authorizes nobody, regardless of pairing state.
//! * Disabled channels never touch the network.
//! * Missing tokens, webhooks, or chat IDs produce a per-channel failure instead of an
//!   implicit send, and secret values are never echoed back in reports.
//!
//! Outbound payloads are built as pure values ([`telegram_payload`], [`slack_payload`],
//! [`discord_payload`]) so they can be asserted in tests. macOS notifications use an
//! `osascript` argv invocation ([`macos_notification_command`]): user text is passed as
//! data, never interpolated into a shell command.
//!
//! Pairing connects an unknown Telegram user to the allowlist. A caller issues an
//! 8-character code bound to the requester's user ID ([`PairingStore::issue_code`]) and an
//! operator approves that code within one hour ([`PairingStore::approve_code`]); approval
//! returns the user ID, which the caller appends to `telegram.allowed_user_ids`.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use thiserror::Error;
use uuid::Uuid;

use crate::clock;

/// File name resolved inside `.dingo/` and `~/.dingo/`.
pub const NOTIFY_CONFIG_FILE: &str = "notify.toml";

/// Length of a pairing code, in characters.
pub const PAIRING_CODE_LEN: usize = 8;

/// Pairing codes expire one hour after they are issued.
pub const PAIRING_CODE_TTL_MS: i64 = 60 * 60 * 1_000;

/// Upper bound on simultaneously pending pairing requests (spam guard).
const MAX_PENDING_PAIRINGS: usize = 256;

/// Crockford base32: no `I`, `L`, `O`, or `U`, so codes survive being read aloud.
const CROCKFORD_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

const TELEGRAM_TEXT_LIMIT: usize = 3_500;
const SLACK_TEXT_LIMIT: usize = 3_500;
const DISCORD_TEXT_LIMIT: usize = 1_900;
const MACOS_TITLE_LIMIT: usize = 120;
const MACOS_BODY_LIMIT: usize = 800;

/// AppleScript run handler. User text arrives through `argv`, so no string interpolation
/// (and therefore no AppleScript or shell injection) is possible.
pub const MACOS_NOTIFICATION_SCRIPT: &str = "on run argv\n\
     display notification (item 2 of argv) with title (item 1 of argv)\n\
     end run";

/// Errors returned while loading configuration, pairing users, or delivering a message.
#[derive(Debug, Error)]
pub enum NotifyError {
    #[error("I/O error while accessing notification configuration: {0}")]
    Io(#[from] std::io::Error),

    #[error("failed to parse notification TOML: {0}")]
    Toml(#[from] toml::de::Error),

    #[error("failed to parse notification JSON: {0}")]
    Json(#[from] serde_json::Error),

    #[error("invalid notification configuration: {0}")]
    InvalidConfig(String),

    #[error("telegram API rejected the request: {0}")]
    TelegramApi(String),

    #[error("unknown pairing code")]
    UnknownPairingCode,

    #[error("pairing code expired")]
    PairingCodeExpired,

    #[error("too many pending pairing requests")]
    PairingQueueFull,

    #[error("could not generate a unique pairing code")]
    PairingCodeGeneration,
}

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// Telegram bridge settings from `[telegram]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TelegramConfig {
    /// Opt-in switch. Disabled channels never send.
    pub enabled: bool,
    /// Environment variable name that holds the bot token (never the token itself).
    pub token_env: String,
    /// Destination chat for outbound notifications.
    pub chat_id: Option<i64>,
    /// Fail-closed allowlist: an empty list authorizes nobody.
    pub allowed_user_ids: Vec<i64>,
}

impl Default for TelegramConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            token_env: "DINGO_TELEGRAM_BOT_TOKEN".to_owned(),
            chat_id: None,
            allowed_user_ids: Vec::new(),
        }
    }
}

impl TelegramConfig {
    /// Delegates to [`is_telegram_user_allowed`]; an empty allowlist always returns `false`.
    pub fn is_user_allowed(&self, user_id: i64) -> bool {
        is_telegram_user_allowed(&self.allowed_user_ids, user_id)
    }
}

/// Fail-closed allowlist check for inbound Telegram messages.
///
/// `allowed_user_ids` being empty is treated as "nobody is authorized" rather than
/// "everybody is authorized"; this is the single most important branch in the module.
pub fn is_telegram_user_allowed(allowed_user_ids: &[i64], user_id: i64) -> bool {
    !allowed_user_ids.is_empty() && allowed_user_ids.contains(&user_id)
}

/// Slack incoming-webhook settings from `[slack]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SlackConfig {
    pub enabled: bool,
    /// Environment variable name that holds the webhook URL.
    pub webhook_env: String,
}

impl Default for SlackConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            webhook_env: "DINGO_SLACK_WEBHOOK_URL".to_owned(),
        }
    }
}

/// Discord webhook settings from `[discord]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscordConfig {
    pub enabled: bool,
    /// Environment variable name that holds the webhook URL.
    pub webhook_env: String,
}

impl Default for DiscordConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            webhook_env: "DINGO_DISCORD_WEBHOOK_URL".to_owned(),
        }
    }
}

/// Notification bridge configuration stored in `.dingo/notify.toml` or `~/.dingo/notify.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NotifyConfig {
    /// Local macOS notifications (via `osascript`). Harmless and local, so enabled by default.
    pub macos_enabled: bool,
    pub telegram: TelegramConfig,
    pub slack: SlackConfig,
    pub discord: DiscordConfig,
}

impl Default for NotifyConfig {
    fn default() -> Self {
        Self {
            macos_enabled: true,
            telegram: TelegramConfig::default(),
            slack: SlackConfig::default(),
            discord: DiscordConfig::default(),
        }
    }
}

impl NotifyConfig {
    /// Parses a `notify.toml` string.
    pub fn from_toml_str(input: &str) -> Result<Self, NotifyError> {
        Ok(toml::from_str(input)?)
    }

    /// Loads `<project_dir>/.dingo/notify.toml`, falling back to `<home>/.dingo/notify.toml`.
    pub fn load_from_dir(project_dir: &Path) -> Result<Option<Self>, NotifyError> {
        let home_dir = crate::config::user_home_dir();
        Self::load_from_paths(project_dir, home_dir.as_deref())
    }

    /// Deterministic variant of [`NotifyConfig::load_from_dir`] with an explicit home directory.
    pub fn load_from_paths(
        project_dir: &Path,
        home_dir: Option<&Path>,
    ) -> Result<Option<Self>, NotifyError> {
        let candidates = [
            Some(project_dir.join(".dingo").join(NOTIFY_CONFIG_FILE)),
            home_dir.map(|home| home.join(".dingo").join(NOTIFY_CONFIG_FILE)),
        ];
        for path in candidates.into_iter().flatten() {
            if path.is_file() {
                let raw = fs::read_to_string(&path)?;
                return Ok(Some(Self::from_toml_str(&raw)?));
            }
        }
        Ok(None)
    }

    /// Commented template written to `.dingo/notify.toml` by setup flows.
    pub fn default_toml() -> String {
        r#"# Dingo notification bridge. Every channel is opt-in and fails closed.
macos_enabled = true

[telegram]
enabled = false
token_env = "DINGO_TELEGRAM_BOT_TOKEN"
# chat_id = 123456789
allowed_user_ids = []

[slack]
enabled = false
webhook_env = "DINGO_SLACK_WEBHOOK_URL"

[discord]
enabled = false
webhook_env = "DINGO_DISCORD_WEBHOOK_URL"
"#
        .to_owned()
    }
}

// ---------------------------------------------------------------------------
// Pairing
// ---------------------------------------------------------------------------

/// A pairing request waiting for operator approval.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingPairing {
    pub user_id: i64,
    pub issued_at_ms: i64,
}

/// In-memory pairing-code store.
///
/// Codes are bound to the requesting user at issue time, so approving a code cannot be
/// redirected to a different account. One pending code per user is kept: re-issuing
/// replaces the previous code.
#[derive(Debug, Default)]
pub struct PairingStore {
    pending: BTreeMap<String, PendingPairing>,
}

impl PairingStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Issues an 8-character code for `user_id` using the active clock.
    pub fn issue_code(&mut self, user_id: i64) -> Result<String, NotifyError> {
        self.issue_code_at(user_id, clock::now_ms())
    }

    /// Issues an 8-character code for `user_id` at an explicit instant (tests).
    pub fn issue_code_at(&mut self, user_id: i64, now_ms: i64) -> Result<String, NotifyError> {
        self.purge_expired(now_ms);
        self.pending.retain(|_, pending| pending.user_id != user_id);
        if self.pending.len() >= MAX_PENDING_PAIRINGS {
            return Err(NotifyError::PairingQueueFull);
        }

        for _ in 0..8 {
            let code = pairing_code_from_uuid(Uuid::new_v4());
            if !self.pending.contains_key(&code) {
                self.pending.insert(
                    code.clone(),
                    PendingPairing {
                        user_id,
                        issued_at_ms: now_ms,
                    },
                );
                return Ok(code);
            }
        }
        Err(NotifyError::PairingCodeGeneration)
    }

    /// Approves `code`, returning the user ID it was issued to.
    pub fn approve_code(&mut self, code: &str) -> Result<i64, NotifyError> {
        self.approve_code_at(code, clock::now_ms())
    }

    /// Approves `code` at an explicit instant, enforcing the one-hour TTL.
    pub fn approve_code_at(&mut self, code: &str, now_ms: i64) -> Result<i64, NotifyError> {
        let normalized = normalize_pairing_code(code).ok_or(NotifyError::UnknownPairingCode)?;
        let pending = self
            .pending
            .remove(&normalized)
            .ok_or(NotifyError::UnknownPairingCode)?;
        if is_pairing_expired(&pending, now_ms) {
            return Err(NotifyError::PairingCodeExpired);
        }
        Ok(pending.user_id)
    }

    /// Number of pending (possibly expired, not yet purged) requests.
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// Drops requests older than [`PAIRING_CODE_TTL_MS`].
    pub fn purge_expired(&mut self, now_ms: i64) {
        self.pending
            .retain(|_, pending| !is_pairing_expired(pending, now_ms));
    }
}

fn is_pairing_expired(pending: &PendingPairing, now_ms: i64) -> bool {
    now_ms.saturating_sub(pending.issued_at_ms) >= PAIRING_CODE_TTL_MS
}

fn pairing_code_from_uuid(uuid: Uuid) -> String {
    let mut code = String::with_capacity(PAIRING_CODE_LEN);
    let mut accumulator: u32 = 0;
    let mut bits: u32 = 0;
    for &byte in uuid.as_bytes() {
        accumulator = (accumulator << 8) | u32::from(byte);
        bits += 8;
        while bits >= 5 && code.len() < PAIRING_CODE_LEN {
            let shift = bits - 5;
            let index = ((accumulator >> shift) & 0x1f) as usize;
            code.push(CROCKFORD_ALPHABET[index] as char);
            bits = shift;
        }
        if code.len() == PAIRING_CODE_LEN {
            break;
        }
    }
    code
}

/// Normalizes operator input: case-insensitive, separators ignored, Crockford aliases
/// (`I`/`L` → `1`, `O` → `0`). Returns `None` unless exactly [`PAIRING_CODE_LEN`] valid
/// characters remain, so short guesses cannot be probed.
pub fn normalize_pairing_code(raw: &str) -> Option<String> {
    let mut normalized = String::with_capacity(PAIRING_CODE_LEN);
    for ch in raw.chars() {
        if matches!(ch, '-' | '_' | ' ' | '\t') {
            continue;
        }
        let upper = ch.to_ascii_uppercase();
        let mapped = match upper {
            'I' | 'L' => '1',
            'O' => '0',
            other => other,
        };
        if !mapped.is_ascii() {
            return None;
        }
        if CROCKFORD_ALPHABET.contains(&(mapped as u8)) {
            normalized.push(mapped);
        } else {
            return None;
        }
    }
    (normalized.len() == PAIRING_CODE_LEN).then_some(normalized)
}

// ---------------------------------------------------------------------------
// Events and payloads
// ---------------------------------------------------------------------------

/// Notifications emitted by Alpha.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NotificationEvent {
    RunCompleted {
        run_id: String,
        role: String,
        /// Free-form lifecycle status (for example `completed`, `failed`, `cancelled`).
        status: String,
        summary: String,
    },
    WorkflowCompleted {
        workflow_id: String,
        status: String,
        summary: String,
    },
    ApprovalRequested {
        request_id: String,
        title: String,
        detail: String,
    },
    /// A side of the meeting that is being recorded is lost. `detail` says what to do.
    MeetingProblem { detail: String },
}

/// Title line for the event, sanitized and length-limited.
pub fn event_title(event: &NotificationEvent) -> String {
    sanitize_text(&event_title_raw(event), MACOS_TITLE_LIMIT)
}

/// Body text for the event, sanitized and truncated to the Telegram limit.
pub fn event_body(event: &NotificationEvent) -> String {
    sanitize_text(&event_body_raw(event), TELEGRAM_TEXT_LIMIT)
}

/// Full plain-text rendering used by remote channels.
pub fn event_text(event: &NotificationEvent) -> String {
    event_text_limited(event, TELEGRAM_TEXT_LIMIT)
}

fn event_title_raw(event: &NotificationEvent) -> String {
    match event {
        NotificationEvent::RunCompleted { .. } => "Dingo: run completed".to_owned(),
        NotificationEvent::WorkflowCompleted { .. } => "Dingo: workflow completed".to_owned(),
        NotificationEvent::ApprovalRequested { .. } => "Dingo: approval requested".to_owned(),
        NotificationEvent::MeetingProblem { .. } => "Dingo: check the meeting recording".to_owned(),
    }
}

fn event_body_raw(event: &NotificationEvent) -> String {
    match event {
        NotificationEvent::RunCompleted {
            run_id,
            role,
            status,
            summary,
        } => {
            let mut parts = Vec::new();
            push_field(&mut parts, "Run", run_id);
            push_field(&mut parts, "Role", &crate::role_display_name(role));
            push_field(&mut parts, "Status", status);
            push_block(&mut parts, summary);
            parts.join("\n")
        }
        NotificationEvent::WorkflowCompleted {
            workflow_id,
            status,
            summary,
        } => {
            let mut parts = Vec::new();
            push_field(&mut parts, "Workflow", workflow_id);
            push_field(&mut parts, "Status", status);
            push_block(&mut parts, summary);
            parts.join("\n")
        }
        NotificationEvent::ApprovalRequested {
            request_id,
            title,
            detail,
        } => {
            let mut parts = Vec::new();
            push_field(&mut parts, "Request", request_id);
            push_block(&mut parts, title);
            push_block(&mut parts, detail);
            parts.join("\n")
        }
        NotificationEvent::MeetingProblem { detail } => detail.clone(),
    }
}

fn push_field(parts: &mut Vec<String>, label: &str, value: &str) {
    if !value.trim().is_empty() {
        parts.push(format!("{label}: {value}"));
    }
}

fn push_block(parts: &mut Vec<String>, value: &str) {
    if !value.trim().is_empty() {
        parts.push(value.to_owned());
    }
}

fn event_text_limited(event: &NotificationEvent, limit: usize) -> String {
    let title = event_title_raw(event);
    let body = event_body_raw(event);
    let raw = if body.trim().is_empty() {
        title
    } else {
        format!("{title}\n\n{body}")
    };
    sanitize_text(&raw, limit)
}

/// Telegram `sendMessage` payload. Plain text (no `parse_mode`) keeps user content inert.
pub fn telegram_payload(event: &NotificationEvent, chat_id: i64) -> Value {
    json!({
        "chat_id": chat_id,
        "text": event_text_limited(event, TELEGRAM_TEXT_LIMIT),
        "disable_web_page_preview": true,
    })
}

/// Slack incoming-webhook payload.
pub fn slack_payload(event: &NotificationEvent) -> Value {
    json!({ "text": event_text_limited(event, SLACK_TEXT_LIMIT) })
}

/// Discord webhook payload. Mentions are disabled so event text cannot ping a role.
pub fn discord_payload(event: &NotificationEvent) -> Value {
    json!({
        "content": event_text_limited(event, DISCORD_TEXT_LIMIT),
        "allowed_mentions": { "parse": [] },
    })
}

// ---------------------------------------------------------------------------
// macOS notifications
// ---------------------------------------------------------------------------

/// A ready-to-spawn `osascript` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OsascriptCommand {
    pub program: &'static str,
    pub args: Vec<String>,
}

/// Builds a safe `osascript` argv for a desktop notification.
///
/// Title and body become positional arguments consumed by the AppleScript run handler,
/// so quotes, backticks, and `; rm -rf`-style text stay literal data.
pub fn macos_notification_command(
    title: &str,
    body: &str,
) -> Result<OsascriptCommand, NotifyError> {
    let title = sanitize_text(title, MACOS_TITLE_LIMIT);
    if title.is_empty() {
        return Err(NotifyError::InvalidConfig(
            "macOS notification title must not be empty".to_owned(),
        ));
    }
    let body = sanitize_text(body, MACOS_BODY_LIMIT);
    Ok(OsascriptCommand {
        program: "osascript",
        args: vec![
            "-e".to_owned(),
            MACOS_NOTIFICATION_SCRIPT.to_owned(),
            "--".to_owned(),
            title,
            body,
        ],
    })
}

// ---------------------------------------------------------------------------
// Telegram getUpdates parsing
// ---------------------------------------------------------------------------

/// Minimal Telegram chat object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelegramChat {
    pub id: i64,
}

/// Minimal Telegram sender object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelegramUser {
    pub id: i64,
}

/// Minimal Telegram message object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelegramMessage {
    pub message_id: i64,
    #[serde(default)]
    pub from: Option<TelegramUser>,
    pub chat: TelegramChat,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub date: i64,
}

/// One entry of a Telegram `getUpdates` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelegramUpdate {
    pub update_id: i64,
    #[serde(default)]
    pub message: Option<TelegramMessage>,
}

impl TelegramUpdate {
    /// Sender user ID, when the update carries a message from a user.
    pub fn from_user_id(&self) -> Option<i64> {
        self.message
            .as_ref()
            .and_then(|message| message.from.as_ref())
            .map(|user| user.id)
    }

    /// Message text, when present.
    pub fn text(&self) -> Option<&str> {
        self.message
            .as_ref()
            .and_then(|message| message.text.as_deref())
    }
}

#[derive(Debug, Deserialize)]
struct TelegramUpdatesEnvelope {
    ok: bool,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    description: Option<String>,
}

/// Parses a `getUpdates` JSON document, rejecting `ok: false` envelopes.
pub fn parse_telegram_updates(input: &Value) -> Result<Vec<TelegramUpdate>, NotifyError> {
    let envelope: TelegramUpdatesEnvelope = serde_json::from_value(input.clone())?;
    if !envelope.ok {
        let detail = envelope
            .description
            .unwrap_or_else(|| "telegram API returned ok = false".to_owned());
        return Err(NotifyError::TelegramApi(detail));
    }
    match envelope.result {
        Some(Value::Array(items)) => items
            .into_iter()
            .map(serde_json::from_value::<TelegramUpdate>)
            .collect::<Result<Vec<_>, _>>()
            .map_err(NotifyError::from),
        Some(_) => Err(NotifyError::TelegramApi(
            "getUpdates result is not an array".to_owned(),
        )),
        None => Ok(Vec::new()),
    }
}

/// Parses a raw `getUpdates` response body.
pub fn parse_telegram_updates_str(input: &str) -> Result<Vec<TelegramUpdate>, NotifyError> {
    let value: Value = serde_json::from_str(input)?;
    parse_telegram_updates(&value)
}

// ---------------------------------------------------------------------------
// Delivery
// ---------------------------------------------------------------------------

/// Outbound notification channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    MacOs,
    Telegram,
    Slack,
    Discord,
}

impl Channel {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MacOs => "macos",
            Self::Telegram => "telegram",
            Self::Slack => "slack",
            Self::Discord => "discord",
        }
    }
}

/// Result of attempting one channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryOutcome {
    Sent,
    Skipped(&'static str),
    Failed(String),
}

/// Per-channel delivery record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delivery {
    pub channel: Channel,
    pub outcome: DeliveryOutcome,
}

impl Delivery {
    pub fn is_failed(&self) -> bool {
        matches!(self.outcome, DeliveryOutcome::Failed(_))
    }
}

/// Deliveries produced by one [`send_notification`] call, in channel order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationReport {
    pub deliveries: Vec<Delivery>,
}

impl NotificationReport {
    /// `true` when no channel failed (skipped channels are considered healthy).
    pub fn is_ok(&self) -> bool {
        self.deliveries.iter().all(|delivery| !delivery.is_failed())
    }

    /// Failed deliveries only.
    pub fn failures(&self) -> impl Iterator<Item = &Delivery> {
        self.deliveries
            .iter()
            .filter(|delivery| delivery.is_failed())
    }
}

/// HTTP transport abstraction so tests can observe delivery without network access.
pub trait NotificationTransport {
    fn post_json(&self, url: &str, payload: &Value) -> Result<(), String>;
}

/// Production transport backed by `ureq`.
#[derive(Debug, Clone)]
pub struct UreqTransport;

impl UreqTransport {
    pub fn new() -> Self {
        Self
    }
}

impl Default for UreqTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl NotificationTransport for UreqTransport {
    fn post_json(&self, url: &str, payload: &Value) -> Result<(), String> {
        let (connect, read) = (Duration::from_secs(10), Duration::from_secs(30));
        let agent = crate::http::agent_builder(url, connect, read).build();
        match agent.post(url).send_json(payload) {
            Ok(_) => Ok(()),
            // Status bodies may echo request data; the code is enough for diagnostics.
            Err(ureq::Error::Status(code, _)) => Err(format!("HTTP {code}")),
            // Transport errors embed the URL, which can contain a Telegram bot token.
            Err(ureq::Error::Transport(error)) => {
                Err(format!("transport error ({:?})", error.kind()))
            }
        }
    }
}

/// Sends `event` to every enabled channel, returning one delivery per channel.
pub fn send_notification(config: &NotifyConfig, event: &NotificationEvent) -> NotificationReport {
    let transport = UreqTransport::new();
    send_notification_with(config, event, &transport)
}

/// Sends `event` through an injected transport. Never panics and never blocks on a
/// misconfigured channel: each failure is recorded in the returned report.
pub fn send_notification_with(
    config: &NotifyConfig,
    event: &NotificationEvent,
    transport: &dyn NotificationTransport,
) -> NotificationReport {
    NotificationReport {
        deliveries: vec![
            deliver_macos(config, event),
            deliver_telegram(config, event, transport),
            deliver_slack(config, event, transport),
            deliver_discord(config, event, transport),
        ],
    }
}

/// File that the window of Dingo touches while it is in front.
const LOOKING_FILE: &str = "looking";
/// The window writes it every 15 seconds.
const LOOKING_MS: i64 = 40_000;

/// Remembers whether the user has a window of Dingo in front.
pub fn note_looking(data_dir: &Path, looking: bool, now_ms: i64) -> std::io::Result<()> {
    let path = data_dir.join(LOOKING_FILE);
    if looking {
        return fs::write(path, now_ms.to_string());
    }
    match fs::remove_file(path) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

pub fn user_is_looking(data_dir: &Path, now_ms: i64) -> bool {
    fs::read_to_string(data_dir.join(LOOKING_FILE))
        .ok()
        .and_then(|text| text.trim().parse::<i64>().ok())
        .is_some_and(|at| (0..LOOKING_MS).contains(&now_ms.saturating_sub(at)))
}

/// Title and text for a person at this computer, who has no use for IDs.
fn local_text(event: &NotificationEvent) -> (&'static str, String) {
    let first_line = |text: &str| {
        let line = text.lines().map(str::trim).find(|line| !line.is_empty());
        sanitize_text(line.unwrap_or_default(), 160)
    };
    match event {
        NotificationEvent::RunCompleted {
            status, summary, ..
        } if status == "failed" => ("A session stopped", first_line(summary)),
        NotificationEvent::RunCompleted { summary, .. } => {
            ("A session is finished", first_line(summary))
        }
        NotificationEvent::WorkflowCompleted { summary, .. } => {
            ("A workflow is finished", first_line(summary))
        }
        NotificationEvent::ApprovalRequested { detail, .. } => {
            ("Dingo needs an answer", first_line(detail))
        }
        // The last words say what to do, so they are not cut off.
        NotificationEvent::MeetingProblem { detail } => (
            "Check the meeting recording",
            sanitize_text(detail, MACOS_BODY_LIMIT),
        ),
    }
}

/// Sends `event` the way the user has chosen: through the channels of `<data_dir>/notify.toml`, or
/// without that file as a notification of this computer while they look at another app. Returns
/// at once.
pub fn dispatch(data_dir: &Path, event: NotificationEvent) {
    let path = data_dir.join(NOTIFY_CONFIG_FILE);
    if !path.exists() {
        let on = crate::features::Features::load(data_dir)
            .is_ok_and(|features| features.enabled(crate::features::NOTIFY, None));
        if on && !user_is_looking(data_dir, clock::now_ms()) {
            std::thread::spawn(move || show_on_this_computer(&event));
        }
        return;
    }
    let config = fs::read_to_string(&path).map(|raw| NotifyConfig::from_toml_str(&raw));
    if let Ok(Ok(config)) = config {
        std::thread::spawn(move || send_notification(&config, &event));
    }
}

/// Windows PowerShell comes with every Windows and can show a notification. Windows shows only
/// those of a program in the Start menu. The installer puts Dingo there; without it, for example
/// from the command line, PowerShell itself is the sender. The texts come from the environment, so
/// nothing in them can become part of the script.
#[cfg(any(windows, test))]
const WINDOWS_NOTIFICATION_SCRIPT: &str = "$ErrorActionPreference = 'Stop'; \
[void][Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime]; \
$xml = [Windows.UI.Notifications.ToastNotificationManager]::GetTemplateContent([Windows.UI.Notifications.ToastTemplateType]::ToastText02); \
$lines = $xml.GetElementsByTagName('text'); \
[void]$lines.Item(0).AppendChild($xml.CreateTextNode($env:DINGO_NOTIFY_TITLE)); \
[void]$lines.Item(1).AppendChild($xml.CreateTextNode($env:DINGO_NOTIFY_BODY)); \
$app = 'com.baturella.dingo'; \
if (-not (Get-StartApps | Where-Object { $_.AppID -eq $app })) { \
$app = '{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\\WindowsPowerShell\\v1.0\\powershell.exe' }; \
$toast = New-Object Windows.UI.Notifications.ToastNotification $xml; \
[Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier($app).Show($toast)";

#[cfg(windows)]
fn windows_powershell(script: &str) -> Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let system = env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let program = Path::new(&system).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    let mut command = Command::new(program);
    command.args(["-NoProfile", "-NonInteractive", "-Command", script]);
    command.creation_flags(CREATE_NO_WINDOW);
    command
}

/// The program that shows a notification on this system.
fn local_command(title: &str, body: &str) -> Option<Command> {
    #[cfg(windows)]
    {
        let mut command = windows_powershell(WINDOWS_NOTIFICATION_SCRIPT);
        command.env("DINGO_NOTIFY_TITLE", title);
        command.env("DINGO_NOTIFY_BODY", body);
        Some(command)
    }
    #[cfg(not(windows))]
    {
        let (program, args) = if cfg!(target_os = "macos") {
            let script = macos_notification_command(title, body).ok()?;
            (script.program, script.args)
        } else {
            let args = ["--app-name=Dingo", "--", title, body];
            ("notify-send", args.map(str::to_owned).to_vec())
        };
        let mut command = Command::new(program);
        command.args(args);
        Some(command)
    }
}

/// Shows `event` in the notifications of this computer. Without that there is nothing to do.
pub fn show_on_this_computer(event: &NotificationEvent) {
    if env::var_os("DINGO_TEST_NO_GUI").is_some() || cfg!(test) {
        return;
    }
    let (title, body) = local_text(event);
    let Some(mut command) = local_command(title, &body) else {
        return;
    };
    let _ = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

fn deliver_macos(config: &NotifyConfig, event: &NotificationEvent) -> Delivery {
    if !config.macos_enabled {
        return delivery(Channel::MacOs, DeliveryOutcome::Skipped("disabled"));
    }
    if cfg!(windows) {
        // Windows had no sender when this channel got its name.
        show_on_this_computer(event);
        return delivery(Channel::MacOs, DeliveryOutcome::Sent);
    }
    if !cfg!(target_os = "macos") {
        return delivery(Channel::MacOs, DeliveryOutcome::Skipped("requires macOS"));
    }
    let command = match macos_notification_command(&event_title(event), &event_body(event)) {
        Ok(command) => command,
        Err(error) => {
            return delivery(Channel::MacOs, DeliveryOutcome::Failed(error.to_string()));
        }
    };
    match Command::new(command.program).args(&command.args).status() {
        Ok(status) if status.success() => delivery(Channel::MacOs, DeliveryOutcome::Sent),
        Ok(status) => delivery(
            Channel::MacOs,
            DeliveryOutcome::Failed(format!("osascript exited with {status}")),
        ),
        Err(error) => delivery(
            Channel::MacOs,
            DeliveryOutcome::Failed(format!("failed to run osascript: {error}")),
        ),
    }
}

fn deliver_telegram(
    config: &NotifyConfig,
    event: &NotificationEvent,
    transport: &dyn NotificationTransport,
) -> Delivery {
    let telegram = &config.telegram;
    if !telegram.enabled {
        return delivery(Channel::Telegram, DeliveryOutcome::Skipped("disabled"));
    }
    let Some(chat_id) = telegram.chat_id else {
        return delivery(
            Channel::Telegram,
            DeliveryOutcome::Failed("telegram chat_id is not configured".to_owned()),
        );
    };
    let Some(token) = resolve_env(&telegram.token_env) else {
        return delivery(
            Channel::Telegram,
            DeliveryOutcome::Failed(missing_env_message(&telegram.token_env)),
        );
    };

    let url = format!("https://api.telegram.org/bot{token}/sendMessage");
    post_delivery(
        Channel::Telegram,
        transport,
        &url,
        &telegram_payload(event, chat_id),
    )
}

fn deliver_slack(
    config: &NotifyConfig,
    event: &NotificationEvent,
    transport: &dyn NotificationTransport,
) -> Delivery {
    let slack = &config.slack;
    if !slack.enabled {
        return delivery(Channel::Slack, DeliveryOutcome::Skipped("disabled"));
    }
    let url = match resolve_webhook_url(&slack.webhook_env) {
        Ok(url) => url,
        Err(message) => return delivery(Channel::Slack, DeliveryOutcome::Failed(message)),
    };
    post_delivery(Channel::Slack, transport, &url, &slack_payload(event))
}

fn deliver_discord(
    config: &NotifyConfig,
    event: &NotificationEvent,
    transport: &dyn NotificationTransport,
) -> Delivery {
    let discord = &config.discord;
    if !discord.enabled {
        return delivery(Channel::Discord, DeliveryOutcome::Skipped("disabled"));
    }
    let url = match resolve_webhook_url(&discord.webhook_env) {
        Ok(url) => url,
        Err(message) => return delivery(Channel::Discord, DeliveryOutcome::Failed(message)),
    };
    post_delivery(Channel::Discord, transport, &url, &discord_payload(event))
}

fn post_delivery(
    channel: Channel,
    transport: &dyn NotificationTransport,
    url: &str,
    payload: &Value,
) -> Delivery {
    match transport.post_json(url, payload) {
        Ok(()) => delivery(channel, DeliveryOutcome::Sent),
        Err(error) => delivery(channel, DeliveryOutcome::Failed(error)),
    }
}

fn delivery(channel: Channel, outcome: DeliveryOutcome) -> Delivery {
    Delivery { channel, outcome }
}

fn resolve_env(name: &str) -> Option<String> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn missing_env_message(name: &str) -> String {
    format!("missing environment variable '{}'", name.trim())
}

fn resolve_webhook_url(env_name: &str) -> Result<String, String> {
    let url = resolve_env(env_name).ok_or_else(|| missing_env_message(env_name))?;
    if !url.starts_with("https://") {
        return Err(format!(
            "webhook in '{}' must be an https URL",
            env_name.trim()
        ));
    }
    Ok(url)
}

// ---------------------------------------------------------------------------
// Text helpers
// ---------------------------------------------------------------------------

/// Removes control characters (keeping newlines and tabs), trims, and truncates.
fn sanitize_text(input: &str, max_chars: usize) -> String {
    let filtered: String = input
        .chars()
        .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
        .collect();
    truncate_chars(filtered.trim(), max_chars)
}

fn truncate_chars(input: &str, max_chars: usize) -> String {
    if input.chars().count() <= max_chars {
        return input.to_owned();
    }
    let mut truncated: String = input.chars().take(max_chars.saturating_sub(1)).collect();
    truncated.push('…');
    truncated
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Mutex;

    // -- helpers ----------------------------------------------------------

    struct RecordingTransport {
        calls: Mutex<Vec<(String, Value)>>,
    }

    impl RecordingTransport {
        fn new() -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<(String, Value)> {
            self.calls.lock().expect("lock").clone()
        }
    }

    impl NotificationTransport for RecordingTransport {
        fn post_json(&self, url: &str, payload: &Value) -> Result<(), String> {
            self.calls
                .lock()
                .expect("lock")
                .push((url.to_owned(), payload.clone()));
            Ok(())
        }
    }

    struct PanicTransport;

    impl NotificationTransport for PanicTransport {
        fn post_json(&self, _url: &str, _payload: &Value) -> Result<(), String> {
            panic!("disabled channel must not reach the transport");
        }
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let dir = env::temp_dir().join(format!("dingo-notify-test-{}", Uuid::new_v4()));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_person_who_looks_at_dingo_gets_no_notification() {
        let dir = TempDir::new();
        assert!(!user_is_looking(&dir.0, 1_000_000));
        note_looking(&dir.0, true, 1_000_000).unwrap();
        assert!(user_is_looking(&dir.0, 1_020_000));
        assert!(!user_is_looking(&dir.0, 1_100_000), "the window is gone");
        note_looking(&dir.0, false, 1_020_000).unwrap();
        note_looking(&dir.0, false, 1_020_000).unwrap();
        assert!(!user_is_looking(&dir.0, 1_020_000));
    }

    #[test]
    fn a_local_notification_names_no_ids() {
        let failed = NotificationEvent::RunCompleted {
            run_id: "98f3f5da".to_owned(),
            role: "alpha".to_owned(),
            status: "failed".to_owned(),
            summary: "\n  The disk is full.\nMore".to_owned(),
        };
        let shown = local_text(&failed);
        assert_eq!(shown, ("A session stopped", "The disk is full.".to_owned()));
        let asked = NotificationEvent::ApprovalRequested {
            request_id: "r1".to_owned(),
            title: "Approval needed: bash".to_owned(),
            detail: "Allow this command?".to_owned(),
        };
        assert_eq!(local_text(&asked).1, "Allow this command?");
    }

    #[test]
    fn a_meeting_problem_keeps_its_last_words() {
        let detail = format!(
            "The other side is not being recorded. {}Then start a new recording.",
            "Allow it. ".repeat(20)
        );
        let event = NotificationEvent::MeetingProblem {
            detail: detail.clone(),
        };
        assert_eq!(
            local_text(&event),
            ("Check the meeting recording", detail.clone())
        );
        assert_eq!(
            event_text(&event),
            format!("Dingo: check the meeting recording\n\n{detail}")
        );
    }

    /// Nobody sees a notification of a test, but a typing mistake in the script shows here.
    #[cfg(windows)]
    #[test]
    fn the_windows_notification_can_be_built() {
        let (build, show) = WINDOWS_NOTIFICATION_SCRIPT.rsplit_once("; ").unwrap();
        assert!(show.ends_with(".Show($toast)"), "{show}");
        let output = windows_powershell(&format!("{build}; $xml.GetXml()"))
            .env("DINGO_NOTIFY_TITLE", "A \"title\" & $env:PATH")
            .env("DINGO_NOTIFY_BODY", "<b>body</b>")
            .output()
            .unwrap();
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{error}");
        let xml = String::from_utf8_lossy(&output.stdout);
        assert!(
            xml.contains("&amp; $env:PATH") && xml.contains("&lt;b&gt;body"),
            "{xml}"
        );
    }

    #[test]
    fn the_texts_are_no_part_of_the_windows_script() {
        for part in ["$env:DINGO_NOTIFY_TITLE", "$env:DINGO_NOTIFY_BODY"] {
            assert_eq!(WINDOWS_NOTIFICATION_SCRIPT.matches(part).count(), 1);
        }
        assert!(!WINDOWS_NOTIFICATION_SCRIPT.contains('"'));
    }

    fn run_event() -> NotificationEvent {
        NotificationEvent::RunCompleted {
            run_id: "run-42".to_owned(),
            role: "hunter".to_owned(),
            status: "completed".to_owned(),
            summary: "All tests passed.".to_owned(),
        }
    }

    fn unique_env(prefix: &str) -> String {
        format!("{prefix}_{}", Uuid::new_v4().to_string().replace('-', ""))
    }

    // -- configuration ----------------------------------------------------

    #[test]
    fn defaults_are_fail_closed() {
        let config = NotifyConfig::default();
        assert!(config.macos_enabled);
        assert!(!config.telegram.enabled);
        assert!(!config.slack.enabled);
        assert!(!config.discord.enabled);
        assert!(config.telegram.allowed_user_ids.is_empty());
        assert_eq!(config.telegram.chat_id, None);
        assert_eq!(config.telegram.token_env, "DINGO_TELEGRAM_BOT_TOKEN");
        assert_eq!(config.slack.webhook_env, "DINGO_SLACK_WEBHOOK_URL");
        assert_eq!(config.discord.webhook_env, "DINGO_DISCORD_WEBHOOK_URL");
    }

    #[test]
    fn parses_full_configuration() {
        let config = NotifyConfig::from_toml_str(
            r#"
macos_enabled = false

[telegram]
enabled = true
token_env = "CUSTOM_TELEGRAM_TOKEN"
chat_id = 987654321

[slack]
enabled = true
webhook_env = "CUSTOM_SLACK_HOOK"

[discord]
enabled = true
webhook_env = "CUSTOM_DISCORD_HOOK"
"#,
        )
        .expect("parse config");

        assert!(!config.macos_enabled);
        assert!(config.telegram.enabled);
        assert_eq!(config.telegram.chat_id, Some(987_654_321));
        assert_eq!(config.telegram.token_env, "CUSTOM_TELEGRAM_TOKEN");
        assert!(config.slack.enabled);
        assert_eq!(config.slack.webhook_env, "CUSTOM_SLACK_HOOK");
        assert!(config.discord.enabled);
        assert_eq!(config.discord.webhook_env, "CUSTOM_DISCORD_HOOK");
    }

    #[test]
    fn default_template_parses() {
        let config = NotifyConfig::from_toml_str(&NotifyConfig::default_toml())
            .expect("default template must parse");
        assert_eq!(config, NotifyConfig::default());
    }

    #[test]
    fn rejects_invalid_toml() {
        assert!(NotifyConfig::from_toml_str("[telegram\nenabled = true").is_err());
    }

    #[test]
    fn project_config_wins_over_home_config() {
        let project = TempDir::new();
        let home = TempDir::new();
        fs::create_dir_all(project.0.join(".dingo")).expect("create project .dingo");
        fs::create_dir_all(home.0.join(".dingo")).expect("create home .dingo");
        fs::write(
            project.0.join(".dingo").join(NOTIFY_CONFIG_FILE),
            "[telegram]\nenabled = true\n",
        )
        .expect("write project config");
        fs::write(
            home.0.join(".dingo").join(NOTIFY_CONFIG_FILE),
            "[telegram]\nenabled = false\n",
        )
        .expect("write home config");

        let config = NotifyConfig::load_from_paths(&project.0, Some(&home.0))
            .expect("load")
            .expect("config present");
        assert!(config.telegram.enabled);
    }

    #[test]
    fn home_config_is_fallback_only() {
        let project = TempDir::new();
        let home = TempDir::new();
        fs::create_dir_all(home.0.join(".dingo")).expect("create home .dingo");
        fs::write(
            home.0.join(".dingo").join(NOTIFY_CONFIG_FILE),
            "[slack]\nenabled = true\n",
        )
        .expect("write home config");

        let config = NotifyConfig::load_from_paths(&project.0, Some(&home.0))
            .expect("load")
            .expect("config present");
        assert!(config.slack.enabled);

        fs::remove_file(home.0.join(".dingo").join(NOTIFY_CONFIG_FILE)).expect("remove");
        assert!(NotifyConfig::load_from_paths(&project.0, Some(&home.0))
            .expect("load")
            .is_none());
    }

    // -- allowlist --------------------------------------------------------

    #[test]
    fn empty_allowlist_denies_everyone() {
        for user_id in [0, 1, -1, i64::MAX, i64::MIN] {
            assert!(!is_telegram_user_allowed(&[], user_id));
        }
        assert!(!TelegramConfig::default().is_user_allowed(123));
    }

    #[test]
    fn allowlist_grants_only_listed_users() {
        let allowed = [111, 222];
        assert!(is_telegram_user_allowed(&allowed, 111));
        assert!(is_telegram_user_allowed(&allowed, 222));
        assert!(!is_telegram_user_allowed(&allowed, 333));
    }

    // -- pairing ----------------------------------------------------------

    #[test]
    fn issued_code_is_eight_crockford_characters() {
        let mut store = PairingStore::new();
        let code = store.issue_code_at(7, 1_000).expect("issue code");
        assert_eq!(code.chars().count(), PAIRING_CODE_LEN);
        assert!(code.bytes().all(|byte| CROCKFORD_ALPHABET.contains(&byte)));
        assert_eq!(store.pending_count(), 1);
    }

    #[test]
    fn approve_returns_bound_user_id() {
        let mut store = PairingStore::new();
        let code = store.issue_code_at(4242, 10_000).expect("issue code");
        let approved = store
            .approve_code_at(&code, 10_000 + PAIRING_CODE_TTL_MS - 1)
            .expect("approve");
        assert_eq!(approved, 4242);
        assert_eq!(store.pending_count(), 0);
    }

    #[test]
    fn approve_accepts_normalized_input() {
        let mut store = PairingStore::new();
        let code = store.issue_code_at(9, 0).expect("issue code");
        let noisy = format!(
            " {}-{} ",
            code[..4].to_ascii_lowercase(),
            code[4..].to_ascii_lowercase()
        );
        assert_eq!(store.approve_code_at(&noisy, 1).expect("approve"), 9);
    }

    #[test]
    fn code_expires_after_one_hour() {
        let mut store = PairingStore::new();
        let code = store.issue_code_at(5, 1_000).expect("issue code");
        let expired = store.approve_code_at(&code, 1_000 + PAIRING_CODE_TTL_MS);
        assert!(matches!(expired, Err(NotifyError::PairingCodeExpired)));
        // Expired codes are consumed, not left around for another attempt.
        assert!(matches!(
            store.approve_code_at(&code, 1_000 + PAIRING_CODE_TTL_MS + 1),
            Err(NotifyError::UnknownPairingCode)
        ));
    }

    #[test]
    fn approve_rejects_unknown_and_malformed_codes() {
        let mut store = PairingStore::new();
        store.issue_code_at(1, 0).expect("issue code");
        assert!(matches!(
            store.approve_code_at("ZZZZZZZZ", 1),
            Err(NotifyError::UnknownPairingCode)
        ));
        assert!(matches!(
            store.approve_code_at("abc", 1),
            Err(NotifyError::UnknownPairingCode)
        ));
        assert!(matches!(
            store.approve_code_at("", 1),
            Err(NotifyError::UnknownPairingCode)
        ));
        assert!(matches!(
            store.approve_code_at("UUUUUUUU", 1),
            Err(NotifyError::UnknownPairingCode)
        ));
    }

    #[test]
    fn normalization_maps_crockford_aliases() {
        assert_eq!(
            normalize_pairing_code("oil-0o1ab"),
            Some("011001AB".to_owned())
        );
        assert_eq!(
            normalize_pairing_code("ABCDEFGJ"),
            Some("ABCDEFGJ".to_owned())
        );
        assert_eq!(normalize_pairing_code("ABCDEFG"), None);
        assert_eq!(normalize_pairing_code("ABCDEFGJX"), None);
        assert_eq!(normalize_pairing_code("ABCDEFG!"), None);
        // Non-ASCII input must not alias a valid Crockford character.
        assert_eq!(normalize_pairing_code("ABCDEFGİ"), None);
        assert_eq!(normalize_pairing_code("ABCDEFGé"), None);
    }

    #[test]
    fn reissuing_replaces_previous_code_for_same_user() {
        let mut store = PairingStore::new();
        let first = store.issue_code_at(3, 0).expect("first");
        let second = store.issue_code_at(3, 1).expect("second");
        assert_ne!(first, second);
        assert_eq!(store.pending_count(), 1);
        assert!(matches!(
            store.approve_code_at(&first, 2),
            Err(NotifyError::UnknownPairingCode)
        ));
        assert_eq!(store.approve_code_at(&second, 2).expect("approve"), 3);
    }

    #[test]
    fn pairing_queue_is_bounded() {
        let mut store = PairingStore::new();
        for user_id in 0..MAX_PENDING_PAIRINGS as i64 {
            store.issue_code_at(user_id, 0).expect("issue");
        }
        assert!(matches!(
            store.issue_code_at(-99, 0),
            Err(NotifyError::PairingQueueFull)
        ));
        // A user with an existing request can still rotate their code.
        store.issue_code_at(0, 1).expect("rotate");
    }

    // -- payloads ---------------------------------------------------------

    #[test]
    fn event_text_contains_status_and_summary() {
        let text = event_text(&run_event());
        assert!(text.starts_with("Dingo: run completed"), "{text}");
        assert!(text.contains("Run: run-42"), "{text}");
        assert!(text.contains("Role: Hunter"), "{text}");
        assert!(text.contains("Status: completed"), "{text}");
        assert!(text.contains("All tests passed."), "{text}");
    }

    #[test]
    fn telegram_payload_is_plain_text_and_targeted() {
        let payload = telegram_payload(&run_event(), 1234);
        assert_eq!(payload["chat_id"], json!(1234));
        assert_eq!(payload["disable_web_page_preview"], json!(true));
        assert!(payload.get("parse_mode").is_none());
        assert!(payload["text"].as_str().expect("text").contains("run-42"));
    }

    #[test]
    fn slack_payload_has_single_text_field() {
        let payload = slack_payload(&run_event());
        assert!(payload["text"].as_str().expect("text").contains("run-42"));
        assert_eq!(payload.as_object().expect("object").len(), 1);
    }

    #[test]
    fn discord_payload_disables_mentions() {
        let payload = discord_payload(&run_event());
        assert!(payload["content"]
            .as_str()
            .expect("content")
            .contains("run-42"));
        assert_eq!(payload["allowed_mentions"], json!({ "parse": [] }));
    }

    #[test]
    fn discord_payload_is_truncated_below_content_limit() {
        let event = NotificationEvent::RunCompleted {
            run_id: "run".to_owned(),
            role: "hunter".to_owned(),
            status: "failed".to_owned(),
            summary: "x".repeat(5_000),
        };
        let payload = discord_payload(&event);
        let content = payload["content"].as_str().expect("content");
        assert!(content.chars().count() <= DISCORD_TEXT_LIMIT);
        assert!(content.ends_with('…'));
    }

    #[test]
    fn control_characters_are_stripped_from_payloads() {
        let event = NotificationEvent::ApprovalRequested {
            request_id: "req\u{0007}1".to_owned(),
            title: "Deploy\u{001b}[31m".to_owned(),
            detail: "line1\nline2".to_owned(),
        };
        let payload = telegram_payload(&event, 1);
        let text = payload["text"].as_str().expect("text");
        assert!(!text.contains('\u{0007}'));
        assert!(!text.contains('\u{001b}'));
        assert!(text.contains("line1\nline2"), "{text}");
    }

    // -- macOS command ----------------------------------------------------

    #[test]
    fn osascript_uses_argv_and_never_a_shell() {
        let command =
            macos_notification_command("Title \"; rm -rf / #", "Body `whoami` $(id)\nsecond line")
                .expect("build command");
        assert_eq!(command.program, "osascript");
        assert_eq!(command.args.len(), 5);
        assert_eq!(command.args[0], "-e");
        assert_eq!(command.args[2], "--");
        assert_eq!(command.args[3], "Title \"; rm -rf / #");
        assert_eq!(command.args[4], "Body `whoami` $(id)\nsecond line");
        assert!(!command.args.iter().any(|arg| arg.contains("sh -c")));
    }

    #[test]
    fn osascript_rejects_empty_title_and_truncates_body() {
        assert!(macos_notification_command("   ", "body").is_err());
        let command =
            macos_notification_command("title", &"b".repeat(2_000)).expect("build command");
        let body = &command.args[4];
        assert!(body.chars().count() <= MACOS_BODY_LIMIT);
        assert!(body.ends_with('…'));
    }

    // -- telegram parsing -------------------------------------------------

    #[test]
    fn parses_get_updates_messages() {
        let body = r#"{
            "ok": true,
            "result": [
                {
                    "update_id": 100,
                    "message": {
                        "message_id": 9,
                        "from": { "id": 555, "is_bot": false, "first_name": "Ada" },
                        "chat": { "id": 777, "type": "private" },
                        "date": 1700000000,
                        "text": "/pair ABCD1234"
                    }
                },
                { "update_id": 101, "edited_message": { "message_id": 10 } },
                {
                    "update_id": 102,
                    "message": {
                        "message_id": 11,
                        "chat": { "id": 888 },
                        "date": 1700000001
                    }
                }
            ]
        }"#;
        let updates = parse_telegram_updates_str(body).expect("parse updates");
        assert_eq!(updates.len(), 3);
        assert_eq!(updates[0].from_user_id(), Some(555));
        assert_eq!(updates[0].text(), Some("/pair ABCD1234"));
        assert_eq!(updates[1].from_user_id(), None);
        assert_eq!(updates[2].from_user_id(), None);
        assert_eq!(updates[2].text(), None);
    }

    #[test]
    fn rejects_error_envelope_and_bad_shapes() {
        let error = parse_telegram_updates_str(r#"{"ok": false, "description": "Unauthorized"}"#);
        match error {
            Err(NotifyError::TelegramApi(message)) => assert!(message.contains("Unauthorized")),
            other => panic!("unexpected result: {other:?}"),
        }

        assert!(matches!(
            parse_telegram_updates_str(r#"{"ok": true, "result": {}}"#),
            Err(NotifyError::TelegramApi(_))
        ));
        assert!(matches!(
            parse_telegram_updates_str("not json"),
            Err(NotifyError::Json(_))
        ));
        assert!(parse_telegram_updates_str(r#"{"ok": true}"#)
            .expect("missing result is empty")
            .is_empty());
    }

    // -- delivery ---------------------------------------------------------

    #[test]
    fn disabled_channels_never_touch_the_transport() {
        let config = NotifyConfig {
            macos_enabled: false,
            ..NotifyConfig::default()
        };
        let report = send_notification_with(&config, &run_event(), &PanicTransport);
        assert_eq!(report.deliveries.len(), 4);
        assert!(report.is_ok());
        assert!(report
            .deliveries
            .iter()
            .all(|delivery| matches!(delivery.outcome, DeliveryOutcome::Skipped(_))));
    }

    #[test]
    fn missing_environment_fails_closed() {
        let token_env = unique_env("DINGO_MISSING_TELEGRAM");
        let slack_env = unique_env("DINGO_MISSING_SLACK");
        let config = NotifyConfig {
            macos_enabled: false,
            telegram: TelegramConfig {
                enabled: true,
                token_env: token_env.clone(),
                chat_id: Some(42),
                allowed_user_ids: Vec::new(),
            },
            slack: SlackConfig {
                enabled: true,
                webhook_env: slack_env.clone(),
            },
            ..NotifyConfig::default()
        };

        let report = send_notification_with(&config, &run_event(), &PanicTransport);
        assert!(!report.is_ok());
        assert_eq!(report.failures().count(), 2);
        let messages: Vec<&str> = report
            .deliveries
            .iter()
            .filter_map(|delivery| match &delivery.outcome {
                DeliveryOutcome::Failed(message) => Some(message.as_str()),
                _ => None,
            })
            .collect();
        assert!(messages.iter().any(|message| message.contains(&token_env)));
        assert!(messages.iter().any(|message| message.contains(&slack_env)));
    }

    #[test]
    fn telegram_without_chat_id_fails_closed() {
        let config = NotifyConfig {
            macos_enabled: false,
            telegram: TelegramConfig {
                enabled: true,
                token_env: unique_env("DINGO_UNUSED"),
                chat_id: None,
                allowed_user_ids: Vec::new(),
            },
            ..NotifyConfig::default()
        };
        let report = send_notification_with(&config, &run_event(), &PanicTransport);
        let failed = report
            .deliveries
            .iter()
            .find(|delivery| delivery.channel == Channel::Telegram)
            .expect("telegram delivery");
        assert!(matches!(
            &failed.outcome,
            DeliveryOutcome::Failed(message) if message.contains("chat_id")
        ));
    }

    #[test]
    fn non_https_webhook_is_rejected_before_delivery() {
        let env_name = unique_env("DINGO_PLAIN_SLACK");
        env::set_var(&env_name, "http://insecure.example/hook");
        let config = NotifyConfig {
            macos_enabled: false,
            slack: SlackConfig {
                enabled: true,
                webhook_env: env_name.clone(),
            },
            ..NotifyConfig::default()
        };
        let report = send_notification_with(&config, &run_event(), &PanicTransport);
        let failed = report
            .deliveries
            .iter()
            .find(|delivery| delivery.channel == Channel::Slack)
            .expect("slack delivery");
        assert!(matches!(
            &failed.outcome,
            DeliveryOutcome::Failed(message) if message.contains("https")
        ));
        env::remove_var(&env_name);
    }

    #[test]
    fn enabled_channels_receive_their_payloads() {
        let token_env = unique_env("DINGO_TEST_TELEGRAM");
        let slack_env = unique_env("DINGO_TEST_SLACK");
        let discord_env = unique_env("DINGO_TEST_DISCORD");
        env::set_var(&token_env, "test-token");
        env::set_var(&slack_env, "https://hooks.slack.test/services/abc");
        env::set_var(&discord_env, "https://discord.test/api/webhooks/1/xyz");

        let config = NotifyConfig {
            macos_enabled: false,
            telegram: TelegramConfig {
                enabled: true,
                token_env: token_env.clone(),
                chat_id: Some(4242),
                allowed_user_ids: vec![4242],
            },
            slack: SlackConfig {
                enabled: true,
                webhook_env: slack_env.clone(),
            },
            discord: DiscordConfig {
                enabled: true,
                webhook_env: discord_env.clone(),
            },
        };

        let transport = RecordingTransport::new();
        let report = send_notification_with(&config, &run_event(), &transport);
        assert!(report.is_ok());

        let calls = transport.calls();
        assert_eq!(calls.len(), 3);
        assert_eq!(
            calls[0].0,
            "https://api.telegram.org/bottest-token/sendMessage"
        );
        assert_eq!(calls[0].1["chat_id"], json!(4242));
        assert_eq!(calls[1].0, "https://hooks.slack.test/services/abc");
        assert!(calls[1].1["text"]
            .as_str()
            .expect("text")
            .contains("run-42"));
        assert_eq!(calls[2].0, "https://discord.test/api/webhooks/1/xyz");
        assert_eq!(calls[2].1["allowed_mentions"], json!({ "parse": [] }));

        env::remove_var(&token_env);
        env::remove_var(&slack_env);
        env::remove_var(&discord_env);
    }

    #[test]
    fn transport_failures_are_reported_per_channel() {
        struct FailingTransport;

        impl NotificationTransport for FailingTransport {
            fn post_json(&self, _url: &str, _payload: &Value) -> Result<(), String> {
                Err("HTTP 500".to_owned())
            }
        }

        let env_name = unique_env("DINGO_FAIL_SLACK");
        env::set_var(&env_name, "https://hooks.slack.test/fail");
        let config = NotifyConfig {
            macos_enabled: false,
            slack: SlackConfig {
                enabled: true,
                webhook_env: env_name.clone(),
            },
            ..NotifyConfig::default()
        };

        let report = send_notification_with(&config, &run_event(), &FailingTransport);
        assert!(!report.is_ok());
        assert!(matches!(
            report
                .deliveries
                .iter()
                .find(|delivery| delivery.channel == Channel::Slack)
                .map(|delivery| &delivery.outcome),
            Some(DeliveryOutcome::Failed(message)) if message == "HTTP 500"
        ));
        env::remove_var(&env_name);
    }
}
