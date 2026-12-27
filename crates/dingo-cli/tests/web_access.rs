//! Starts the real `dingo web` binary and checks who can use it: the access key
//! reaches only the person who started it, and Reload keeps it valid without
//! giving another process a chance to take the port and collect it.
#![cfg(unix)]

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::thread;
use std::time::{Duration, Instant};

const KEY: &str = "12345678-1234-4321-8123-123456789abc";
const START_TIMEOUT: Duration = Duration::from_secs(20);

/// Part of what the server logs when children can inherit the port during Reload.
const NOT_HIDDEN: &str = "cannot hide the port";

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("dgweb-{:x}-{id}", std::process::id()));
        fs::create_dir_all(dir.join("bin")).unwrap();
        // Dingo also looks outside PATH, and the real CLI can take a minute.
        install_script(&dir.join("bin/opencode"), "#!/bin/sh\n");
        Self(dir)
    }

    /// Installs a newer `dingo` on this scratch PATH that records its arguments.
    fn install_newer_dingo(&self) -> PathBuf {
        self.replace_program(&self.0.join("bin/dingo"))
    }

    /// Puts a newer build at `program` the way an installer does: written next
    /// to it, then renamed over it. The new build records its arguments.
    fn replace_program(&self, program: &Path) -> PathBuf {
        let marker = self.0.join("newer-dingo-ran");
        install_script(
            program,
            &format!(
                "#!/bin/sh\necho \"$@\" > '{}'\nexec '{}' \"$@\"\n",
                marker.display(),
                env!("CARGO_BIN_EXE_dingo")
            ),
        );
        marker
    }

    /// A daemon that accepts requests but never answers, so that a starting
    /// `dingo web` waits for it. Returns the listener that keeps it alive.
    fn hang_daemon(&self) -> UnixListener {
        fs::create_dir_all(self.0.join("data")).unwrap();
        UnixListener::bind(self.0.join("data/dingo.sock")).unwrap()
    }

    /// `dingo web` with [`KEY`] sent on stdin by `parent`.
    fn web_with_key(&self, parent: &str) -> Server {
        self.start_with_key(Path::new(env!("CARGO_BIN_EXE_dingo")), parent)
    }

    fn start_with_key(&self, program: &Path, parent: &str) -> Server {
        let mut server = Server::spawn(
            self.web_from(program)
                .env("DINGO_EDITOR_STDIN", parent)
                .stdin(Stdio::piped()),
        );
        writeln!(server.child.stdin.take().unwrap(), "{KEY}").unwrap();
        server
    }

    fn web(&self) -> Command {
        self.web_from(Path::new(env!("CARGO_BIN_EXE_dingo")))
    }

    fn web_from(&self, program: &Path) -> Command {
        let mut command = Command::new(program);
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
            // Its own group, so that dropping the server also ends its daemon.
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // The daemon that the server started has a process group of its own.
        let pid = fs::read_to_string(self.0.join("data/daemon.pid"));
        if let Some(pid) = pid.ok().and_then(|pid| pid.trim().parse().ok()) {
            unsafe { kill(pid, 9) };
        }
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn install_script(path: &Path, text: &str) {
    let staged = path.with_extension("staged");
    fs::write(&staged, text).unwrap();
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o755)).unwrap();
    fs::rename(&staged, path).unwrap();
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
        const SIGKILL: i32 = 9;
        unsafe { kill(-(self.child.id() as i32), SIGKILL) };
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
    find_line(source, needle).unwrap_or_else(|seen| panic!("no line with {needle:?}; saw {seen:?}"))
}

/// The next line with `needle`, or every line seen when none arrives in time.
fn find_line(source: &Receiver<String>, needle: &str) -> Result<String, Vec<String>> {
    let deadline = Instant::now() + START_TIMEOUT;
    let mut seen = Vec::new();
    while let Ok(line) = source.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        if line.contains(needle) {
            return Ok(line);
        }
        seen.push(line);
    }
    Err(seen)
}

fn request(port: u16, method: &str, path: &str, key: Option<&str>) -> String {
    try_request(port, method, path, key, "").unwrap()
}

fn try_request(
    port: u16,
    method: &str,
    path: &str,
    key: Option<&str>,
    body: &str,
) -> std::io::Result<String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    stream.set_read_timeout(Some(Duration::from_secs(15)))?;
    let key = key
        .map(|key| format!("X-Dingo-Editor: {key}\r\n"))
        .unwrap_or_default();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{key}Content-Length: {}\r\n\r\n{body}",
        body.len()
    )?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    Ok(response)
}

fn assert_ok(response: &str) {
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
}

/// Makes the server start its daemon, then ends only the server and checks that
/// nothing it started, daemon or agent CLI, still holds the port.
///
/// macOS 26 and older cannot hide the port from an agent CLI that starts during
/// Reload, and the server then says so. Such an agent may keep the port until it
/// ends, but the daemon, which starts later and stays, may not.
fn assert_children_do_not_hold_the_port(server: &mut Server, port: u16, hidden: bool) {
    let no_such_routine = r#"{"action":"delete","id":"missing"}"#;
    try_request(port, "POST", "/api/routines", Some(KEY), no_such_routine).unwrap();
    server.child.kill().unwrap();
    server.child.wait().unwrap();
    let case = if hidden { "hidden from" } else { "open to" };
    // Not `eprintln`, which the test runner hides.
    let mut log = std::io::stderr();
    writeln!(log, "during Reload the port was {case} children").unwrap();
    // A busy system can take a moment to free the port of a process that just ended.
    // The daemon and the stand-in agent CLI both live longer than this.
    let patience = if hidden {
        Duration::from_secs(2)
    } else {
        START_TIMEOUT
    };
    let deadline = Instant::now() + patience;
    while let Err(err) = TcpListener::bind(("127.0.0.1", port)) {
        assert!(
            Instant::now() < deadline,
            "a child holds the web port: {err}"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

extern "C" {
    fn kill(pid: i32, signal: i32) -> i32;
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
    let mut server = scratch.web_with_key("desktop");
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
    assert!(newer_ran.exists(), "reload did not load the newer build");
}

#[test]
fn reload_keeps_the_profile() {
    let scratch = Scratch::new();
    let mut server = Server::spawn(
        scratch
            .web()
            .args(["-p", "work"])
            .env("DINGO_EDITOR_STDIN", "1")
            .stdin(Stdio::piped()),
    );
    writeln!(server.child.stdin.take().unwrap(), "{KEY}").unwrap();
    let port = server.listening_port();
    let note = r#"{"project_root":"/tmp/p","kind":"decision","title":"from work","body":"b"}"#;
    let saved = try_request(port, "POST", "/api/memory", Some(KEY), note).unwrap();
    assert!(saved.starts_with("HTTP/1.1 201"), "{saved}");

    assert_ok(&request(port, "POST", "/api/reload", Some(KEY)));

    assert_eq!(server.listening_port(), port);
    let notes = request(port, "GET", "/api/memory?project_root=/tmp/p", Some(KEY));
    assert!(notes.contains("from work"), "{notes}");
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

#[test]
fn a_daemon_that_hangs_neither_slows_reload_nor_gives_the_port_away() {
    let scratch = Scratch::new();
    let server = scratch.web_with_key("1");
    let port = server.listening_port();
    let _daemon = scratch.hang_daemon();

    let finished = AtomicBool::new(false);
    let answers = thread::scope(|scope| {
        let squatter = scope.spawn(|| {
            let mut taken = 0;
            while !finished.load(Ordering::Relaxed) {
                taken += u32::from(TcpListener::bind(("127.0.0.1", port)).is_ok());
                thread::sleep(Duration::from_millis(1));
            }
            taken
        });
        assert_ok(&request(port, "POST", "/api/reload", Some(KEY)));
        let client = scope.spawn(|| {
            let mut answers = Vec::new();
            while !finished.load(Ordering::Relaxed) {
                let asked = Instant::now();
                let answer = try_request(port, "GET", "/api/caffeinate", Some(KEY), "");
                answers.push((asked.elapsed(), answer));
                thread::sleep(Duration::from_millis(20));
            }
            answers
        });
        // A failure here must not leave the two threads running.
        let restarted = find_line(&server.stdout, "listening on");
        thread::sleep(Duration::from_millis(200));
        finished.store(true, Ordering::Relaxed);
        let taken = squatter.join().unwrap();
        assert_eq!(taken, 0, "another process took the port during Reload");
        restarted.unwrap();
        client.join().unwrap()
    });

    for (_, answer) in &answers {
        assert_ok(answer.as_ref().expect("a request failed during Reload"));
    }
    let longest = answers.iter().map(|(waited, _)| *waited).max().unwrap();
    assert!(
        longest < Duration::from_secs(1),
        "the page waited for the daemon: {longest:?}"
    );
}

#[test]
fn a_reloaded_server_does_not_pass_its_port_to_a_child() {
    let scratch = Scratch::new();
    // Every start asks the installed agent CLIs what they offer. Reloading right
    // away starts this one while the process is being replaced.
    install_script(
        &scratch.0.join("bin/opencode"),
        "#!/bin/sh\nexec sleep 10\n",
    );
    let mut server = scratch.web_with_key("1");
    let stderr = lines(server.child.stderr.take().unwrap());
    let port = server.listening_port();
    for _ in 0..20 {
        assert_ok(&request(port, "POST", "/api/reload", Some(KEY)));
        assert_eq!(server.listening_port(), port);
    }

    assert_ok(&request(port, "GET", "/api/status", Some(KEY)));
    let hidden = !stderr.try_iter().any(|line| line.contains(NOT_HIDDEN));
    assert_children_do_not_hold_the_port(&mut server, port, hidden);
}

#[test]
fn a_failed_reload_keeps_the_old_server_and_its_port() {
    let scratch = Scratch::new();
    let mut server = scratch.web_with_key("1");
    let stderr = lines(server.child.stderr.take().unwrap());
    let port = server.listening_port();
    install_script(&scratch.0.join("bin/dingo"), "#!/no/such/interpreter\n");

    assert_ok(&request(port, "POST", "/api/reload", Some(KEY)));

    let first = wait_for_line(&stderr, "Dingo web UI");
    let hidden = !first.contains(NOT_HIDDEN);
    if !hidden {
        wait_for_line(&stderr, "could not restart");
    }
    assert_ok(&request(port, "GET", "/api/status", Some(KEY)));
    assert_children_do_not_hold_the_port(&mut server, port, hidden);
}

#[test]
fn reload_without_a_terminal_loads_the_newer_build() {
    let scratch = Scratch::new();
    let newer_ran = scratch.install_newer_dingo();
    let server = scratch.web_with_key("1");
    let port = server.listening_port();

    assert_ok(&request(port, "POST", "/api/reload", Some(KEY)));

    assert_eq!(server.listening_port(), port);
    assert_ok(&request(port, "GET", "/api/status", Some(KEY)));
    assert!(newer_ran.exists(), "reload kept the old build");
}

/// Linux names a replaced program "<path> (deleted)".
#[test]
fn reload_finds_a_build_installed_over_the_running_one() {
    let scratch = Scratch::new();
    let program = scratch.0.join("dingo-in-use");
    fs::copy(env!("CARGO_BIN_EXE_dingo"), &program).unwrap();
    let server = scratch.start_with_key(&program, "desktop");
    let port = server.listening_port();
    let status = request(port, "GET", "/api/status", Some(KEY));
    assert!(status.contains(r#""update_available":false"#), "{status}");

    let newer_ran = scratch.replace_program(&program);

    let status = request(port, "GET", "/api/status", Some(KEY));
    assert!(status.contains(r#""update_available":true"#), "{status}");
    assert_ok(&request(port, "POST", "/api/reload", Some(KEY)));
    assert_eq!(server.listening_port(), port);
    assert!(newer_ran.exists(), "reload did not find the new build");
}

/// The app runs `dingo web` and its daemon. A terminal next to it is still the user's.
#[test]
fn the_user_can_approve_in_a_terminal_while_the_app_is_open() {
    let scratch = Scratch::new();
    let server = Server::spawn(&mut scratch.web());
    server.listening_port();
    let project = scratch.0.join("project");
    fs::create_dir_all(project.join(".dingo")).unwrap();
    fs::write(
        project.join(".dingo/config.toml"),
        "[verify]\ncommands = [\"true\"]\n",
    )
    .unwrap();
    // `web()` gives the environment, the shell stands for the terminal.
    let from_terminal = |script: &str| {
        let web = scratch.web();
        let mut shell = Command::new("/bin/sh");
        for (key, value) in web.get_envs() {
            match value {
                Some(value) => shell.env(key, value),
                None => shell.env_remove(key),
            };
        }
        shell.args(["-c", script, env!("CARGO_BIN_EXE_dingo")]);
        shell.current_dir(&project).output().unwrap()
    };
    let approved = from_terminal("\"$0\" trust approve config");
    assert!(approved.status.success(), "{approved:?}");
    // What the stand-ins for `claude` and `codex` ask.
    let asked = from_terminal("\"$0\" inside-run");
    assert!(asked.status.success(), "{asked:?}");
}

#[test]
fn a_made_up_listener_number_is_ignored() {
    let scratch = Scratch::new();
    for number in ["", "-1", "0", "1", "999", "x"] {
        let mut command = scratch.web();
        let server = Server::spawn(command.env("DINGO_WEB_LISTENER_FD", number));
        let refused = request(server.listening_port(), "GET", "/api/status", None);
        assert!(refused.starts_with("HTTP/1.1 401"), "{number}: {refused}");
    }
}
