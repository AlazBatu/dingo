//! Command-level smoke tests for the `dingo` binary with isolated temporary
//! `DINGO_HOME` directories. Covers paths with spaces/non-ASCII characters,
//! profile/path validation, and an offline `opencode` stub run without network.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("{prefix}-{}-{nanos}-{id}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    /// Short ASCII name suitable for Unix domain socket paths (macOS limit ~104 bytes).
    #[cfg(unix)]
    fn short(prefix: &str) -> Self {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "{prefix}-{:x}-{:x}-{id:x}",
            std::process::id(),
            nanos & 0xffff_ffff
        ));
        fs::create_dir_all(&dir).expect("create short temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn dingo_command(home: &Path, fake_home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_dingo"));
    cmd.env("DINGO_HOME", home)
        .env("HOME", fake_home)
        .env_remove("DINGO_PROFILE")
        .env_remove("DINGO_DATA_DIR")
        .env_remove("DINGO_RUN_ID")
        .env_remove("DINGO_STUB_LOG")
        .env_remove("DINGO_UPDATE_URL")
        .env_remove("DINGO_UPDATE_REPO");
    cmd
}

fn assert_success(output: &Output, what: &str) {
    assert!(
        output.status.success(),
        "{what} failed with {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn init_git_repo(dir: &Path) {
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-q", "-b", "main"]);
    fs::write(dir.join("README.md"), "# repo\n").expect("write readme");
    git(&["add", "."]);
    git(&[
        "-c",
        "user.name=tester",
        "-c",
        "user.email=tester@local",
        "commit",
        "-q",
        "-m",
        "init",
    ]);
}

const OPENCODE_STUB_SOURCE: &str = r#"
use std::env;
use std::fs::OpenOptions;
use std::io::Write;

fn main() {
    if let Ok(path) = env::var("DINGO_STUB_LOG") {
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(file, "invoked");
        }
    }
    println!("{{\"type\":\"step_start\",\"sessionID\":\"oc-smoke-1\"}}");
    println!("{{\"type\":\"text\",\"part\":{{\"type\":\"text\",\"text\":\"smoke ok\"}}}}");
    println!("{{\"type\":\"step_finish\",\"part\":{{\"reason\":\"stop\"}}}}");
}
"#;

fn compile_opencode_stub(bin_dir: &Path) -> PathBuf {
    fs::create_dir_all(bin_dir).expect("create stub bin dir");
    let source = bin_dir.join("offline_opencode_stub.rs");
    fs::write(&source, OPENCODE_STUB_SOURCE).expect("write stub source");
    let binary = if cfg!(windows) {
        bin_dir.join("opencode.exe")
    } else {
        bin_dir.join("opencode")
    };
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let output = Command::new(&rustc)
        .arg("--edition=2021")
        .arg("--crate-name")
        .arg("offline_opencode_stub")
        .arg(&source)
        .arg("-o")
        .arg(&binary)
        .output()
        .unwrap_or_else(|err| panic!("failed to invoke rustc {rustc:?} for stub: {err}"));
    assert!(
        output.status.success(),
        "failed to compile stub with rustc {rustc:?}:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    #[cfg(windows)]
    {
        // `resolve_cli_binary` probes `<dir>/opencode` (without `.exe`) on all platforms.
        fs::copy(&binary, bin_dir.join("opencode")).expect("copy opencode.exe alias");
    }
    binary
}

#[test]
fn init_status_and_profiles_are_isolated_with_spaces_and_non_ascii_paths() {
    let root = TempDir::new("ds cli smoke ü");
    let repo = root.0.join("repo with space café");
    fs::create_dir_all(&repo).expect("create repo dir");
    let home = root.0.join("dingo home ü");
    let fake_home = root.0.join("fake home");

    let out = dingo_command(&home, &fake_home)
        .current_dir(&repo)
        .args(["init", "--json"])
        .output()
        .expect("run dingo init");
    assert_success(&out, "dingo init --json");
    let init: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("parse init JSON output");
    assert_eq!(init["initialized"], true);
    assert!(repo.join(".dingo/config.toml").is_file());
    assert!(repo.join(".dingo/roles/hunter.md").is_file());
    assert!(repo.join(".dingo/roles/watchdog.md").is_file());

    let out = dingo_command(&home, &fake_home)
        .current_dir(&repo)
        .args(["status", "--json"])
        .output()
        .expect("run dingo status");
    assert_success(&out, "dingo status --json");
    let status: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("parse status JSON output");
    assert_eq!(status["count"], 0);
    assert_eq!(status["runs"], serde_json::json!([]));
    assert!(home.join("state.db").is_file());
    assert!(
        !fake_home.join(".local/share/dingo").exists(),
        "isolated HOME must not receive default data dir writes"
    );

    let out = dingo_command(&home, &fake_home)
        .current_dir(&repo)
        .args(["-p", "work_01", "status", "--json"])
        .output()
        .expect("run dingo status with profile");
    assert_success(&out, "dingo -p work_01 status --json");
    assert!(home.join("profiles/work_01/state.db").is_file());

    for bad_profile in ["../escape", "çalışma", "bad name"] {
        let out = dingo_command(&home, &fake_home)
            .current_dir(&repo)
            .args(["-p", bad_profile, "status", "--json"])
            .output()
            .expect("run dingo with invalid profile");
        assert!(
            !out.status.success(),
            "profile {bad_profile:?} must be rejected"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("invalid profile name"),
            "unexpected stderr for profile {bad_profile:?}: {stderr}"
        );
    }
    assert!(!home.join("profiles/escape").exists());

    let invalid_home = root.0.join("not a directory");
    fs::write(&invalid_home, "file, not a directory").expect("write invalid home file");
    let out = dingo_command(&invalid_home, &fake_home)
        .current_dir(&repo)
        .args(["status", "--json"])
        .output()
        .expect("run dingo status with file DINGO_HOME");
    assert!(
        !out.status.success(),
        "file DINGO_HOME path must fail cleanly"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("error:"), "unexpected stderr: {stderr}");
    assert!(
        !stderr.contains("panicked at"),
        "invalid path must not panic: {stderr}"
    );
}

#[test]
fn run_with_offline_opencode_stub_works_in_space_and_non_ascii_paths() {
    let root = TempDir::new("ds cli run ü");
    let repo = root.0.join("repo space café");
    fs::create_dir_all(&repo).expect("create repo dir");
    init_git_repo(&repo);
    let home = root.0.join("home ü space");
    let fake_home = root.0.join("fake home");
    let bin_dir = root.0.join("stub bin");
    let stub = compile_opencode_stub(&bin_dir);
    assert!(
        stub.is_file(),
        "stub binary must exist at {}",
        stub.display()
    );
    let log = root.0.join("invocations.log");

    let current_path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(
        std::iter::once(bin_dir.clone()).chain(std::env::split_paths(&current_path)),
    )
    .expect("join test PATH");

    let out = dingo_command(&home, &fake_home)
        .current_dir(&repo)
        .env("PATH", &path)
        .env("DINGO_STUB_LOG", &log)
        .args([
            "run",
            "say hello",
            "--worker",
            "opencode",
            "--no-review",
            "--no-tui",
            "--json",
        ])
        .output()
        .expect("run dingo run with offline stub");
    assert_success(&out, "dingo run with offline opencode stub");

    let stdout = String::from_utf8_lossy(&out.stdout);
    let result = stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|value| value["type"] == "run_result")
        .unwrap_or_else(|| {
            panic!(
                "missing run_result in stdout:\n{stdout}\nstderr:\n{}",
                String::from_utf8_lossy(&out.stderr)
            )
        });
    assert_eq!(result["status"], "completed");
    assert_eq!(result["exit_code"], 0);
    assert!(result["run_id"]
        .as_str()
        .is_some_and(|run_id| !run_id.is_empty()));
    let exec_dir = result["exec_dir"].as_str().expect("exec_dir string");
    assert!(
        exec_dir.contains("home ü space"),
        "exec_dir should live under the unicode DINGO_HOME path: {exec_dir}"
    );

    let invocations = fs::read_to_string(&log).expect("read stub invocation log");
    assert_eq!(
        invocations
            .lines()
            .filter(|line| !line.trim().is_empty())
            .count(),
        1,
        "stub should be invoked once: {invocations:?}"
    );
    assert!(home.join("state.db").is_file());

    let out = dingo_command(&home, &fake_home)
        .current_dir(&repo)
        .args(["status", "--json"])
        .output()
        .expect("run dingo status after run");
    assert_success(&out, "dingo status --json after run");
    let status: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("parse status JSON output");
    assert_eq!(status["count"], 1);
    assert_eq!(status["runs"][0]["prompt"], "say hello");
    assert_eq!(status["runs"][0]["status"], "completed");
    assert_eq!(status["runs"][0]["worker"], "opencode");
    assert!(
        !fake_home.join(".local/share/dingo").exists(),
        "isolated HOME must not receive default data dir writes"
    );
}

#[cfg(unix)]
mod daemon_smoke {
    use super::*;
    use dingo_core::server::{
        socket_path, ClientEnvelope, ClientRequest, ServerEnvelope, ServerMessage, PROTOCOL_VERSION,
    };
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    use std::process::{Child, ExitStatus, Stdio};
    use std::thread;
    use std::time::{Duration, Instant};

    struct DaemonChild {
        child: Child,
        pid: u32,
    }

    impl DaemonChild {
        fn spawn(home: &Path, fake_home: &Path) -> Self {
            let child = dingo_command(home, fake_home)
                .arg("serve")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn dingo serve");
            let pid = child.id();
            Self { child, pid }
        }

        fn wait_for_exit(&mut self, timeout: Duration) -> ExitStatus {
            let deadline = Instant::now() + timeout;
            loop {
                if let Some(status) = self.child.try_wait().expect("poll dingo serve") {
                    return status;
                }
                assert!(
                    Instant::now() < deadline,
                    "dingo serve did not exit within {timeout:?}"
                );
                thread::sleep(Duration::from_millis(20));
            }
        }
    }

    impl Drop for DaemonChild {
        fn drop(&mut self) {
            if matches!(self.child.try_wait(), Ok(None)) {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }
    }

    struct DaemonClient {
        stream: UnixStream,
        reader: BufReader<UnixStream>,
    }

    impl DaemonClient {
        fn connect(sock: &Path) -> std::io::Result<Self> {
            let stream = UnixStream::connect(sock)?;
            stream.set_read_timeout(Some(Duration::from_secs(5)))?;
            stream.set_write_timeout(Some(Duration::from_secs(5)))?;
            let reader = BufReader::new(stream.try_clone()?);
            Ok(Self { stream, reader })
        }

        fn request(&mut self, req_id: &str, request: ClientRequest) -> ServerMessage {
            let envelope = ClientEnvelope {
                req_id: Some(req_id.to_owned()),
                protocol_version: Some(PROTOCOL_VERSION),
                request,
            };
            let line = serde_json::to_string(&envelope).expect("serialize ClientEnvelope");
            writeln!(self.stream, "{line}").expect("write request");
            self.stream.flush().expect("flush request");
            loop {
                let mut line = String::new();
                let n = self
                    .reader
                    .read_line(&mut line)
                    .expect("read daemon response");
                assert!(n > 0, "unexpected EOF from daemon socket");
                let envelope: ServerEnvelope =
                    serde_json::from_str(line.trim()).expect("parse ServerEnvelope");
                if envelope.req_id.as_deref() == Some(req_id) {
                    return envelope.message;
                }
            }
        }
    }

    fn connect_until_ready(sock: &Path) -> DaemonClient {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match DaemonClient::connect(sock) {
                Ok(client) => return client,
                Err(err) => {
                    assert!(
                        Instant::now() < deadline,
                        "timed out connecting to {}: {err}",
                        sock.display()
                    );
                    thread::sleep(Duration::from_millis(20));
                }
            }
        }
    }

    fn daemon_pid(client: &mut DaemonClient, req_id: &str) -> u32 {
        match client.request(req_id, ClientRequest::Version) {
            ServerMessage::Version {
                build_id,
                pid,
                active_runs,
                ..
            } => {
                assert!(!build_id.is_empty());
                assert_eq!(active_runs, 0);
                pid
            }
            other => panic!("expected Version, got {other:?}"),
        }
    }

    #[test]
    fn serve_starts_answers_ping_and_version_stops_and_reconnects() {
        let root = TempDir::short("dsd");
        let home = &root.0;
        let fake_home = home.join("fake-home");
        let sock = socket_path(home);

        let mut daemon = DaemonChild::spawn(home, &fake_home);
        let mut client = connect_until_ready(&sock);
        assert_eq!(
            client.request("ping-1", ClientRequest::Ping),
            ServerMessage::Pong
        );
        let first_pid = daemon_pid(&mut client, "version-1");
        assert_eq!(first_pid, daemon.pid);
        assert_eq!(
            client.request("stop-1", ClientRequest::Shutdown),
            ServerMessage::Pong
        );
        drop(client);
        let status = daemon.wait_for_exit(Duration::from_secs(5));
        assert!(status.success(), "first daemon exited with {status:?}");
        assert!(!sock.exists(), "socket must be removed after shutdown");
        drop(daemon);

        let mut daemon2 = DaemonChild::spawn(home, &fake_home);
        let mut client2 = connect_until_ready(&sock);
        assert_eq!(
            client2.request("ping-2", ClientRequest::Ping),
            ServerMessage::Pong
        );
        let second_pid = daemon_pid(&mut client2, "version-2");
        assert_eq!(second_pid, daemon2.pid);
        assert_ne!(
            second_pid, first_pid,
            "restart must launch a fresh daemon process"
        );
        assert_eq!(
            client2.request("stop-2", ClientRequest::Shutdown),
            ServerMessage::Pong
        );
        drop(client2);
        let status = daemon2.wait_for_exit(Duration::from_secs(5));
        assert!(status.success(), "second daemon exited with {status:?}");
        assert!(!sock.exists(), "socket must be removed after shutdown");
    }
}

/// The default was a fixed `opencode`, so a first session failed on a computer without it.
#[cfg(unix)]
#[test]
fn a_fresh_project_uses_a_tool_that_is_installed_and_logged_in() {
    use std::os::unix::fs::PermissionsExt;
    let home = TempDir::short("dw");
    let fake_home = TempDir::new("dingo-default-home");
    let project = TempDir::new("dingo-default-project");
    let bin = TempDir::new("dingo-default-bin");
    init_git_repo(&project.0);
    // Claude comes first, but its login has run out.
    for (name, script) in [
        (
            "claude",
            "#!/bin/sh\necho '{\"loggedIn\": false}'\nexit 1\n",
        ),
        ("codex", "#!/bin/sh\nexit 1\n"),
    ] {
        let tool = bin.0.join(name);
        fs::write(&tool, script).unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::create_dir(fake_home.0.join(".codex")).unwrap();
    fs::write(fake_home.0.join(".codex/auth.json"), "{}").unwrap();
    let path = format!("{}:/usr/bin:/bin", bin.0.display());

    let init = dingo_command(&home.0, &fake_home.0)
        .arg("init")
        .env("PATH", &path)
        .current_dir(&project.0)
        .output()
        .unwrap();
    assert_success(&init, "dingo init");
    let doctor = dingo_command(&home.0, &fake_home.0)
        .arg("doctor")
        .env("PATH", &path)
        .env_remove("NVM_DIR")
        .current_dir(&project.0)
        .output()
        .unwrap();
    let report = String::from_utf8_lossy(&doctor.stdout);
    assert!(report.contains("backend=codex"), "{report}");
}

#[test]
fn a_document_that_needs_too_much_memory_ends_its_reader_only() {
    let dir = TempDir::new("dingo-preview-memory");
    let file = dir.0.join("large.csv");
    fs::write(&file, "a,b,c,d,e,f,g,h\n".repeat(1_500_000)).unwrap();
    let read = |limit: &str| {
        dingo_command(&dir.0, &dir.0)
            .args(["preview-worker", "--memory-mb", limit, "csv"])
            .arg(&file)
            .output()
            .unwrap()
    };
    let stopped = read("60");
    assert_eq!(stopped.status.code(), Some(77), "{stopped:?}");
    assert!(stopped.stdout.is_empty());
    fs::write(&file, "a,b\n1,2\n").unwrap();
    assert_success(&read("1024"), "small file");
}

#[test]
fn a_sheet_with_only_colors_is_not_empty() {
    let dir = TempDir::new("dingo-preview-colors");
    let sheet = |part: &str| -> serde_json::Value {
        let read = dingo_command(&dir.0, &dir.0)
            .args(["preview-worker", "--part", part, "sheet"])
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/drawing.xlsx"
            ))
            .output()
            .unwrap();
        assert_success(&read, "sheet");
        serde_json::from_slice(&read.stdout).unwrap()
    };
    let drawing = sheet("0");
    // White in F9 adds nothing.
    assert_eq!(
        (&drawing["height"], &drawing["width"]),
        (&4.into(), &4.into())
    );
    assert_eq!(drawing["rows"][2][2]["bg"], "#db2777");
    assert_eq!(drawing["rows"][3][3]["bg"], "#16a34a");
    assert_eq!(sheet("1")["rows"].as_array().unwrap().len(), 0);
}
