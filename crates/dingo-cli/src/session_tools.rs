//! Stdio MCP client-facing endpoint. All authorization and execution remain in the daemon.
use super::{next_req_id, parse_server_line, send_client_request, ClientRequest, ServerMessage};
use serde_json::{json, Value};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

fn call(socket: &Path, turn: &str, params: &Value) -> Result<String, String> {
    let mut stream =
        UnixStream::connect(socket).map_err(|e| format!("Dingo daemon unavailable: {e}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(620)))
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

pub fn serve(socket: &Path, turn: &str) -> Result<(), String> {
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
            "tools/list" => json!({"tools":dingo_core::session_tools::schemas()}),
            "tools/call" => {
                let result = call(socket, turn, params);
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
