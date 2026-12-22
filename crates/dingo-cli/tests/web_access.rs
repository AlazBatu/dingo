//! Starts the real `dingo web` binary and checks who can use it: the access key
//! reaches only the person who started it, and Reload keeps it valid.
#![cfg(unix)]

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::thread;
use std::time::{Duration, Instant};

const KEY: &str = "12345678-1234-4321-8123-123456789abc";
const START_TIMEOUT: Duration = Duration::from_secs(20);

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("dgweb-{:x}-{id}", std::process::id()));
        fs::create_dir_all(dir.join("bin")).unwrap();
        Self(dir)
    }

    /// Installs a newer `dingo` on this scratch PATH that records its arguments.
    fn install_newer_dingo(&self) -> PathBuf {
        let marker = self.0.join("newer-dingo-ran");
        let script = self.0.join("bin/dingo");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\necho \"$@\" > '{}'\nexec '{}' \"$@\"\n",
                marker.display(),
                env!("CARGO_BIN_EXE_dingo")
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        marker
    }

    fn web(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_dingo"));
        command
            .args(["web", "--port", "0"])
            .current_dir(&self.0)
            .env("DINGO_HOME", self.0.join("data"))
            .env("HOME", &self.0)
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.0.join("bin").display()),
            )
            .env_remove("DINGO_EDITOR_STDIN")
            .env_remove("DINGO_PROFILE")
            .env_remove("DINGO_DATA_DIR")
            .env_remove("DINGO_RUN_ID")
            .env_remove("DINGO_UPDATE_URL")
            .env_remove("DINGO_UPDATE_REPO")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Server {
    child: Child,
    stdout: Receiver<String>,
}

impl Server {
    fn spawn(command: &mut Command) -> Self {
        let mut child = command.spawn().unwrap();
        let stdout = lines(child.stdout.take().unwrap());
        Self { child, stdout }
    }

    /// Waits until the server reports a bound port. A restarted server reports again.
    fn listening_port(&self) -> u16 {
        let line = wait_for_line(&self.stdout, "listening on");
        let (_, rest) = line.split_once("http://127.0.0.1:").unwrap();
        rest.split('/').next().unwrap().parse().unwrap()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn lines(source: impl Read + Send + 'static) -> Receiver<String> {
    let (tx, rx) = channel();
    thread::spawn(move || {
        for line in BufReader::new(source).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                return;
            }
        }
    });
    rx
}

fn wait_for_line(source: &Receiver<String>, needle: &str) -> String {
    let deadline = Instant::now() + START_TIMEOUT;
    let mut seen = Vec::new();
    while let Ok(line) = source.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        if line.contains(needle) {
            return line;
        }
        seen.push(line);
    }
    panic!("no line with {needle:?}; saw {seen:?}");
}

fn request(port: u16, method: &str, path: &str, key: Option<&str>) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    let key = key
        .map(|key| format!("X-Dingo-Editor: {key}\r\n"))
        .unwrap_or_default();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{key}Content-Length: 0\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response
}

fn assert_ok(response: &str) {
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
}

extern "C" {
    fn posix_openpt(flags: i32) -> i32;
    fn grantpt(fd: i32) -> i32;
    fn unlockpt(fd: i32) -> i32;
    fn ptsname(fd: i32) -> *const std::ffi::c_char;
}

/// Opens a pseudo-terminal and returns its (controller, terminal) ends.
fn open_terminal() -> (File, File) {
    const O_RDWR: i32 = 2;
    let controller = unsafe { posix_openpt(O_RDWR) };
    assert!(controller >= 0);
    let controller = unsafe { OwnedFd::from_raw_fd(controller) };
    let name = unsafe {
        assert_eq!(grantpt(controller.as_raw_fd()), 0);
        assert_eq!(unlockpt(controller.as_raw_fd()), 0);
        std::ffi::CStr::from_ptr(ptsname(controller.as_raw_fd()))
    };
    let terminal = File::options()
        .read(true)
        .write(true)
        .open(name.to_str().unwrap())
        .unwrap();
    (controller.into(), terminal)
}

#[test]
fn reload_under_the_desktop_app_keeps_the_key_and_its_own_binary() {
    let scratch = Scratch::new();
    let newer_ran = scratch.install_newer_dingo();
    let mut server = Server::spawn(
        scratch
            .web()
            .env("DINGO_EDITOR_STDIN", "1")
            .stdin(Stdio::piped()),
    );
    writeln!(server.child.stdin.take().unwrap(), "{KEY}").unwrap();
    let port = server.listening_port();
    assert_ok(&request(port, "GET", "/api/status", Some(KEY)));

    assert_ok(&request(port, "POST", "/api/reload", Some(KEY)));

    assert_eq!(server.listening_port(), port);
    assert_ok(&request(port, "GET", "/api/status", Some(KEY)));
    assert!(server.child.try_wait().unwrap().is_none());
    assert!(!newer_ran.exists(), "reload left the bundled binary");
}

#[test]
fn reload_from_a_terminal_loads_the_newer_build_and_keeps_the_private_link() {
    let scratch = Scratch::new();
    let newer_ran = scratch.install_newer_dingo();
    let (controller, terminal) = open_terminal();
    let server = Server::spawn(scratch.web().stderr(terminal));
    let printed = wait_for_line(&lines(controller), "#bot-editor=");
    let key = printed.split_once("#bot-editor=").unwrap().1.trim();
    let port = server.listening_port();
    assert_ok(&request(port, "GET", "/api/status", Some(key)));

    assert_ok(&request(port, "POST", "/api/reload", Some(key)));

    assert_eq!(server.listening_port(), port);
    assert_ok(&request(port, "GET", "/api/status", Some(key)));
    let args = fs::read_to_string(&newer_ran).unwrap();
    assert_eq!(args.trim(), format!("web --port {port}"));
}

#[test]
fn the_key_is_never_written_to_a_redirected_log() {
    let scratch = Scratch::new();
    let mut server = Server::spawn(&mut scratch.web());
    let stderr = lines(server.child.stderr.take().unwrap());
    let port = server.listening_port();
    let refused = request(port, "GET", "/api/status", None);
    assert!(refused.starts_with("HTTP/1.1 401"), "{refused}");
    server.child.kill().unwrap();
    server.child.wait().unwrap();

    let logged: Vec<String> = stderr.iter().chain(server.stdout.iter()).collect();
    assert!(!logged.join("\n").contains("bot-editor="), "{logged:?}");
    assert!(
        logged.iter().any(|line| line.contains("private link")),
        "the log must say how to get in: {logged:?}"
    );
}
