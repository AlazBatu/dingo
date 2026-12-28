//! The browser that agents test pages with: installs it, turns it on, shows it live, stops it.
//!
//! `agent-browser` offers a WebSocket on a loopback port. It refuses the page of another port, so
//! this relays it. From an agent's browser only the picture and the address go to the page, and
//! nothing goes the other way: the user watches. A page that the user runs also takes clicks and
//! keys, see [`super::page_run`].

use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::path::Path;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use dingo_core::browser::{self, Live};
use serde_json::{json, Value};

use super::voice_packs::download_verified;
use super::{json_error, resolve_run, respond_json};

/// Longest wait for news. Then an empty line goes out, which fails once the page is gone.
const HEARTBEAT: Duration = Duration::from_secs(3);
/// A frame is a JPEG of at most the viewport. This only stops a broken stream.
const MAX_MESSAGE: u64 = 16 * 1024 * 1024;

/// A download of the release, as GitHub lists it.
struct Build {
    arch: &'static str,
    file: &'static str,
    size: u64,
    sha256: &'static str,
}

/// Only systems it was tested on. `THIRD_PARTY_NOTICES.md` names the program.
const MAC_BUILDS: [Build; 2] = [
    Build {
        arch: "aarch64",
        file: "agent-browser-darwin-arm64",
        size: 22_435_504,
        sha256: "2d066f18d715ef7e89eb5bd4026cd2a266e9532c9e1dcd07fe018bdf87183fc7",
    },
    Build {
        arch: "x86_64",
        file: "agent-browser-darwin-x64",
        size: 24_859_704,
        sha256: "8bedfd15ffc822f171ea835272d2afb0524489ecbf1204ea4d52d8c8dcf17e7b",
    },
];

fn build() -> Option<&'static Build> {
    MAC_BUILDS
        .iter()
        .find(|build| cfg!(target_os = "macos") && build.arch == std::env::consts::ARCH)
}

#[derive(Default)]
struct Install {
    is_running: bool,
    error: Option<String>,
}

fn install_state() -> MutexGuard<'static, Install> {
    static STATE: OnceLock<Mutex<Install>> = OnceLock::new();
    STATE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// What the switch in Settings shows.
pub(super) fn settings(data_dir: &Path) -> String {
    let install = install_state();
    let state = match build() {
        None => "unsupported",
        Some(_) if install.is_running => "installing",
        Some(_) if !browser::program_path(data_dir).is_file() => "missing",
        Some(_) => "ready",
    };
    json!({
        "state": state,
        "enabled": browser::is_enabled(data_dir),
        "has_browser": browser::find_browser().is_some(),
        "version": browser::VERSION,
        "size": build().map(|build| build.size),
        // Not `error`: the page takes that for a failed request.
        "failure": install.error,
    })
    .to_string()
}

/// Turns the browser on or off, or installs or deletes its program.
pub(super) fn change_settings(data_dir: &Path, body: &str) -> (u16, String) {
    let body: Value = serde_json::from_str(body).unwrap_or_default();
    let is_installed = browser::program_path(data_dir).is_file();
    let result = match body["action"].as_str() {
        Some("install") => return start_install(data_dir),
        Some("enable") if !is_installed => Err("The browser program is not installed.".to_owned()),
        Some("enable") => browser::set_enabled(data_dir, true),
        Some("disable") => browser::set_enabled(data_dir, false),
        Some("delete") => browser::set_enabled(data_dir, false).and_then(|()| delete(data_dir)),
        _ => return (400, json_error("unknown action")),
    };
    match result {
        Ok(()) => (200, settings(data_dir)),
        Err(err) => (500, json_error(&err)),
    }
}

fn start_install(data_dir: &Path) -> (u16, String) {
    let Some(build) = build() else {
        return (501, json_error("Not available on this computer yet."));
    };
    let mut install = install_state();
    if install.is_running {
        return (409, json_error("The download is already running."));
    }
    *install = Install {
        is_running: true,
        error: None,
    };
    drop(install);
    let owned = data_dir.to_path_buf();
    std::thread::spawn(move || {
        let result =
            install_program(&owned, build).and_then(|()| browser::set_enabled(&owned, true));
        *install_state() = Install {
            is_running: false,
            error: result.err(),
        };
    });
    (202, settings(data_dir))
}

fn install_program(data_dir: &Path, build: &Build) -> Result<(), String> {
    let url = format!(
        "https://github.com/vercel-labs/agent-browser/releases/download/v{}/{}",
        browser::VERSION,
        build.file
    );
    let program = browser::program_path(data_dir);
    let staged = program.with_extension("new");
    let failed = |e: std::io::Error| format!("Cannot install the browser program: {e}");
    if let Some(folder) = program.parent() {
        fs::create_dir_all(folder).map_err(failed)?;
    }
    download_verified(&url, &staged, build.size, build.sha256)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o755)).map_err(failed)?;
    }
    fs::rename(&staged, &program).map_err(failed)?;
    delete_other_versions(&program);
    Ok(())
}

fn delete_other_versions(program: &Path) {
    let Some(folder) = program.parent() else {
        return;
    };
    let others = folder.parent().into_iter().flat_map(fs::read_dir);
    for entry in others.flatten().flatten() {
        let name = entry.file_name();
        if entry.path() != folder && name.to_string_lossy().starts_with("agent-browser-") {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

fn delete(data_dir: &Path) -> Result<(), String> {
    match browser::program_path(data_dir).parent() {
        Some(folder) if folder.is_dir() => fs::remove_dir_all(folder)
            .map_err(|e| format!("Cannot delete the browser program: {e}")),
        _ => Ok(()),
    }
}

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

pub(super) fn connect(port: u16) -> std::io::Result<BufReader<TcpStream>> {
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

/// Sends one text frame. A client has to mask it, and a mask of zeros leaves the text as it is: it
/// protects caches between two parties, not this.
pub(super) fn send_message(stream: &mut impl Write, message: &Value) -> std::io::Result<()> {
    let text = message.to_string();
    let mut frame = vec![0x81];
    match u16::try_from(text.len()) {
        Ok(length @ 0..=125) => frame.push(0x80 | length.to_be_bytes()[1]),
        Ok(length) => {
            frame.push(0x80 | 126);
            frame.extend(length.to_be_bytes());
        }
        Err(_) => {
            frame.push(0x80 | 127);
            frame.extend((text.len() as u64).to_be_bytes());
        }
    }
    frame.extend([0; 4]);
    frame.extend(text.as_bytes());
    stream.write_all(&frame)
}

/// Reads one frame of a server, which is never masked. `None` is a frame without text.
pub(super) fn read_message(source: &mut impl Read) -> std::io::Result<Option<Vec<u8>>> {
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
pub(super) fn page_line(message: &[u8]) -> Option<String> {
    let message: Value = serde_json::from_slice(message).ok()?;
    match message["type"].as_str()? {
        "frame" => {
            let image = message["data"].as_str()?;
            let safe = image
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='));
            safe.then(|| json!({ "image": image }).to_string())
        }
        "url" => Some(json!({ "url": message["url"].as_str()? }).to_string()),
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
    fn it_turns_on_only_with_the_program_and_deleting_turns_it_off() {
        let dir = std::env::temp_dir().join(format!("dingo-browser-api-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let change = |action: &str| change_settings(&dir, &json!({ "action": action }).to_string());
        assert_eq!(change("enable").0, 500);
        assert_eq!(change("unknown").0, 400);
        assert_eq!(change_settings(&dir, "not json").0, 400);
        assert!(!browser::is_enabled(&dir));

        let program = browser::program_path(&dir);
        let old = dir.join("tools/agent-browser-0.1.0");
        let other = dir.join("tools/uv-1");
        for folder in [program.parent().unwrap(), old.as_path(), other.as_path()] {
            fs::create_dir_all(folder).unwrap();
        }
        fs::write(&program, "program").unwrap();
        assert_eq!(change("enable").0, 200);
        assert!(browser::is_enabled(&dir));
        delete_other_versions(&program);
        assert!(program.is_file() && other.is_dir() && !old.exists());

        assert_eq!(change("delete").0, 200);
        assert!(!browser::is_enabled(&dir) && !program.exists());
        fs::remove_dir_all(&dir).unwrap();
    }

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
        let gone_on = br#"{"type":"url","url":"c","timestamp":1}"#;
        assert_eq!(page_line(gone_on).unwrap(), r#"{"url":"c"}"#);
        assert!(page_line(br#"{"type":"console","text":"secret"}"#).is_none());
    }
}
