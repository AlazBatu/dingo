//! Stdio MCP client-facing endpoint. All authorization and execution remain in the daemon.
use super::{next_req_id, parse_server_line, send_client_request, ClientRequest, ServerMessage};
use dingo_core::session_tools::is_approval_scope;
use dingo_core::transport::LocalStream;
use serde_json::{json, Value};
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;
use std::time::Duration;

fn call(socket: &Path, turn: &str, params: &Value) -> Result<String, String> {
    let mut stream =
        LocalStream::connect(socket).map_err(|e| format!("Dingo daemon unavailable: {e}"))?;
    // The user may answer a permission question much later.
    let timeout = (!is_approval_scope(turn)).then_some(Duration::from_secs(620));
    stream
        .set_read_timeout(timeout)
        .map_err(|e| e.to_string())?;
    let rid = next_req_id();
    send_client_request(
        &mut stream,
        &rid,
        ClientRequest::SessionTool {
            turn: turn.to_owned(),
            name: params["name"]
                .as_str()
                .ok_or("missing tool name")?
                .to_owned(),
            arguments: params.get("arguments").cloned().unwrap_or(json!({})),
        },
    )
    .map_err(|e| e.to_string())?;
    for line in BufReader::new(stream).lines() {
        if let Some((Some(id), msg)) = parse_server_line(&line.map_err(|e| e.to_string())?) {
            if id == rid {
                return match msg {
                    ServerMessage::SessionToolResult { output } => Ok(output),
                    ServerMessage::Error { message } => Err(message),
                    _ => Err("unexpected daemon response".into()),
                };
            }
        }
    }
    Err("Dingo daemon disconnected".into())
}

pub fn serve(socket: &Path, turn: &str, browser: bool) -> Result<(), String> {
    let mut schemas = if turn.starts_with("browser-") {
        json!([])
    } else if turn.starts_with("board-") {
        Value::Array(dingo_core::session_tools::chat_schemas())
    } else if is_approval_scope(turn) {
        dingo_core::session_tools::approval_schemas()
    } else {
        dingo_core::session_tools::schemas()
    };
    if browser {
        if let Some(tools) = schemas.as_array_mut() {
            tools.push(dingo_core::browser::schema("inputSchema"));
        }
    }
    serve_stdio(schemas, |params| call(socket, turn, params))
}

/// Serves the daemon-less delegation tools; each call runs a tracked `dingo dispatch`.
pub fn serve_dispatch(data_dir: &Path, parent: &str) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    serve_stdio(dingo_core::session_tools::dispatch_schemas(), |params| {
        let name = params["name"].as_str().ok_or("missing tool name")?;
        let arguments = params.get("arguments").cloned().unwrap_or(json!({}));
        dingo_core::session_tools::dispatch_call(&exe, data_dir, parent, name, &arguments)
    })
}

fn serve_stdio(
    tools: Value,
    call: impl Fn(&Value) -> Result<String, String>,
) -> Result<(), String> {
    for line in io::stdin().lock().lines() {
        let raw = line.map_err(|e| e.to_string())?;
        if raw.trim().is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(err) => {
                let reply = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": {"code": -32700, "message": format!("Parse error: {err}")}
                });
                writeln!(io::stdout().lock(), "{reply}").map_err(|e| e.to_string())?;
                continue;
            }
        };
        let Some(id) = req.get("id") else { continue };
        let mut reply = json!({"jsonrpc":"2.0","id":id});
        let params = &req["params"];
        reply["result"] = match req["method"].as_str().unwrap_or("") {
            "initialize" => {
                json!({"protocolVersion":"2025-03-26","capabilities":{"tools":{}},"serverInfo":{"name":"dingo","version":env!("CARGO_PKG_VERSION")}})
            }
            "ping" => json!({}),
            "tools/list" => json!({ "tools": tools }),
            "tools/call" => {
                let result = call(params);
                let failed = result.is_err();
                json!({"content":[{"type":"text","text":result.unwrap_or_else(|e|e)}],"isError":failed})
            }
            _ => Value::Null,
        };
        if reply["result"].is_null() {
            reply = json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}});
        }
        writeln!(io::stdout().lock(), "{reply}").map_err(|e| e.to_string())?;
    }
    Ok(())
}
