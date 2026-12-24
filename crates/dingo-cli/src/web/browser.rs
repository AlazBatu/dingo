//! Prototype: shows the browser an agent uses, live, and stops it.
//!
//! `agent-browser` offers a WebSocket on a loopback port. It refuses the page of another port, so
//! this relays it. Only the picture and the address go to the page. Nothing goes the other way:
//! the stream would also accept clicks and keys.

use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::path::Path;
use std::time::Duration;

use dingo_core::browser::{self, Live};
use serde_json::{json, Value};

use super::{json_error, resolve_run, respond_json};

/// Longest wait for news. Then an empty line goes out, which fails once the page is gone.
const HEARTBEAT: Duration = Duration::from_secs(3);
/// A frame is a JPEG of at most the viewport. This only stops a broken stream.
const MAX_MESSAGE: u64 = 16 * 1024 * 1024;

pub(super) fn stop(data_dir: &Path, run_id: &str) -> (u16, String) {
    match resolve_run(data_dir, run_id) {
        Ok(run) => {
            browser::stop(data_dir, &run.id);
            (200, json!({ "state": "stopped" }).to_string())
        }
        Err(err) => (404, json_error(&err)),
    }
}

/// Answers with one JSON object per line until the browser or the page is gone.
pub(super) fn watch(stream: &mut TcpStream, data_dir: &Path, run_id: &str) {
    let run = match resolve_run(data_dir, run_id) {
        Ok(run) => run,
        Err(err) => return respond_json(stream, 404, &json_error(&err)),
    };
    let source = match browser::live(data_dir, &run.id) {
        Live::Port(port) => connect(port),
        Live::Stopped => {
            return respond_json(stream, 200, &json!({ "state": "stopped" }).to_string())
        }
        Live::Closed => {
            return respond_json(stream, 200, &json!({ "state": "closed" }).to_string())
        }
    };
    let Ok(mut source) = source else {
        return respond_json(stream, 200, &json!({ "state": "closed" }).to_string());
    };
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let head = "HTTP/1.1 200 OK\r\n\
         Content-Type: application/x-ndjson\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n";
    if stream.write_all(head.as_bytes()).is_err() {
        return;
    }
    loop {
        let line = match source.fill_buf() {
            Ok([]) => break,
            Ok(_) => match read_message(&mut source) {
                Ok(Some(message)) => page_line(&message),
                Ok(None) => continue,
                Err(_) => break,
            },
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                Some(String::new())
            }
            Err(_) => break,
        };
        if let Some(line) = line {
            if stream.write_all(format!("{line}\n").as_bytes()).is_err() {
                return;
            }
        }
    }
    let state = match browser::live(data_dir, &run.id) {
        Live::Stopped => "stopped",
        _ => "closed",
    };
    let _ = stream.write_all(format!("{}\n", json!({ "state": state })).as_bytes());
}

fn connect(port: u16) -> std::io::Result<BufReader<TcpStream>> {
    let mut socket = TcpStream::connect((Ipv4Addr::LOCALHOST, port))?;
    socket.set_read_timeout(Some(HEARTBEAT))?;
    // The key only has to be 16 bytes. It protects caches between two parties, not this.
    write!(
        socket,
        "GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\n\
         Connection: Upgrade\r\nSec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Key: ZGluZ28tYnJvd3Nlci12MQ==\r\n\r\n"
    )?;
    let mut reader = BufReader::new(socket);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    if !line.starts_with("HTTP/1.1 101") {
        return Err(ErrorKind::ConnectionRefused.into());
    }
    while !line.trim().is_empty() {
        line.clear();
        reader.read_line(&mut line)?;
    }
    Ok(reader)
}

/// Reads one frame of a server, which is never masked. `None` is a frame without text.
fn read_message(source: &mut impl Read) -> std::io::Result<Option<Vec<u8>>> {
    let mut head = [0u8; 2];
    source.read_exact(&mut head)?;
    let length = match head[1] & 0x7f {
        126 => {
            let mut raw = [0u8; 2];
            source.read_exact(&mut raw)?;
            u64::from(u16::from_be_bytes(raw))
        }
        127 => {
            let mut raw = [0u8; 8];
            source.read_exact(&mut raw)?;
            u64::from_be_bytes(raw)
        }
        short => u64::from(short),
    };
    if length > MAX_MESSAGE {
        return Err(ErrorKind::InvalidData.into());
    }
    let mut body = Vec::new();
    source.take(length).read_to_end(&mut body)?;
    match head[0] & 0x0f {
        1 => Ok(Some(body)),
        8 => Err(ErrorKind::ConnectionAborted.into()),
        _ => Ok(None),
    }
}

/// What the page needs from a message of the stream, or nothing.
fn page_line(message: &[u8]) -> Option<String> {
    let message: Value = serde_json::from_slice(message).ok()?;
    match message["type"].as_str()? {
        "frame" => {
            let image = message["data"].as_str()?;
            let safe = image
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='));
            safe.then(|| json!({ "image": image }).to_string())
        }
        "tabs" => {
            let tab = message["tabs"]
                .as_array()?
                .iter()
                .find(|tab| tab["active"] == true)?;
            Some(json!({ "url": tab["url"].as_str()? }).to_string())
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_of_every_length_are_read_and_only_picture_and_address_pass() {
        for size in [5usize, 126, 70_000] {
            let mut raw = vec![0x81];
            match size {
                0..=125 => raw.push(size as u8),
                126..=65_535 => {
                    raw.push(126);
                    raw.extend((size as u16).to_be_bytes());
                }
                _ => {
                    raw.push(127);
                    raw.extend((size as u64).to_be_bytes());
                }
            }
            raw.extend(vec![b'x'; size]);
            let body = read_message(&mut &raw[..]).unwrap().unwrap();
            assert_eq!(body.len(), size);
        }
        assert!(read_message(&mut &[0x88u8, 0][..]).is_err());

        let frame = br#"{"type":"frame","data":"/9j/4A==","metadata":{}}"#;
        assert_eq!(page_line(frame).unwrap(), r#"{"image":"/9j/4A=="}"#);
        assert!(page_line(br#"{"type":"frame","data":"\"><script>"}"#).is_none());
        let tabs =
            br#"{"type":"tabs","tabs":[{"active":false,"url":"a"},{"active":true,"url":"b"}]}"#;
        assert_eq!(page_line(tabs).unwrap(), r#"{"url":"b"}"#);
        assert!(page_line(br#"{"type":"console","text":"secret"}"#).is_none());
    }
}
