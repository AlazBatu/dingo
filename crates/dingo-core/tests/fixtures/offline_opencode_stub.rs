//! Portable offline `opencode` stand-in compiled at test runtime with `rustc`.
//! It emits the same NDJSON event stream the adapter expects and can optionally
//! log invocations and dump `OPENCODE_CONFIG_CONTENT` to env-selected paths.

use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;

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

    println!(r#"{{"type":"step_start","sessionID":"oc-fake-1"}}"#);
    let text = env::var("DINGO_STUB_TEXT").unwrap_or_else(|_| "follow-up ok".to_owned());
    println!(
        r#"{{"type":"text","part":{{"type":"text","text":"{}"}}}}"#,
        escape_json(&text)
    );
    println!(r#"{{"type":"step_finish","part":{{"reason":"stop"}}}}"#);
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
