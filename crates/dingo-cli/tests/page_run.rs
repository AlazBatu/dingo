//! Starts the real `dingo web` and runs an HTML file in the file preview. A stand-in takes the
//! place of `agent-browser`: a script for its commands, and this test for its stream. What a real
//! Chrome does is in `page_run.py`.
#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use dingo_core::adapter::AgentEvent;
use dingo_core::browser;
use dingo_core::store::SqliteStore;
use serde_json::{json, Value};

const KEY: &str = "12345678-1234-4321-8123-123456789abc";
const PATIENCE: Duration = Duration::from_secs(20);
/// A name that a shell would take apart.
const ODD_NAME: &str = "a b; touch owned & $(touch owned) 'ş.html";

struct Desk {
    dir: PathBuf,
    web: Child,
    port: u16,
    /// What reached the stream of the browser.
    stream: Receiver<Value>,
}

impl Desk {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        // The path of a socket has to be short, also below the folder of the browser.
        let dir = PathBuf::from("/tmp").join(format!("dgpg-{:x}-{id}", std::process::id()));
        for folder in ["bin", "tmp", "work/.git", "outside"] {
            fs::create_dir_all(dir.join(folder)).unwrap();
        }
        let dir = dir.canonicalize().unwrap();
        for name in ["index.html", ODD_NAME, "notes.md"] {
            fs::write(dir.join("work").join(name), "<h1>Page</h1>").unwrap();
        }
        fs::write(dir.join("outside/secret.html"), "secret").unwrap();

        let (stream, port) = stand_in_stream();
        let program = browser::program_path(&dir.join("data"));
        fs::create_dir_all(program.parent().unwrap()).unwrap();
        let home = dir.display();
        script(
            &program,
            &format!(
                "echo \"$*\" >> {home}/calls\n\
                 case \"$*\" in\n\
                 'set viewport'*) echo {port} > \"$AGENT_BROWSER_SOCKET_DIR/s.stream\"; env > {home}/env;;\n\
                 'dialog status --json') cat {home}/dialog 2>/dev/null || echo '{{\"data\":{{\"hasDialog\":false}}}}';;\n\
                 batch*) cat >> {home}/batch; echo '[{{\"error\":null,\"result\":{{\"result\":\"picked\"}}}}]';;\n\
                 esac"
            ),
        );
        let chrome = "Applications/Chromium.app/Contents/MacOS/Chromium";
        fs::create_dir_all(dir.join(chrome).parent().unwrap()).unwrap();
        script(&dir.join(chrome), "exit 1");
        // Dingo also looks outside PATH, and the real CLI writes into the folder after the test.
        script(&dir.join("bin/opencode"), "");
        for opener in ["open", "xdg-open"] {
            script(
                &dir.join("bin").join(opener),
                &format!("printf '%s\\n' \"$@\" > {home}/argv.tmp; mv {home}/argv.tmp {home}/argv"),
            );
        }
        browser::set_enabled(&dir.join("data"), true).unwrap();
        for id in ["session1", "session2"] {
            add_session(&dir, id, &dir.join("work"));
        }
        let (web, port) = start_web(&dir);
        Self {
            dir,
            web,
            port,
            stream,
        }
    }

    fn data(&self) -> PathBuf {
        self.dir.join("data")
    }

    fn send(&self, path: &str, key: Option<&str>, body: &str) -> TcpStream {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream.set_read_timeout(Some(PATIENCE)).unwrap();
        let key = key
            .map(|key| format!("X-Dingo-Editor: {key}\r\n"))
            .unwrap_or_default();
        write!(
            stream,
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{key}Content-Length: {}\r\n\r\n{body}",
            self.port,
            body.len()
        )
        .unwrap();
        stream
    }

    fn post(&self, path: &str, key: Option<&str>, body: &str) -> String {
        let mut answer = String::new();
        let mut stream = self.send(path, key, body);
        stream.read_to_string(&mut answer).unwrap();
        answer
    }

    fn run(&self, file: &str) -> Page {
        let path = format!("/api/runs/session1/file/run?path={file}&width=600&height=500&scale=2");
        let mut lines = BufReader::new(self.send(&path, Some(KEY), ""));
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            assert!(lines.read_line(&mut head).unwrap() > 0, "{head}");
        }
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        let mut page = Page {
            lines,
            id: String::new(),
        };
        page.id = page.next("page").as_str().unwrap().to_owned();
        page
    }

    fn records(&self) -> Vec<Value> {
        fs::read_dir(self.data().join("browser-previews"))
            .into_iter()
            .flatten()
            .map(|file| serde_json::from_slice(&fs::read(file.unwrap().path()).unwrap()).unwrap())
            .collect()
    }

    fn calls(&self) -> String {
        fs::read_to_string(self.dir.join("calls")).unwrap_or_default()
    }

    fn arrived(&self) -> Value {
        loop {
            let message = self.stream.recv_timeout(PATIENCE).unwrap();
            // The key that opens the page.
            if message["key"] != "F1" {
                return message;
            }
        }
    }
}

impl Drop for Desk {
    fn drop(&mut self) {
        extern "C" {
            fn kill(pid: i32, signal: i32) -> i32;
        }
        // SAFETY: plain signal to the group that this test started.
        unsafe { kill(-(self.web.id() as i32), 9) };
        let _ = self.web.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// The answer that stays open while a page runs.
struct Page {
    lines: BufReader<TcpStream>,
    id: String,
}

impl Page {
    /// The next line that has `name`.
    fn next(&mut self, name: &str) -> Value {
        loop {
            let mut line = String::new();
            assert!(self.lines.read_line(&mut line).unwrap() > 0, "no `{name}`");
            let news: Value = serde_json::from_str(&line).unwrap_or_default();
            if !news[name].is_null() {
                return news[name].clone();
            }
        }
    }

    fn close(self) {
        self.lines.get_ref().shutdown(Shutdown::Both).unwrap();
    }
}

fn script(path: &Path, text: &str) {
    fs::write(path, format!("#!/bin/sh\n{text}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn start_web(dir: &Path) -> (Child, u16) {
    let mut web = Command::new(env!("CARGO_BIN_EXE_dingo"))
        .args(["web", "--port", "0"])
        .current_dir(dir)
        .env_clear()
        .env("HOME", dir)
        .env("DINGO_HOME", dir.join("data"))
        .env("TMPDIR", dir.join("tmp"))
        .env("DINGO_EDITOR_STDIN", "1")
        .env("PATH", format!("{}/bin:/usr/bin:/bin", dir.display()))
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    writeln!(web.stdin.take().unwrap(), "{KEY}").unwrap();
    let said = BufReader::new(web.stdout.take().unwrap()).lines();
    let line = said
        .map(Result::unwrap)
        .find(|line| line.contains("listening on"))
        .unwrap();
    let (_, rest) = line.split_once("127.0.0.1:").unwrap();
    let port = rest.split('/').next().unwrap().parse().unwrap();
    (web, port)
}

fn add_session(dir: &Path, id: &str, folder: &Path) {
    let store = SqliteStore::open(&dir.join("data/state.db")).unwrap();
    let run = json!({
        "id": id, "project_root": folder, "prompt": "Make a page", "provider": "claude",
        "status": "completed", "merge_policy": "manual_approval", "input_tokens": 0, "output_tokens": 0,
        "cache_read_tokens": 0, "cache_write_tokens": 0, "created_at_ms": 1, "updated_at_ms": 1,
    });
    store
        .insert_run(&serde_json::from_value(run).unwrap())
        .unwrap();
    let call = AgentEvent::ToolCall {
        name: "Write".into(),
        input: json!({ "file_path": folder.join("index.html") }),
    };
    store.append_event(id, 1, "alpha", &call).unwrap();
}

/// Plays the stream of the program: shows a page once it is opened, and notes what arrives.
fn stand_in_stream() -> (Receiver<Value>, u16) {
    let server = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = server.local_addr().unwrap().port();
    let (arrived, stream) = channel();
    thread::spawn(move || {
        for client in server.incoming().map_while(Result::ok) {
            let arrived = arrived.clone();
            thread::spawn(move || {
                let mut reader = BufReader::new(client.try_clone().unwrap());
                let mut client = client;
                let mut line = String::new();
                while line != "\r\n" {
                    line.clear();
                    reader.read_line(&mut line).unwrap();
                }
                client
                    .write_all(b"HTTP/1.1 101 Switching Protocols\r\n\r\n")
                    .unwrap();
                say(&mut client, &json!({"type": "frame", "data": "EMPTY"}));
                while let Some(message) = heard(&mut reader) {
                    if message["key"] == "F1" {
                        say(
                            &mut client,
                            &json!({"type": "url", "url": "http://127.0.0.1:1/"}),
                        );
                        say(&mut client, &json!({"type": "frame", "data": "PAGE"}));
                    }
                    let _ = arrived.send(message);
                }
            });
        }
    });
    (stream, port)
}

fn say(client: &mut TcpStream, message: &Value) {
    let text = message.to_string();
    let mut frame = vec![0x81, u8::try_from(text.len()).unwrap()];
    frame.extend(text.as_bytes());
    let _ = client.write_all(&frame);
}

fn heard(reader: &mut impl Read) -> Option<Value> {
    let mut head = [0u8; 2];
    reader.read_exact(&mut head).ok()?;
    assert_eq!(head[1] & 0x80, 0x80, "a client has to mask");
    let mut length = usize::from(head[1] & 0x7f);
    if length == 126 {
        let mut long = [0u8; 2];
        reader.read_exact(&mut long).ok()?;
        length = usize::from(u16::from_be_bytes(long));
    }
    let mut mask = [0u8; 4];
    reader.read_exact(&mut mask).ok()?;
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body).ok()?;
    for (at, byte) in body.iter_mut().enumerate() {
        *byte ^= mask[at % 4];
    }
    serde_json::from_slice(&body).ok()
}

fn until(what: &str, is_so: impl Fn() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !is_so() {
        assert!(Instant::now() < deadline, "{what} did not happen");
        thread::sleep(Duration::from_millis(20));
    }
}

fn key(name: &str) -> String {
    json!({"inputs": [{"type": "key", "key": name, "code": "", "down": true, "modifiers": 0}]})
        .to_string()
}

#[test]
fn a_page_runs_takes_input_and_leaves_nothing_behind() {
    let desk = Desk::new();
    // An agent's browser of the same session, as the daemon keeps it.
    let agent = desk.data().join("browser/session1.json");
    fs::create_dir_all(agent.parent().unwrap()).unwrap();
    fs::write(&agent, "{}").unwrap();

    let mut page = desk.run("index.html");
    // Not the empty picture from before.
    assert_eq!(page.next("image"), "PAGE");
    let folder = desk.records()[0]["browser"]["folder"].clone();
    let folder = PathBuf::from(folder.as_str().unwrap());
    let env = fs::read_to_string(desk.dir.join("env")).unwrap();
    for (name, value) in [
        ("AGENT_BROWSER_SOCKET_DIR", folder.to_str().unwrap()),
        ("AGENT_BROWSER_IDLE_TIMEOUT_MS", "45000"),
        ("HOME", folder.to_str().unwrap()),
    ] {
        assert!(env.contains(&format!("{name}={value}\n")), "{name}: {env}");
    }
    for option in [
        "--proxy-server=http://127.0.0.1:",
        "--proxy-bypass-list=<-loopback>",
        "--webrtc-ip-handling-policy=disable_non_proxied_udp",
        "--host-resolver-rules=MAP * ~NOTFOUND",
    ] {
        assert!(env.contains(option), "{option}: {env}");
    }
    assert!(!env.contains(KEY), "{env}");

    let own = format!("/api/runs/session1/page/{}", page.id);
    assert!(desk
        .post(&own, Some(KEY), &key("ş"))
        .starts_with("HTTP/1.1 200"));
    assert_eq!(desk.arrived()["text"], "ş");

    // Only with the key, only for this session, and only what a user does.
    let other_key = KEY.replace('1', "2");
    for (path, key_given, body, status) in [
        (own.as_str(), None, key("a"), "401"),
        (own.as_str(), Some(other_key.as_str()), key("a"), "401"),
        (
            &own.replace("session1", "session2"),
            Some(KEY),
            key("a"),
            "404",
        ),
        (
            "/api/runs/session1/page/session1",
            Some(KEY),
            key("a"),
            "404",
        ),
        (
            &own,
            Some(KEY),
            json!({"inputs": [{"type": "config", "maxFps": 1}]}).to_string(),
            "400",
        ),
        (&own, Some(KEY), "{}".into(), "400"),
    ] {
        let answer = desk.post(path, key_given, &body);
        assert!(
            answer.starts_with(&format!("HTTP/1.1 {status}")),
            "{path}: {answer}"
        );
    }
    // The next thing that arrives is the next thing the user does.
    desk.post(&own, Some(KEY), &key("z"));
    assert_eq!(desk.arrived()["text"], "z");

    // Text of the user never shows in a command line.
    let paste = json!({"inputs": [{"type": "paste", "text": "--my\nsecret"}]}).to_string();
    assert!(desk
        .post(&own, Some(KEY), &paste)
        .starts_with("HTTP/1.1 200"));
    let batch = fs::read_to_string(desk.dir.join("batch")).unwrap();
    assert!(batch.contains(r"--my\nsecret"), "{batch}");
    assert!(!desk.calls().contains("secret"), "{}", desk.calls());
    let copied = desk.post(&own, Some(KEY), r#"{"copy":true}"#);
    assert!(copied.ends_with(r#"{"text":"picked"}"#), "{copied}");

    page.close();
    until("the end", || desk.records().is_empty() && !folder.exists());
    assert!(desk.calls().ends_with("close\n"), "{}", desk.calls());
    assert!(desk
        .post(&own, Some(KEY), &key("a"))
        .starts_with("HTTP/1.1 404"));
    assert!(agent.exists(), "the agent's browser was touched");
}

#[test]
fn a_question_of_the_page_is_told_and_a_new_size_waits_for_the_answer() {
    let desk = Desk::new();
    let dialog = desk.dir.join("dialog");
    let asks = json!({"data": {"hasDialog": true, "type": "confirm", "message": "Sure?", "defaultPrompt": ""}});
    fs::write(&dialog, asks.to_string()).unwrap();
    let mut page = desk.run("index.html");
    let told = page.next("dialog");
    assert_eq!(
        (&told["kind"], &told["message"]),
        (&json!("confirm"), &json!("Sure?"))
    );

    let own = format!("/api/runs/session1/page/{}", page.id);
    let size = json!({"inputs": [{"type": "resize", "width": 321, "height": 400, "scale": 1}]});
    assert!(desk
        .post(&own, Some(KEY), &size.to_string())
        .starts_with("HTTP/1.1 200"));
    let looks = || desk.calls().matches("dialog status").count();
    let seen = looks();
    until("two more looks", || looks() > seen + 1);
    assert!(!desk.calls().contains("viewport 321"), "{}", desk.calls());

    let answer = json!({"inputs": [{"type": "answer", "accept": false, "text": null}]});
    desk.post(&own, Some(KEY), &answer.to_string());
    let batch = fs::read_to_string(desk.dir.join("batch")).unwrap();
    assert!(batch.contains(r#"["dialog","dismiss"]"#), "{batch}");
    fs::remove_file(&dialog).unwrap();
    until("the new size", || {
        desk.calls().contains("viewport 321 400 2")
    });
}

#[test]
fn only_a_page_of_the_session_runs_and_only_while_the_browser_is_on() {
    let desk = Desk::new();
    let outside = desk.dir.join("outside/secret.html");
    let outside = outside.to_str().unwrap();
    for tail in ["run", "open"] {
        for file in ["notes.md", "gone.html", outside, "../outside/secret.html"] {
            let path =
                format!("/api/runs/session1/file/{tail}?path={file}&width=9&height=9&scale=1");
            let answer = desk.post(&path, Some(KEY), "");
            assert!(answer.starts_with("HTTP/1.1 400"), "{path}: {answer}");
        }
        let path = format!("/api/runs/session1/file/{tail}?path=index.html");
        assert!(desk.post(&path, None, "").starts_with("HTTP/1.1 401"));
    }
    browser::set_enabled(&desk.data(), false).unwrap();
    let path = "/api/runs/session1/file/run?path=index.html&width=600&height=500&scale=1";
    let answer = desk.post(path, Some(KEY), "");
    assert!(answer.contains("browser is off"), "{answer}");
    assert_eq!(desk.calls(), "");
    assert!(!desk.dir.join("argv").exists(), "something was opened");
}

/// A folder where only masked copies lie. Without its record nobody knows which files to close.
#[test]
fn a_private_session_runs_no_page_and_opens_none() {
    let desk = Desk::new();
    let copy = desk.data().join("private/session3/work");
    fs::create_dir_all(&copy).unwrap();
    fs::write(copy.join("index.html"), "<h1>Page</h1>").unwrap();
    add_session(&desk.dir, "session3", &copy);
    for tail in ["run", "open"] {
        let path =
            format!("/api/runs/session3/file/{tail}?path=index.html&width=9&height=9&scale=1");
        let answer = desk.post(&path, Some(KEY), "");
        assert!(answer.contains("This session is private"), "{answer}");
    }
    assert_eq!(desk.calls(), "");
    assert!(!desk.dir.join("argv").exists(), "something was opened");
}

#[test]
fn a_page_opens_in_the_users_browser_without_a_shell() {
    let desk = Desk::new();
    let name: String = ODD_NAME.bytes().map(|b| format!("%{b:02x}")).collect();
    let path = format!("/api/runs/session1/file/open?path={name}");
    let answer = desk.post(&path, Some(KEY), "");
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    until("the opener", || desk.dir.join("argv").exists());
    let argv = fs::read_to_string(desk.dir.join("argv")).unwrap();
    let file = desk.dir.join("work").join(ODD_NAME);
    assert_eq!(argv.lines().last(), file.to_str());
    for folder in ["", "work"] {
        assert!(
            !desk.dir.join(folder).join("owned").exists(),
            "a shell read the name"
        );
    }
}

#[test]
fn what_a_crash_left_behind_ends_at_the_next_start() {
    let mut desk = Desk::new();
    let page = desk.run("index.html");
    let folder = desk.records()[0]["browser"]["folder"].clone();
    let folder = PathBuf::from(folder.as_str().unwrap());
    desk.web.kill().unwrap();
    desk.web.wait().unwrap();
    drop(page);
    assert!(folder.exists() && desk.records().len() == 1);

    (desk.web, desk.port) = start_web(&desk.dir);
    until("the end", || desk.records().is_empty() && !folder.exists());
}
