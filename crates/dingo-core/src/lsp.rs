//! Minimal Language Server Protocol (LSP) client for post-edit live diagnostics.
//!
//! Dingo only needs one thing from an LSP server: after an agent edits a file, ask the
//! language server whether that file still type-checks. This module therefore implements a
//! deliberately small subset of LSP over stdio:
//!
//! 1. [`server_for_path`] maps a file extension to a language server invocation.
//! 2. [`encode_lsp_message`] / [`read_lsp_message`] implement the `Content-Length` framing.
//! 3. [`collect_diagnostics_for_file`] spawns the server, performs the
//!    `initialize` / `initialized` / `textDocument/didOpen` handshake, waits for the first
//!    `textDocument/publishDiagnostics` for the file, and shuts the server down.
//! 4. [`parse_publish_diagnostics`] converts the notification into [`LspDiagnostic`] values
//!    and [`format_diagnostics_summary`] renders them for agent-facing output.
//!
//! Line and column numbers in [`LspDiagnostic`] are 1-based so they can be shown to humans
//! and dropped into `file:line:column` references without adjustment.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use thiserror::Error;

/// Language families that Dingo knows how to drive an LSP server for.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum LspLanguage {
    Rust,
    TypeScript,
    Python,
}

impl LspLanguage {
    /// The `languageId` used in `textDocument/didOpen`.
    pub fn id(self) -> &'static str {
        match self {
            LspLanguage::Rust => "rust",
            LspLanguage::TypeScript => "typescript",
            LspLanguage::Python => "python",
        }
    }
}

/// How to start one language server.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct LspServerSpec {
    pub language: LspLanguage,
    pub binary: String,
    pub args: Vec<String>,
}

/// LSP diagnostic severity (wire values 1..=4).
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum DiagnosticSeverity {
    Error,
    Warning,
    Information,
    Hint,
}

impl DiagnosticSeverity {
    fn from_wire(value: Option<u64>) -> Self {
        match value {
            Some(2) => DiagnosticSeverity::Warning,
            Some(3) => DiagnosticSeverity::Information,
            Some(4) => DiagnosticSeverity::Hint,
            // LSP lets the server omit the field; clients conventionally treat it as an error.
            _ => DiagnosticSeverity::Error,
        }
    }
}

impl std::fmt::Display for DiagnosticSeverity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = match self {
            DiagnosticSeverity::Error => "error",
            DiagnosticSeverity::Warning => "warning",
            DiagnosticSeverity::Information => "info",
            DiagnosticSeverity::Hint => "hint",
        };
        f.write_str(text)
    }
}

/// One diagnostic reported by a language server, normalised to 1-based positions.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct LspDiagnostic {
    pub file: PathBuf,
    /// 1-based line number.
    pub line: u32,
    /// 1-based column (UTF-16 code unit offset from LSP, incremented by one).
    pub column: u32,
    pub severity: DiagnosticSeverity,
    pub code: Option<String>,
    pub message: String,
    pub source: Option<String>,
}

/// Failures produced while driving a language server.
#[derive(Debug, Error)]
pub enum LspError {
    #[error("lsp io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("lsp json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("failed to spawn language server `{binary}`: {source}")]
    Spawn {
        binary: String,
        #[source]
        source: std::io::Error,
    },
    #[error("language server closed the connection unexpectedly")]
    ServerClosed,
    #[error("timed out waiting for diagnostics from the language server")]
    Timeout,
    #[error("lsp protocol error: {0}")]
    Protocol(String),
}

/// Pick the language server for a file path based on its extension.
pub fn server_for_path(path: &Path) -> Option<LspServerSpec> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    let (language, binary, args): (LspLanguage, &str, &[&str]) = match ext.as_str() {
        "rs" => (LspLanguage::Rust, "rust-analyzer", &[]),
        "ts" | "tsx" | "js" | "jsx" => (
            LspLanguage::TypeScript,
            "typescript-language-server",
            &["--stdio"],
        ),
        "py" => (LspLanguage::Python, "pyright-langserver", &["--stdio"]),
        _ => return None,
    };
    Some(LspServerSpec {
        language,
        binary: binary.to_string(),
        args: args.iter().map(|arg| (*arg).to_string()).collect(),
    })
}

/// Encode a JSON-RPC payload using LSP `Content-Length` framing.
pub fn encode_lsp_message(payload: &Value) -> Vec<u8> {
    let body = serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec());
    let mut framed = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    framed.extend_from_slice(&body);
    framed
}

/// Read one LSP frame. Returns `Ok(None)` on a clean end of stream before any header byte.
pub fn read_lsp_message<R: BufRead>(reader: &mut R) -> Result<Option<Value>, LspError> {
    let mut content_length: Option<usize> = None;
    let mut saw_header = false;

    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line)?;
        if read == 0 {
            // EOF while waiting for (or inside) a header block is only clean before anything
            // was read at all.
            return if saw_header || content_length.is_some() {
                Err(LspError::ServerClosed)
            } else {
                Ok(None)
            };
        }
        saw_header = true;

        let header = line.trim_end_matches(['\r', '\n']);
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                let parsed = value.trim().parse::<usize>().map_err(|_| {
                    LspError::Protocol(format!("invalid Content-Length header: {value}"))
                })?;
                content_length = Some(parsed);
            }
        }
    }

    let length = content_length
        .ok_or_else(|| LspError::Protocol("missing Content-Length header".to_string()))?;

    let mut body = vec![0u8; length];
    reader.read_exact(&mut body)?;
    let value = serde_json::from_slice(&body)?;
    Ok(Some(value))
}

/// Parse a `textDocument/publishDiagnostics` notification into a file path and diagnostics.
///
/// Returns `None` when `msg` is a different notification or is missing required fields.
pub fn parse_publish_diagnostics(msg: &Value) -> Option<(PathBuf, Vec<LspDiagnostic>)> {
    if msg.get("method").and_then(Value::as_str)? != "textDocument/publishDiagnostics" {
        return None;
    }
    let params = msg.get("params")?;

    let file = match params.get("uri").and_then(Value::as_str) {
        Some(uri) => uri_to_path(uri)?,
        None => PathBuf::from(params.get("file").and_then(Value::as_str)?),
    };

    let diagnostics = params
        .get("diagnostics")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| parse_diagnostic(item, &file))
                .collect()
        })
        .unwrap_or_default();

    Some((file, diagnostics))
}

fn parse_diagnostic(value: &Value, file: &Path) -> Option<LspDiagnostic> {
    let start = value.get("range")?.get("start")?;
    let line = u32::try_from(start.get("line")?.as_u64()?)
        .ok()?
        .saturating_add(1);
    let column = u32::try_from(start.get("character")?.as_u64()?)
        .ok()?
        .saturating_add(1);
    let message = value.get("message")?.as_str()?.to_string();

    let code = value.get("code").and_then(|code| match code {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    });
    let source = value
        .get("source")
        .and_then(Value::as_str)
        .map(str::to_string);

    Some(LspDiagnostic {
        file: file.to_path_buf(),
        line,
        column,
        severity: DiagnosticSeverity::from_wire(value.get("severity").and_then(Value::as_u64)),
        code,
        message,
        source,
    })
}

/// Render diagnostics as one `severity[code] file:line:col: message (source)` line each.
pub fn format_diagnostics_summary(diagnostics: &[LspDiagnostic]) -> String {
    if diagnostics.is_empty() {
        return "No diagnostics.".to_string();
    }

    let lines: Vec<String> = diagnostics
        .iter()
        .map(|diagnostic| {
            let tag = match &diagnostic.code {
                Some(code) => format!("{}[{code}]", diagnostic.severity),
                None => diagnostic.severity.to_string(),
            };
            let message = diagnostic.message.replace('\n', " ");
            let mut line = format!(
                "{tag} {}:{}:{}: {}",
                diagnostic.file.display(),
                diagnostic.line,
                diagnostic.column,
                message.trim()
            );
            if let Some(source) = &diagnostic.source {
                line.push_str(&format!(" ({source})"));
            }
            line
        })
        .collect();

    lines.join("\n")
}

/// Start a language server for `file`, open the document and return the first diagnostic set.
///
/// `file` may be absolute or relative to `root`. The server is always terminated before the
/// function returns, even on error or timeout.
pub fn collect_diagnostics_for_file(
    spec: &LspServerSpec,
    root: &Path,
    file: &Path,
    timeout: Duration,
) -> Result<Vec<LspDiagnostic>, LspError> {
    let candidate = if file.is_absolute() {
        file.to_path_buf()
    } else {
        root.join(file)
    };
    let file_path = std::fs::canonicalize(&candidate).unwrap_or(candidate);
    let text = std::fs::read_to_string(&file_path)?;
    let file_uri = path_to_uri(&file_path);
    let root_path = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let root_uri = path_to_uri(&root_path);

    let mut command = Command::new(&spec.binary);
    command.args(&spec.args).current_dir(root);
    crate::process::configure_process_group(&mut command);

    let child =
        crate::process::spawn_command(command, Stdio::piped(), Stdio::piped(), Stdio::null())
            .and_then(crate::process::ChildProcessGroupGuard::try_new)
            .map_err(|source| LspError::Spawn {
                binary: spec.binary.clone(),
                source,
            })?;
    let mut guard = ChildGuard { child };

    let mut stdin =
        guard.child_mut().stdin.take().ok_or_else(|| {
            LspError::Protocol("language server stdin was not captured".to_string())
        })?;
    let stdout =
        guard.child_mut().stdout.take().ok_or_else(|| {
            LspError::Protocol("language server stdout was not captured".to_string())
        })?;

    let (sender, receiver) = mpsc::channel();
    let reader = thread::spawn(move || {
        let mut reader = std::io::BufReader::new(stdout);
        loop {
            match read_lsp_message(&mut reader) {
                Ok(Some(message)) => {
                    if sender.send(Ok(message)).is_err() {
                        break;
                    }
                }
                Ok(None) => {
                    let _ = sender.send(Err(LspError::ServerClosed));
                    break;
                }
                Err(error) => {
                    let _ = sender.send(Err(error));
                    break;
                }
            }
        }
    });

    let deadline = Instant::now() + timeout;
    let outcome = run_handshake(
        &mut stdin, &receiver, deadline, spec, &file_path, &file_uri, &root_uri, &text,
    );

    // Best-effort orderly shutdown: shutdown request, exit notification, then reap.
    let _ = send_message(
        &mut stdin,
        &json!({"jsonrpc": "2.0", "id": 2, "method": "shutdown", "params": null}),
    );
    let _ = send_message(
        &mut stdin,
        &json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    );
    drop(stdin);
    guard.terminate();
    let _ = reader.join();

    outcome
}

fn initialize_request(root_uri: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "processId": null,
            "clientInfo": { "name": "dingo", "version": env!("CARGO_PKG_VERSION") },
            "rootUri": root_uri,
            "capabilities": { "textDocument": { "publishDiagnostics": {} } },
            "workspaceFolders": [ { "uri": root_uri, "name": "workspace" } ]
        }
    })
}

fn did_open_notification(file_uri: &str, language: LspLanguage, text: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {
            "textDocument": {
                "uri": file_uri,
                "languageId": language.id(),
                "version": 1,
                "text": text
            }
        }
    })
}

#[allow(clippy::too_many_arguments)]
fn run_handshake(
    stdin: &mut impl Write,
    receiver: &mpsc::Receiver<Result<Value, LspError>>,
    deadline: Instant,
    spec: &LspServerSpec,
    file_path: &Path,
    file_uri: &str,
    root_uri: &str,
    text: &str,
) -> Result<Vec<LspDiagnostic>, LspError> {
    send_message(stdin, &initialize_request(root_uri))?;

    // Some servers answer `initialize` before publishing; others publish immediately. Accept
    // either, but never block past the shared deadline.
    loop {
        let Some(message) = receive(receiver, deadline)? else {
            return Err(LspError::ServerClosed);
        };
        if message.get("id").and_then(Value::as_u64) == Some(1)
            && (message.get("result").is_some() || message.get("error").is_some())
        {
            break;
        }
        if let Some(diagnostics) = matching_publish(&message, file_path) {
            return Ok(diagnostics);
        }
    }

    send_message(
        stdin,
        &json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
    )?;
    send_message(stdin, &did_open_notification(file_uri, spec.language, text))?;

    loop {
        let Some(message) = receive(receiver, deadline)? else {
            return Err(LspError::ServerClosed);
        };
        if let Some(diagnostics) = matching_publish(&message, file_path) {
            return Ok(diagnostics);
        }
    }
}

fn matching_publish(message: &Value, file_path: &Path) -> Option<Vec<LspDiagnostic>> {
    let (reported, diagnostics) = parse_publish_diagnostics(message)?;
    if paths_match(&reported, file_path) {
        Some(diagnostics)
    } else {
        None
    }
}

fn receive(
    receiver: &mpsc::Receiver<Result<Value, LspError>>,
    deadline: Instant,
) -> Result<Option<Value>, LspError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(LspError::Timeout);
    }
    match receiver.recv_timeout(remaining) {
        Ok(Ok(message)) => Ok(Some(message)),
        Ok(Err(error)) => Err(error),
        Err(RecvTimeoutError::Timeout) => Err(LspError::Timeout),
        // Reader thread ended without an error terminator; treat as a clean close.
        Err(RecvTimeoutError::Disconnected) => Ok(None),
    }
}

fn send_message(writer: &mut impl Write, message: &Value) -> Result<(), LspError> {
    writer.write_all(&encode_lsp_message(message))?;
    writer.flush()?;
    Ok(())
}

fn paths_match(left: &Path, right: &Path) -> bool {
    let normalise =
        |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    normalise(left) == normalise(right)
}

fn path_to_uri(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let mut uri = String::from("file://");
    if !raw.starts_with('/') {
        uri.push('/');
    }
    for byte in raw.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' | b':' => {
                uri.push(char::from(byte));
            }
            other => uri.push_str(&format!("%{other:02X}")),
        }
    }
    uri
}

fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let bytes = percent_decode(rest);
    let decoded = String::from_utf8(bytes).ok()?;
    #[cfg(windows)]
    {
        let bytes = decoded.as_bytes();
        if bytes.len() >= 3
            && bytes[0] == b'/'
            && bytes[1].is_ascii_alphabetic()
            && bytes[2] == b':'
        {
            return Some(PathBuf::from(&decoded[1..]));
        }
    }
    Some(PathBuf::from(decoded))
}

fn percent_decode(input: &str) -> Vec<u8> {
    let raw = input.as_bytes();
    let mut out = Vec::with_capacity(raw.len());
    let mut index = 0;
    while index < raw.len() {
        if raw[index] == b'%' && index + 3 <= raw.len() {
            if let Ok(byte) = u8::from_str_radix(&input[index + 1..index + 3], 16) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(raw[index]);
        index += 1;
    }
    out
}

/// Owns the child so every early return path kills the language server process tree.
struct ChildGuard {
    child: crate::process::ChildProcessGroupGuard,
}

impl ChildGuard {
    fn child_mut(&mut self) -> &mut std::process::Child {
        self.child
            .child_mut()
            .expect("language server child consumed")
    }

    /// Give the server a brief moment to exit after the `exit` notification, then kill its tree.
    fn terminate(&mut self) {
        let give_up = Instant::now() + Duration::from_millis(100);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < give_up => thread::sleep(Duration::from_millis(5)),
                _ => break,
            }
        }
        self.child.terminate_and_wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[cfg(unix)]
    fn temp_dir(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        std::fs::canonicalize(&dir).expect("canonicalize temp dir")
    }

    #[test]
    fn file_uri_normalizes_windows_separators_and_spaces() {
        assert_eq!(
            path_to_uri(Path::new(r"C:\Users\a b\proj\lib.rs")),
            "file:///C:/Users/a%20b/proj/lib.rs"
        );
        assert_eq!(
            path_to_uri(Path::new("/tmp/proj/lib.rs")),
            "file:///tmp/proj/lib.rs"
        );
    }

    fn diagnostic_message(uri: &str) -> Value {
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {
                "uri": uri,
                "diagnostics": [
                    {
                        "range": {
                            "start": { "line": 4, "character": 2 },
                            "end": { "line": 4, "character": 9 }
                        },
                        "severity": 1,
                        "code": "E0308",
                        "source": "rust-analyzer",
                        "message": "mismatched types: expected `u8`, found `String`"
                    },
                    {
                        "range": {
                            "start": { "line": 0, "character": 0 },
                            "end": { "line": 0, "character": 1 }
                        },
                        "severity": 2,
                        "message": "unused variable: `x`\nremove it"
                    }
                ]
            }
        })
    }

    #[test]
    fn framing_round_trip() {
        let payload = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "textDocument/publishDiagnostics",
            "params": { "uri": "file:///tmp/a b.rs", "diagnostics": [] }
        });
        let framed = encode_lsp_message(&payload);
        let header_end = framed
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .expect("header terminator");
        let header = std::str::from_utf8(&framed[..header_end]).expect("utf8 header");
        let declared: usize = header
            .strip_prefix("Content-Length: ")
            .expect("content length header")
            .parse()
            .expect("numeric length");
        assert_eq!(declared, framed.len() - header_end - 4);

        let mut reader = Cursor::new(framed);
        let decoded = read_lsp_message(&mut reader)
            .expect("read frame")
            .expect("frame present");
        assert_eq!(decoded, payload);
        assert!(read_lsp_message(&mut reader).expect("clean eof").is_none());
    }

    #[test]
    fn framing_accepts_case_insensitive_headers() {
        let body = br#"{"jsonrpc":"2.0","id":1,"result":null}"#;
        let raw = format!("content-length: {}\r\n\r\n", body.len()).into_bytes();
        let mut reader = Cursor::new([raw, body.to_vec()].concat());
        let decoded = read_lsp_message(&mut reader)
            .expect("read frame")
            .expect("frame present");
        assert_eq!(decoded["id"], json!(1));
    }

    #[test]
    fn framing_reports_missing_length() {
        let mut reader = Cursor::new(b"Content-Type: application/json\r\n\r\n{}".to_vec());
        match read_lsp_message(&mut reader) {
            Err(LspError::Protocol(message)) => assert!(message.contains("Content-Length")),
            other => panic!("expected protocol error, got {other:?}"),
        }
    }

    #[test]
    fn language_detection_maps_extensions() {
        let rust = server_for_path(Path::new("src/main.rs")).expect("rust spec");
        assert_eq!(rust.language, LspLanguage::Rust);
        assert_eq!(rust.binary, "rust-analyzer");
        assert!(rust.args.is_empty());

        for path in ["a.ts", "a.tsx", "a.js", "a.jsx", "dir/B.JSX"] {
            let spec = server_for_path(Path::new(path)).expect("typescript spec");
            assert_eq!(spec.language, LspLanguage::TypeScript, "path {path}");
            assert_eq!(spec.binary, "typescript-language-server");
            assert_eq!(spec.args, vec!["--stdio".to_string()]);
        }

        let python = server_for_path(Path::new("pkg/tool.py")).expect("python spec");
        assert_eq!(python.language, LspLanguage::Python);
        assert_eq!(python.binary, "pyright-langserver");
        assert_eq!(python.args, vec!["--stdio".to_string()]);

        assert!(server_for_path(Path::new("README.md")).is_none());
        assert!(server_for_path(Path::new("Makefile")).is_none());
    }

    #[test]
    fn parses_publish_diagnostics_notification() {
        let uri = "file:///repo/src/main.rs";
        let (file, diagnostics) =
            parse_publish_diagnostics(&diagnostic_message(uri)).expect("notification parsed");
        assert_eq!(file, PathBuf::from("/repo/src/main.rs"));
        assert_eq!(diagnostics.len(), 2);

        let first = &diagnostics[0];
        assert_eq!(first.file, PathBuf::from("/repo/src/main.rs"));
        assert_eq!(first.line, 5);
        assert_eq!(first.column, 3);
        assert_eq!(first.severity, DiagnosticSeverity::Error);
        assert_eq!(first.code.as_deref(), Some("E0308"));
        assert_eq!(first.source.as_deref(), Some("rust-analyzer"));
        assert!(first.message.contains("mismatched types"));

        let second = &diagnostics[1];
        assert_eq!(second.line, 1);
        assert_eq!(second.column, 1);
        assert_eq!(second.severity, DiagnosticSeverity::Warning);
        assert_eq!(second.code, None);
        assert_eq!(second.source, None);

        let summary = format_diagnostics_summary(&diagnostics);
        assert!(summary.contains("error[E0308] /repo/src/main.rs:5:3:"));
        assert!(summary.contains("(rust-analyzer)"));
        assert!(summary.contains("warning /repo/src/main.rs:1:1:"));
        assert!(
            !summary.contains("remove it\n"),
            "message newlines are flattened"
        );

        assert_eq!(
            format_diagnostics_summary(&[]),
            "No diagnostics.".to_string()
        );
    }

    #[test]
    fn ignores_other_notifications_and_percent_decodes_uris() {
        assert!(parse_publish_diagnostics(&json!({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": { "uri": "https://example.com/x", "diagnostics": [] }
        }))
        .is_none());
        assert!(parse_publish_diagnostics(&json!({
            "jsonrpc": "2.0",
            "method": "window/logMessage",
            "params": {}
        }))
        .is_none());

        let (file, _) = parse_publish_diagnostics(&diagnostic_message(
            "file:///tmp/dir%20with%20space/a%2Bb.rs",
        ))
        .expect("parsed");
        assert_eq!(file, PathBuf::from("/tmp/dir with space/a+b.rs"));
    }

    #[test]
    fn builds_initialize_and_did_open_payloads() {
        let init = initialize_request("file:///repo");
        assert_eq!(init["method"], json!("initialize"));
        assert_eq!(init["params"]["rootUri"], json!("file:///repo"));
        assert_eq!(
            init["params"]["capabilities"]["textDocument"],
            json!({ "publishDiagnostics": {} })
        );

        let open = did_open_notification("file:///repo/a.py", LspLanguage::Python, "print(1)\n");
        assert_eq!(open["method"], json!("textDocument/didOpen"));
        assert_eq!(
            open["params"]["textDocument"]["uri"],
            json!("file:///repo/a.py")
        );
        assert_eq!(
            open["params"]["textDocument"]["languageId"],
            json!("python")
        );
        assert_eq!(open["params"]["textDocument"]["version"], json!(1));
        assert_eq!(open["params"]["textDocument"]["text"], json!("print(1)\n"));
    }

    #[cfg(unix)]
    #[test]
    fn collects_diagnostics_from_mock_server() {
        let root = temp_dir("dingo-lsp-mock");
        let file = root.join("main.rs");
        std::fs::write(&file, "fn main() { let x: u8 = String::new(); }\n").expect("write source");

        let body = diagnostic_message(&path_to_uri(&file)).to_string();
        let init_response = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": { "capabilities": { "textDocumentSync": 1 } }
        })
        .to_string();
        let script = root.join("mock-lsp.sh");
        let script_source = format!(
            "#!/bin/sh\n\
             printf 'Content-Length: {init_length}\\r\\n\\r\\n'\n\
             printf '%s' '{init_body}'\n\
             printf 'Content-Length: {length}\\r\\n\\r\\n'\n\
             printf '%s' '{body}'\n\
             cat > /dev/null\n",
            init_length = init_response.len(),
            init_body = init_response,
            length = body.len(),
            body = body
        );
        std::fs::write(&script, script_source).expect("write mock server");

        let spec = LspServerSpec {
            language: LspLanguage::Rust,
            binary: "sh".to_string(),
            args: vec![script.to_string_lossy().into_owned()],
        };

        let diagnostics = collect_diagnostics_for_file(
            &spec,
            &root,
            Path::new("main.rs"),
            Duration::from_secs(10),
        )
        .expect("diagnostics collected");

        assert_eq!(diagnostics.len(), 2);
        assert_eq!(diagnostics[0].severity, DiagnosticSeverity::Error);
        assert_eq!(diagnostics[0].line, 5);
        assert_eq!(diagnostics[0].file, file);
        assert_eq!(diagnostics[1].severity, DiagnosticSeverity::Warning);

        std::fs::remove_dir_all(&root).ok();
    }

    #[cfg(unix)]
    #[test]
    fn times_out_when_server_never_publishes() {
        let root = temp_dir("dingo-lsp-timeout");
        let file = root.join("main.rs");
        std::fs::write(&file, "fn main() {}\n").expect("write source");

        let script = root.join("silent-lsp.sh");
        std::fs::write(&script, "#!/bin/sh\nexec sleep 30\n").expect("write mock server");

        let spec = LspServerSpec {
            language: LspLanguage::Rust,
            binary: "sh".to_string(),
            args: vec![script.to_string_lossy().into_owned()],
        };

        let started = Instant::now();
        let error = collect_diagnostics_for_file(&spec, &root, &file, Duration::from_millis(250))
            .expect_err("should time out");
        assert!(
            matches!(error, LspError::Timeout),
            "unexpected error: {error:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(5));

        std::fs::remove_dir_all(&root).ok();
    }
}
