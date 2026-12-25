//! Portable offline `opencode` stand-in compiled at test runtime with `rustc`.
//! It speaks as much of the Agent Client Protocol as one turn takes and can optionally
//! log invocations and dump `OPENCODE_CONFIG_CONTENT` to env-selected paths.

use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, Write};

fn main() {
    if let Ok(log_path) = env::var("DINGO_STUB_LOG") {
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(log_path) {
            let _ = writeln!(file, "invoked");
        }
    }
    if let Ok(dump_path) = env::var("DINGO_STUB_CFG_DUMP") {
        if let Ok(config) = env::var("OPENCODE_CONFIG_CONTENT") {
            let _ = fs::write(dump_path, config);
        }
    }

    let text = env::var("DINGO_STUB_TEXT").unwrap_or_else(|_| "follow-up ok".to_owned());
    for line in io::stdin().lock().lines().map_while(Result::ok) {
        let method = |name: &str| line.contains(&format!("\"method\":\"{name}\""));
        if method("initialize") {
            println!(r#"{{"jsonrpc":"2.0","id":1,"result":{{}}}}"#);
        } else if method("session/new") || method("session/resume") {
            println!(r#"{{"jsonrpc":"2.0","id":2,"result":{{"sessionId":"oc-fake-1"}}}}"#);
        } else if method("session/prompt") {
            println!(
                r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"oc-fake-1","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"{}"}}}}}}}}"#,
                escape_json(&text)
            );
            println!(r#"{{"jsonrpc":"2.0","id":5,"result":{{"stopReason":"end_turn"}}}}"#);
            return;
        }
        let _ = io::stdout().flush();
    }
}

fn escape_json(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '"' => escaped.push_str("\\\""),
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            c if c.is_control() => escaped.push_str(&format!("\\u{:04x}", c as u32)),
            c => escaped.push(c),
        }
    }
    escaped
}
