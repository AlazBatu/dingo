use std::time::Duration;

use dingo_core::server::{ClientEnvelope, ServerEnvelope, PROTOCOL_VERSION};

use super::*;

/// Write timeout applied to the daemon socket so a wedged pipe surfaces as an
/// error (and a reconnect) instead of blocking the UI thread forever.
pub(crate) const SOCKET_WRITE_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) enum ReaderMsg {
    /// With the ID of the request that it answers, if it answers one of this window.
    Server(Option<String>, Box<ServerMessage>),
    Disconnected(String),
}

/// Error returned when writing a request to the daemon fails.
pub(crate) struct SendFailure {
    pub(crate) message: String,
    /// `true` when the underlying socket is broken and a reconnect is warranted.
    pub(crate) broken: bool,
}

fn classify_write_error(err: std::io::Error) -> SendFailure {
    let broken = matches!(
        err.kind(),
        std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::NotConnected
            | std::io::ErrorKind::UnexpectedEof
            | std::io::ErrorKind::TimedOut
    );
    let message = if err.kind() == std::io::ErrorKind::TimedOut {
        format!(
            "daemon write timed out after {}s: {err}",
            SOCKET_WRITE_TIMEOUT.as_secs()
        )
    } else {
        format!("failed to send to daemon: {err}")
    };
    SendFailure { message, broken }
}

/// Applies the bounded write timeout to a daemon namespace socket.
pub(crate) fn configure_write_timeout(stream: &LocalStream) -> Result<(), String> {
    stream
        .set_write_timeout(Some(SOCKET_WRITE_TIMEOUT))
        .map_err(|e| format!("cannot set daemon socket write timeout: {e}"))
}

/// Serializes `req` inside a [`ClientEnvelope`] and writes it as one NDJSON line. The daemon
/// repeats `req_id` in its answers.
pub(crate) fn send_request_checked(
    writer: &mut LocalStream,
    req: &ClientRequest,
    req_id: Option<String>,
) -> Result<(), SendFailure> {
    let envelope = ClientEnvelope {
        req_id,
        protocol_version: Some(PROTOCOL_VERSION),
        request: req.clone(),
    };
    let line = serde_json::to_string(&envelope).map_err(|e| SendFailure {
        message: e.to_string(),
        broken: false,
    })?;
    writeln!(writer, "{line}").map_err(classify_write_error)?;
    writer.flush().map_err(classify_write_error)
}

/// Decodes one NDJSON line into a [`ServerMessage`] and the ID of the request it answers.
///
/// New daemons emit a [`ServerEnvelope`]; legacy daemons emit a bare
/// `ServerMessage`, so both are accepted.
pub(crate) fn decode_server_line(trimmed: &str) -> Option<(Option<String>, ServerMessage)> {
    if let Ok(envelope) = serde_json::from_str::<ServerEnvelope>(trimmed) {
        return Some((envelope.req_id, envelope.message));
    }
    let message = serde_json::from_str::<ServerMessage>(trimmed).ok()?;
    Some((None, message))
}
