//! Structured, privacy-safe disconnect logging and cross-side correlation for
//! daemon and TUI IPC connections.
//!
//! Disconnect events capture only connection metadata and normalized failure
//! reasons (`conn_id`, `side`, `operation`, `reason`, and an optional
//! `detail_code`). Message payloads, prompt text, and credentials are never
//! modeled in the schema and are stripped or redacted by sanitization helpers
//! before formatting single-line JSON records.

use std::collections::BTreeMap;
use std::fmt;
use std::io;

use serde::{Deserialize, Serialize};

const MAX_CONN_ID_LEN: usize = 96;
const MAX_OPERATION_LEN: usize = 64;
const MAX_DETAIL_CODE_LEN: usize = 96;
const REDACTED: &str = "[REDACTED]";

const SECRET_PREFIXES: &[&str] = &[
    "sk-ant-",
    "sk-proj-",
    "sk-",
    "ya29.",
    "GOCSPX-",
    "ghp_",
    "gho_",
    "github_pat_",
    "xoxb-",
    "xoxp-",
    "AIza",
];

const SENSITIVE_KEYS: &[&str] = &[
    "access_token",
    "refresh_token",
    "session_token",
    "id_token",
    "api_key",
    "apikey",
    "authorization",
    "auth",
    "credential",
    "password",
    "passwd",
    "pwd",
    "secret",
    "token",
    "cookie",
    "payload",
    "message",
    "content",
    "body",
    "prompt",
];

/// Which endpoint of a daemon/TUI connection recorded a disconnect event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisconnectSide {
    Daemon,
    TuiClient,
}

impl DisconnectSide {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Daemon => "daemon",
            Self::TuiClient => "tui_client",
        }
    }
}

impl fmt::Display for DisconnectSide {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Normalized cause of a daemon/TUI connection disconnect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisconnectReason {
    Timeout,
    QueueFull,
    PeerClosed,
    BrokenPipe,
    IoError,
}

impl DisconnectReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::QueueFull => "queue_full",
            Self::PeerClosed => "peer_closed",
            Self::BrokenPipe => "broken_pipe",
            Self::IoError => "io_error",
        }
    }

    pub const fn from_io_error_kind(kind: io::ErrorKind) -> Self {
        match kind {
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => Self::Timeout,
            io::ErrorKind::BrokenPipe => Self::BrokenPipe,
            io::ErrorKind::UnexpectedEof
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::NotConnected => Self::PeerClosed,
            _ => Self::IoError,
        }
    }

    pub fn from_io_error(err: &io::Error) -> Self {
        Self::from_io_error_kind(err.kind())
    }

    pub const fn is_backpressure(self) -> bool {
        matches!(self, Self::QueueFull)
    }

    pub const fn is_timeout(self) -> bool {
        matches!(self, Self::Timeout)
    }

    pub const fn is_peer_closed(self) -> bool {
        matches!(self, Self::PeerClosed)
    }
}

impl fmt::Display for DisconnectReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Privacy-safe structured record of a single disconnect observation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisconnectEvent {
    pub timestamp_ms: i64,
    pub conn_id: String,
    pub side: DisconnectSide,
    pub operation: String,
    pub reason: DisconnectReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail_code: Option<String>,
}

impl DisconnectEvent {
    /// Builds a [`DisconnectEvent`] after sanitizing string metadata fields.
    pub fn new(
        timestamp_ms: i64,
        conn_id: impl Into<String>,
        side: DisconnectSide,
        operation: impl Into<String>,
        reason: DisconnectReason,
        detail_code: Option<&str>,
    ) -> Self {
        let conn_id = conn_id.into();
        let operation = operation.into();
        Self {
            timestamp_ms,
            conn_id: sanitize_field(&conn_id, MAX_CONN_ID_LEN),
            side,
            operation: sanitize_field(&operation, MAX_OPERATION_LEN),
            reason,
            detail_code: detail_code
                .and_then(|code| sanitize_optional_field(code, MAX_DETAIL_CODE_LEN)),
        }
    }

    /// Returns a copy of this event with credentials, control chars, and long
    /// values sanitized.
    pub fn sanitized(&self) -> Self {
        Self {
            timestamp_ms: self.timestamp_ms,
            conn_id: sanitize_field(&self.conn_id, MAX_CONN_ID_LEN),
            side: self.side,
            operation: sanitize_field(&self.operation, MAX_OPERATION_LEN),
            reason: self.reason,
            detail_code: self
                .detail_code
                .as_deref()
                .and_then(|code| sanitize_optional_field(code, MAX_DETAIL_CODE_LEN)),
        }
    }
}

/// Formats a [`DisconnectEvent`] as sanitized single-line JSON.
pub fn format_disconnect_line(event: &DisconnectEvent) -> String {
    serde_json::to_string(&event.sanitized()).expect("DisconnectEvent serialization is infallible")
}

/// Parses a single-line JSON disconnect record into a sanitized [`DisconnectEvent`].
pub fn parse_disconnect_line(line: &str) -> Option<DisconnectEvent> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.contains('\n') || trimmed.contains('\r') {
        return None;
    }
    let event: DisconnectEvent = serde_json::from_str(trimmed).ok()?;
    Some(event.sanitized())
}

/// Paired view of daemon and TUI client disconnect events sharing a `conn_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CorrelatedDisconnect {
    pub conn_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_event: Option<DisconnectEvent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_event: Option<DisconnectEvent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agreed_reason: Option<DisconnectReason>,
}

impl CorrelatedDisconnect {
    pub const fn is_paired(&self) -> bool {
        self.daemon_event.is_some() && self.client_event.is_some()
    }
}

/// Correlates daemon-side and TUI-client disconnect events by `conn_id`.
///
/// When both sides contain events for the same `conn_id`, `agreed_reason` is
/// `Some(reason)` only if both sides recorded the exact same [`DisconnectReason`].
/// If multiple events share a `conn_id` on the same side, the earliest event by
/// `timestamp_ms` is kept. Output is ordered deterministically by earliest
/// `timestamp_ms`, then `conn_id`.
pub fn correlate_disconnects(
    daemon_events: &[DisconnectEvent],
    client_events: &[DisconnectEvent],
) -> Vec<CorrelatedDisconnect> {
    struct Entry {
        daemon: Option<DisconnectEvent>,
        client: Option<DisconnectEvent>,
    }

    let mut by_conn: BTreeMap<String, Entry> = BTreeMap::new();

    for ev in daemon_events {
        let clean = ev.sanitized();
        let entry = by_conn.entry(clean.conn_id.clone()).or_insert(Entry {
            daemon: None,
            client: None,
        });
        insert_earliest(&mut entry.daemon, clean);
    }

    for ev in client_events {
        let clean = ev.sanitized();
        let entry = by_conn.entry(clean.conn_id.clone()).or_insert(Entry {
            daemon: None,
            client: None,
        });
        insert_earliest(&mut entry.client, clean);
    }

    let mut correlated: Vec<CorrelatedDisconnect> = by_conn
        .into_iter()
        .map(|(conn_id, entry)| {
            let agreed_reason = match (&entry.daemon, &entry.client) {
                (Some(d), Some(c)) if d.reason == c.reason => Some(d.reason),
                _ => None,
            };
            CorrelatedDisconnect {
                conn_id,
                daemon_event: entry.daemon,
                client_event: entry.client,
                agreed_reason,
            }
        })
        .collect();

    correlated.sort_by(|a, b| {
        let ts_a = earliest_timestamp(a);
        let ts_b = earliest_timestamp(b);
        ts_a.cmp(&ts_b).then_with(|| a.conn_id.cmp(&b.conn_id))
    });

    correlated
}

fn insert_earliest(slot: &mut Option<DisconnectEvent>, candidate: DisconnectEvent) {
    match slot {
        Some(existing) if existing.timestamp_ms <= candidate.timestamp_ms => {}
        _ => *slot = Some(candidate),
    }
}

fn earliest_timestamp(item: &CorrelatedDisconnect) -> i64 {
    match (&item.daemon_event, &item.client_event) {
        (Some(d), Some(c)) => d.timestamp_ms.min(c.timestamp_ms),
        (Some(d), None) => d.timestamp_ms,
        (None, Some(c)) => c.timestamp_ms,
        (None, None) => i64::MAX,
    }
}

fn sanitize_optional_field(raw: &str, max_len: usize) -> Option<String> {
    let sanitized = sanitize_field(raw, max_len);
    if sanitized.is_empty() {
        None
    } else {
        Some(sanitized)
    }
}

fn sanitize_field(raw: &str, max_len: usize) -> String {
    let single_line = collapse_control_chars(raw);
    let redacted = redact_sensitive(&single_line);
    truncate_utf8(&redacted, max_len)
}

fn collapse_control_chars(input: &str) -> String {
    input
        .split(|ch: char| ch.is_control() || ch.is_whitespace())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+' | b'/' | b'=')
}

fn redact_sensitive(input: &str) -> String {
    let mut out = redact_auth_schemes(input);
    for prefix in SECRET_PREFIXES {
        out = redact_prefixed_secret(&out, prefix, 8);
    }
    redact_sensitive_kv(&out)
}

fn redact_auth_schemes(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let matched_scheme = ["bearer ", "basic "]
            .iter()
            .find(|scheme| {
                i + scheme.len() <= bytes.len()
                    && bytes[i..i + scheme.len()].eq_ignore_ascii_case(scheme.as_bytes())
                    && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
            })
            .copied();

        let Some(scheme) = matched_scheme else {
            let ch = input[i..].chars().next().unwrap_or_default();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        };

        out.push_str(&input[i..i + scheme.len()]);
        i += scheme.len();
        let start = i;
        while i < bytes.len() && is_token_byte(bytes[i]) {
            i += 1;
        }
        if i > start {
            out.push_str(REDACTED);
        }
    }
    out
}

fn redact_prefixed_secret(input: &str, prefix: &str, min_suffix_len: usize) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    let mut prev_byte: Option<u8> = None;

    while let Some(pos) = rest.find(prefix) {
        let char_before = if pos > 0 {
            Some(rest.as_bytes()[pos - 1])
        } else {
            prev_byte
        };
        let at_boundary = !matches!(char_before, Some(b) if b.is_ascii_alphanumeric());

        out.push_str(&rest[..pos]);
        let after = &rest[pos + prefix.len()..];
        let suffix_len = after
            .as_bytes()
            .iter()
            .take_while(|&&b| is_token_byte(b))
            .count();

        if at_boundary && suffix_len >= min_suffix_len {
            out.push_str(REDACTED);
            prev_byte = after.as_bytes()[..suffix_len].last().copied();
            rest = &after[suffix_len..];
        } else {
            out.push_str(prefix);
            prev_byte = prefix.as_bytes().last().copied();
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

fn redact_sensitive_kv(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        let Some(sep_end) = match_sensitive_kv_at(input, i) else {
            let ch = input[i..].chars().next().unwrap_or_default();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        };

        out.push_str(&input[i..sep_end]);
        let mut val_idx = sep_end;
        while val_idx < bytes.len() && bytes[val_idx] == b' ' {
            out.push(' ');
            val_idx += 1;
        }
        if val_idx < bytes.len() && matches!(bytes[val_idx], b'"' | b'\'') {
            let quote = bytes[val_idx];
            out.push(quote as char);
            val_idx += 1;
            while val_idx < bytes.len() && bytes[val_idx] != quote {
                val_idx += 1;
            }
            out.push_str(REDACTED);
            if val_idx < bytes.len() && bytes[val_idx] == quote {
                out.push(quote as char);
                val_idx += 1;
            }
        } else {
            let start = val_idx;
            while val_idx < bytes.len()
                && !matches!(bytes[val_idx], b' ' | b',' | b';' | b'&' | b'}' | b']')
            {
                val_idx += 1;
            }
            if val_idx > start {
                out.push_str(REDACTED);
            }
        }
        i = val_idx;
    }
    out
}

fn match_sensitive_kv_at(input: &str, idx: usize) -> Option<usize> {
    let bytes = input.as_bytes();
    if idx > 0 && bytes[idx - 1].is_ascii_alphanumeric() {
        return None;
    }

    let rest = &input[idx..];
    for key in SENSITIVE_KEYS {
        if rest.len() <= key.len() {
            continue;
        }
        if !rest.as_bytes()[..key.len()].eq_ignore_ascii_case(key.as_bytes()) {
            continue;
        }
        let mut sep = idx + key.len();
        // Optional closing quote for JSON-style `"token": "value"`.
        if sep < bytes.len() && matches!(bytes[sep], b'"' | b'\'') {
            sep += 1;
        }
        if sep < bytes.len() && matches!(bytes[sep], b'=' | b':') {
            return Some(sep + 1);
        }
    }
    None
}

fn truncate_utf8(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_owned();
    }
    let limit = max_bytes.saturating_sub(3);
    let mut end = limit.min(input.len());
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + 3);
    out.push_str(&input[..end]);
    out.push_str("...");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn io_error_classification_distinguishes_timeout_queue_full_and_peer_closed() {
        let timeout_reason = DisconnectReason::from_io_error_kind(io::ErrorKind::TimedOut);
        let would_block_reason = DisconnectReason::from_io_error_kind(io::ErrorKind::WouldBlock);
        let eof_reason = DisconnectReason::from_io_error_kind(io::ErrorKind::UnexpectedEof);
        let reset_reason = DisconnectReason::from_io_error_kind(io::ErrorKind::ConnectionReset);
        let pipe_reason = DisconnectReason::from_io_error_kind(io::ErrorKind::BrokenPipe);
        let other_reason = DisconnectReason::from_io_error(&io::Error::other("disk"));
        let queue_reason = DisconnectReason::QueueFull;

        assert_eq!(timeout_reason, DisconnectReason::Timeout);
        assert_eq!(would_block_reason, DisconnectReason::Timeout);
        assert!(timeout_reason.is_timeout());
        assert!(!timeout_reason.is_backpressure());
        assert!(!timeout_reason.is_peer_closed());

        assert!(queue_reason.is_backpressure());
        assert!(!queue_reason.is_timeout());
        assert!(!queue_reason.is_peer_closed());

        assert_eq!(eof_reason, DisconnectReason::PeerClosed);
        assert_eq!(reset_reason, DisconnectReason::PeerClosed);
        assert!(eof_reason.is_peer_closed());
        assert!(!eof_reason.is_timeout());
        assert!(!eof_reason.is_backpressure());

        assert_eq!(pipe_reason, DisconnectReason::BrokenPipe);
        assert_eq!(other_reason, DisconnectReason::IoError);
    }

    #[test]
    fn format_and_parse_round_trip_single_line_json() {
        let events = [
            DisconnectEvent::new(
                1_700_000_000_100,
                "conn-timeout-1",
                DisconnectSide::TuiClient,
                "read_frame",
                DisconnectReason::Timeout,
                Some("ETIMEDOUT"),
            ),
            DisconnectEvent::new(
                1_700_000_000_200,
                "conn-queue-2",
                DisconnectSide::Daemon,
                "broadcast",
                DisconnectReason::QueueFull,
                Some("queue_cap_64"),
            ),
            DisconnectEvent::new(
                1_700_000_000_300,
                "conn-eof-3",
                DisconnectSide::TuiClient,
                "read_line",
                DisconnectReason::PeerClosed,
                None,
            ),
        ];

        for event in &events {
            let line = format_disconnect_line(event);
            assert!(!line.contains('\n'), "must be single-line JSON: {line}");
            assert!(!line.contains('\r'), "must not contain CR: {line}");

            let parsed = parse_disconnect_line(&line).expect("formatted line must parse");
            assert_eq!(&parsed, event);
        }
    }

    #[test]
    fn serialized_json_distinguishes_timeout_queue_full_and_peer_closed() {
        let timeout_line = format_disconnect_line(&DisconnectEvent::new(
            100,
            "c1",
            DisconnectSide::Daemon,
            "heartbeat",
            DisconnectReason::Timeout,
            Some("idle_30s"),
        ));
        let queue_line = format_disconnect_line(&DisconnectEvent::new(
            200,
            "c2",
            DisconnectSide::Daemon,
            "broadcast",
            DisconnectReason::QueueFull,
            Some("cap_64"),
        ));
        let closed_line = format_disconnect_line(&DisconnectEvent::new(
            300,
            "c3",
            DisconnectSide::TuiClient,
            "read_envelope",
            DisconnectReason::PeerClosed,
            Some("eof"),
        ));

        let timeout_json: serde_json::Value = serde_json::from_str(&timeout_line).unwrap();
        let queue_json: serde_json::Value = serde_json::from_str(&queue_line).unwrap();
        let closed_json: serde_json::Value = serde_json::from_str(&closed_line).unwrap();

        assert_eq!(timeout_json["reason"], "timeout");
        assert_eq!(queue_json["reason"], "queue_full");
        assert_eq!(closed_json["reason"], "peer_closed");
        assert_eq!(timeout_json["side"], "daemon");
        assert_eq!(closed_json["side"], "tui_client");
    }

    #[test]
    fn parse_disconnect_line_rejects_invalid_and_multiline_inputs() {
        assert!(parse_disconnect_line("").is_none());
        assert!(parse_disconnect_line("   \n  ").is_none());
        assert!(parse_disconnect_line("not json").is_none());

        let valid = format_disconnect_line(&DisconnectEvent::new(
            1,
            "c1",
            DisconnectSide::Daemon,
            "write_line",
            DisconnectReason::BrokenPipe,
            None,
        ));
        // Trailing newline from BufRead::read_line is tolerated.
        assert!(parse_disconnect_line(&format!("{valid}\n")).is_some());
        // Embedded newline spanning two JSON records is rejected.
        let two_lines = format!("{valid}\n{valid}");
        assert!(parse_disconnect_line(&two_lines).is_none());
    }

    #[test]
    fn correlate_disconnects_matches_both_sides_by_conn_id() {
        let daemon_events = vec![
            DisconnectEvent::new(
                2_000,
                "conn-agree",
                DisconnectSide::Daemon,
                "heartbeat",
                DisconnectReason::Timeout,
                Some("pong_timeout"),
            ),
            DisconnectEvent::new(
                1_000,
                "conn-backpressure",
                DisconnectSide::Daemon,
                "broadcast",
                DisconnectReason::QueueFull,
                Some("queue_cap_64"),
            ),
            DisconnectEvent::new(
                3_000,
                "conn-daemon-only",
                DisconnectSide::Daemon,
                "write_line",
                DisconnectReason::BrokenPipe,
                Some("EPIPE"),
            ),
        ];

        let client_events = vec![
            DisconnectEvent::new(
                1_005,
                "conn-backpressure",
                DisconnectSide::TuiClient,
                "read_frame",
                DisconnectReason::PeerClosed,
                Some("eof"),
            ),
            DisconnectEvent::new(
                2_010,
                "conn-agree",
                DisconnectSide::TuiClient,
                "read_frame",
                DisconnectReason::Timeout,
                Some("ETIMEDOUT"),
            ),
            DisconnectEvent::new(
                4_000,
                "conn-client-only",
                DisconnectSide::TuiClient,
                "connect",
                DisconnectReason::IoError,
                Some("ECONNREFUSED"),
            ),
        ];

        let correlated = correlate_disconnects(&daemon_events, &client_events);
        assert_eq!(correlated.len(), 4);

        assert_eq!(correlated[0].conn_id, "conn-backpressure");
        assert!(correlated[0].is_paired());
        assert_eq!(
            correlated[0].daemon_event.as_ref().unwrap().reason,
            DisconnectReason::QueueFull
        );
        assert_eq!(
            correlated[0].client_event.as_ref().unwrap().reason,
            DisconnectReason::PeerClosed
        );
        assert_eq!(correlated[0].agreed_reason, None);

        assert_eq!(correlated[1].conn_id, "conn-agree");
        assert!(correlated[1].is_paired());
        assert_eq!(correlated[1].agreed_reason, Some(DisconnectReason::Timeout));

        assert_eq!(correlated[2].conn_id, "conn-daemon-only");
        assert!(!correlated[2].is_paired());
        assert!(correlated[2].daemon_event.is_some());
        assert!(correlated[2].client_event.is_none());
        assert_eq!(correlated[2].agreed_reason, None);

        assert_eq!(correlated[3].conn_id, "conn-client-only");
        assert!(!correlated[3].is_paired());
        assert!(correlated[3].daemon_event.is_none());
        assert!(correlated[3].client_event.is_some());
        assert_eq!(correlated[3].agreed_reason, None);
    }

    #[test]
    fn correlate_disconnects_keeps_earliest_duplicate_per_side() {
        let daemon_events = vec![
            DisconnectEvent::new(
                5_000,
                "conn-dup",
                DisconnectSide::Daemon,
                "cleanup",
                DisconnectReason::IoError,
                None,
            ),
            DisconnectEvent::new(
                4_500,
                "conn-dup",
                DisconnectSide::Daemon,
                "broadcast",
                DisconnectReason::QueueFull,
                Some("cap_64"),
            ),
        ];
        let client_events = vec![DisconnectEvent::new(
            4_510,
            "conn-dup",
            DisconnectSide::TuiClient,
            "read_line",
            DisconnectReason::QueueFull,
            None,
        )];

        let correlated = correlate_disconnects(&daemon_events, &client_events);
        assert_eq!(correlated.len(), 1);
        assert_eq!(
            correlated[0].daemon_event.as_ref().unwrap().timestamp_ms,
            4_500
        );
        assert_eq!(
            correlated[0].agreed_reason,
            Some(DisconnectReason::QueueFull)
        );
    }

    #[test]
    fn sanitized_output_contains_no_payload_or_credential_fields() {
        let dirty = DisconnectEvent {
            timestamp_ms: 9_999,
            conn_id: "conn-1 token=super_secret_token_999".to_owned(),
            side: DisconnectSide::Daemon,
            operation: "broadcast\n{\"injected\":true} Bearer eyJhbGciOiJIUzI1NiJ9.abc.def"
                .to_owned(),
            reason: DisconnectReason::IoError,
            detail_code: Some(
                "sk-ant-api03-verysecretvalue12345 payload=\"user private prompt\" api_key=sk-proj-abcdef123456"
                    .to_owned(),
            ),
        };

        let line = format_disconnect_line(&dirty);
        assert!(!line.contains('\n'));
        assert!(!line.contains('\r'));
        assert!(!line.contains("super_secret_token_999"));
        assert!(!line.contains("eyJhbGciOiJIUzI1NiJ9"));
        assert!(!line.contains("verysecretvalue12345"));
        assert!(!line.contains("user private prompt"));
        assert!(!line.contains("abcdef123456"));
        assert!(line.contains("[REDACTED]"));

        let obj: serde_json::Map<String, serde_json::Value> = serde_json::from_str(&line).unwrap();
        let keys: BTreeSet<&str> = obj.keys().map(String::as_str).collect();
        let expected_keys: BTreeSet<&str> = [
            "timestamp_ms",
            "conn_id",
            "side",
            "operation",
            "reason",
            "detail_code",
        ]
        .into_iter()
        .collect();
        assert_eq!(keys, expected_keys);

        for forbidden in [
            "payload",
            "message",
            "content",
            "body",
            "token",
            "secret",
            "password",
            "authorization",
            "api_key",
            "credentials",
        ] {
            assert!(
                !obj.contains_key(forbidden),
                "unexpected schema field `{forbidden}` in {line}"
            );
        }
    }

    #[test]
    fn sanitization_preserves_safe_identifiers_and_strips_oversized_payloads() {
        let safe = DisconnectEvent::new(
            123,
            "550e8400-e29b-41d4-a716-446655440000",
            DisconnectSide::TuiClient,
            "auth_handshake",
            DisconnectReason::PeerClosed,
            Some("disk-io-timeout"),
        );
        assert_eq!(safe.conn_id, "550e8400-e29b-41d4-a716-446655440000");
        assert_eq!(safe.operation, "auth_handshake");
        assert_eq!(safe.detail_code.as_deref(), Some("disk-io-timeout"));

        let oversized_payload = "x".repeat(500);
        let bounded = DisconnectEvent::new(
            124,
            "conn-bound",
            DisconnectSide::Daemon,
            "write_frame",
            DisconnectReason::IoError,
            Some(&oversized_payload),
        );
        let detail = bounded.detail_code.expect("truncated detail remains Some");
        assert!(detail.len() <= MAX_DETAIL_CODE_LEN);
        assert!(detail.ends_with("..."));

        let blank_detail = DisconnectEvent::new(
            125,
            "conn-blank",
            DisconnectSide::Daemon,
            "read_frame",
            DisconnectReason::PeerClosed,
            Some("   \n\t  "),
        );
        assert_eq!(blank_detail.detail_code, None);
    }
}
