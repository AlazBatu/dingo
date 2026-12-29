//! Offline end-to-end tests for `ClientRequest::FollowOnce` delivery idempotency
//! backed by SQLite `follow_receipts` (`claim_follow` / `finish_follow`).
//! No network, no sleeps.
//!
//! Genuine Unix-only case: the daemon transport exposes only `UnixStream` /
//! `UnixListener` sockets (`std::os::unix::net`).

#![cfg(unix)]

mod common;

use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use common::offline_opencode_stub;
use dingo_core::adapter::{AgentEvent, ProviderId};
use dingo_core::engine::RunStatus;
use dingo_core::server::{
    run_server, socket_path, ClientEnvelope, ClientRequest, ServerEnvelope, ServerMessage,
    PROTOCOL_VERSION,
};
use dingo_core::store::{RunRecord, SqliteStore};
use dingo_core::workspace::MergePolicy;

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let short = &uuid::Uuid::new_v4().to_string()[..8];
        let dir = std::env::temp_dir().join(format!("{prefix}-{short}"));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct PathGuard {
    _lock: MutexGuard<'static, ()>,
    previous_path: Option<OsString>,
    previous_stub_log: Option<OsString>,
}

impl PathGuard {
    fn prepend(bin_dir: &Path, invocations_log: &Path) -> Self {
        let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let previous_path = std::env::var_os("PATH");
        let mut dirs = vec![bin_dir.to_path_buf()];
        if let Some(ref existing) = previous_path {
            dirs.extend(std::env::split_paths(existing));
        }
        let joined = std::env::join_paths(dirs).expect("join PATH");
        std::env::set_var("PATH", joined);
        let previous_stub_log = std::env::var_os("DINGO_STUB_LOG");
        std::env::set_var("DINGO_STUB_LOG", invocations_log);
        Self {
            _lock: lock,
            previous_path,
            previous_stub_log,
        }
    }
}

impl Drop for PathGuard {
    fn drop(&mut self) {
        match &self.previous_path {
            Some(prev) => std::env::set_var("PATH", prev),
            None => std::env::remove_var("PATH"),
        }
        match &self.previous_stub_log {
            Some(prev) => std::env::set_var("DINGO_STUB_LOG", prev),
            None => std::env::remove_var("DINGO_STUB_LOG"),
        }
    }
}

fn git(dir: &Path, args: &[&str]) {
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
}

fn init_repo(dir: &Path) {
    git(dir, &["init", "-b", "main"]);
    fs::write(dir.join("README.md"), "# repo\n").expect("write readme");
    git(dir, &["add", "."]);
    git(
        dir,
        &[
            "-c",
            "user.name=tester",
            "-c",
            "user.email=tester@local",
            "commit",
            "-m",
            "init",
        ],
    );
}

fn invocation_count(invocations_log: &Path) -> usize {
    match fs::read_to_string(invocations_log) {
        Ok(content) => content.lines().filter(|l| !l.trim().is_empty()).count(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => 0,
        Err(err) => panic!("read invocations log: {err}"),
    }
}

fn seed_run(store: &SqliteStore, id: &str, project_root: &Path, status: RunStatus) {
    let record = RunRecord {
        routing: None,
        bot_id: None,
        bot_revision_id: None,
        project_id: None,
        trigger: None,
        id: id.to_owned(),
        parent_run_id: None,
        role_name: "alpha".to_owned(),
        project_root: project_root.to_path_buf(),
        prompt: "initial prompt".to_owned(),
        provider: ProviderId::OPENCODE,
        watchdog: None,
        status,
        merge_policy: MergePolicy::ManualApproval,
        input_tokens: 0,
        output_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        session_id: None,
        compacted_context: None,
        context_used: None,
        end: None,
        waits_until_ms: None,
        created_at_ms: 1_700_000_000_000,
        updated_at_ms: 1_700_000_000_000,
        summary: None,
        error: None,
        worktree_path: None,
        branch_name: None,
        base_branch: None,
        name: Some(format!("Test-{id}")),
    };
    store.insert_run(&record).expect("insert seeded run");
}

struct TestClient {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
}

impl TestClient {
    fn connect(sock: &Path) -> Self {
        let deadline = Instant::now() + Duration::from_secs(5);
        let stream = loop {
            match UnixStream::connect(sock) {
                Ok(s) => break s,
                Err(err) => {
                    assert!(
                        Instant::now() < deadline,
                        "timed out connecting to {}: {err}",
                        sock.display()
                    );
                    thread::yield_now();
                }
            }
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set read timeout");
        let reader = BufReader::new(stream.try_clone().expect("clone unix stream"));
        Self { stream, reader }
    }

    fn send(&mut self, req_id: Option<&str>, request: ClientRequest) {
        let envelope = ClientEnvelope {
            req_id: req_id.map(ToOwned::to_owned),
            protocol_version: Some(PROTOCOL_VERSION),
            request,
        };
        let line = serde_json::to_string(&envelope).expect("serialize ClientEnvelope");
        writeln!(self.stream, "{line}").expect("write request");
        self.stream.flush().expect("flush request");
    }

    fn read_envelope(&mut self) -> ServerEnvelope {
        let mut line = String::new();
        let n = self
            .reader
            .read_line(&mut line)
            .expect("read server response");
        assert!(n > 0, "unexpected EOF from daemon socket");
        serde_json::from_str(line.trim()).expect("parse ServerEnvelope")
    }

    fn ping_sync(&mut self, req_id: &str) -> Vec<ServerEnvelope> {
        self.send(Some(req_id), ClientRequest::Ping);
        let mut prior = Vec::new();
        loop {
            let env = self.read_envelope();
            if env.req_id.as_deref() == Some(req_id) {
                assert_eq!(
                    env.message,
                    ServerMessage::Pong,
                    "expected Pong for {req_id}"
                );
                return prior;
            }
            prior.push(env);
        }
    }

    fn wait_for_run_completed(&mut self, run_id: &str) -> RunRecord {
        loop {
            let env = self.read_envelope();
            match env.message {
                ServerMessage::RunCompleted { run } if run.id == run_id => return run,
                ServerMessage::Error { message } => {
                    panic!("unexpected daemon error while waiting for {run_id}: {message}");
                }
                _ => {}
            }
        }
    }
}

struct TestHarness {
    _path_guard: PathGuard,
    repo: TempDir,
    data: TempDir,
    invocations_log: PathBuf,
    sock: PathBuf,
    observer: TestClient,
}

fn start_harness(prefix: &str, seed: Option<(&str, RunStatus)>) -> TestHarness {
    let repo = TempDir::new(&format!("{prefix}-repo"));
    init_repo(&repo.0);
    let data = TempDir::new(&format!("{prefix}-data"));
    let invocations_log = data.0.join("invocations.log");
    let stub_dir = offline_opencode_stub()
        .parent()
        .expect("offline opencode stub has parent dir");

    let path_guard = PathGuard::prepend(stub_dir, &invocations_log);

    if let Some((run_id, status)) = seed {
        let store = SqliteStore::open(&data.0.join("state.db")).expect("open store");
        seed_run(&store, run_id, &repo.0, status);
    }

    let server_dir = data.0.clone();
    thread::spawn(move || {
        let _ = run_server(&server_dir);
    });

    let sock = socket_path(&data.0);
    let mut observer = TestClient::connect(&sock);
    observer.ping_sync("observer-ready");

    TestHarness {
        _path_guard: path_guard,
        repo,
        data,
        invocations_log,
        sock,
        observer,
    }
}

#[test]
fn follow_once_retry_with_same_message_id_after_response_loss_is_idempotent() {
    let mut h = start_harness("df-idem1", Some(("run-idem-1", RunStatus::Completed)));
    let store = SqliteStore::open(&h.data.0.join("state.db")).expect("open store");

    // Client 1 sends FollowOnce, confirms daemon accepted the request (Ping/Pong),
    // and drops before reading RunCompleted (simulating response loss).
    let mut client1 = TestClient::connect(&h.sock);
    client1.send(
        Some("f1"),
        ClientRequest::FollowOnce {
            run_id: "run-idem-1".to_owned(),
            message_id: "msg-1".to_owned(),
            prompt: "first follow-up".into(),
            no_review: true,
            written_ms: None,
        },
    );
    let prior = client1.ping_sync("sync-1");
    assert!(
        !prior
            .iter()
            .any(|e| matches!(e.message, ServerMessage::Error { .. })),
        "initial FollowOnce must succeed, got: {prior:?}"
    );
    drop(client1);

    let completed = h.observer.wait_for_run_completed("run-idem-1");
    assert_eq!(completed.status, RunStatus::Completed);
    assert_eq!(invocation_count(&h.invocations_log), 1);
    assert_eq!(store.list_runs(10).expect("list runs").len(), 1);

    // Client 2 reconnects and retries FollowOnce with the same message_id.
    let mut client2 = TestClient::connect(&h.sock);
    client2.send(
        Some("f1-retry"),
        ClientRequest::FollowOnce {
            run_id: "run-idem-1".to_owned(),
            message_id: "msg-1".to_owned(),
            prompt: "first follow-up".into(),
            no_review: true,
            written_ms: None,
        },
    );
    let retry_replies = client2.ping_sync("sync-2");
    assert!(
        !retry_replies
            .iter()
            .any(|e| matches!(e.message, ServerMessage::Error { .. })),
        "duplicate FollowOnce must be acknowledged without error, got: {retry_replies:?}"
    );

    let observer_events = h.observer.ping_sync("obs-after-retry");
    assert!(
        !observer_events.iter().any(|e| matches!(
            e.message,
            ServerMessage::Progress { .. } | ServerMessage::RunCompleted { .. }
        )),
        "duplicate FollowOnce must not spawn another turn: {observer_events:?}"
    );

    assert_eq!(
        invocation_count(&h.invocations_log),
        1,
        "provider adapter must only be invoked once"
    );
    assert_eq!(
        store.list_runs(10).expect("list runs").len(),
        1,
        "retry must not create a second run"
    );
    let user_events: Vec<_> = store
        .list_events("run-idem-1")
        .expect("list events")
        .into_iter()
        .filter(|e| e.role == "user")
        .collect();
    assert_eq!(user_events.len(), 1);
    assert!(matches!(
        &user_events[0].event,
        AgentEvent::TextDelta { text } if text == "first follow-up"
    ));
}

#[test]
fn follow_once_with_distinct_message_id_proceeds_normally() {
    let mut h = start_harness("df-idem2", Some(("run-idem-2", RunStatus::Completed)));
    let store = SqliteStore::open(&h.data.0.join("state.db")).expect("open store");
    let mut client = TestClient::connect(&h.sock);

    client.send(
        Some("turn-1"),
        ClientRequest::FollowOnce {
            run_id: "run-idem-2".to_owned(),
            message_id: "msg-alpha".to_owned(),
            prompt: "turn alpha".into(),
            no_review: true,
            written_ms: None,
        },
    );
    let first = h.observer.wait_for_run_completed("run-idem-2");
    assert_eq!(first.status, RunStatus::Completed);
    assert_eq!(invocation_count(&h.invocations_log), 1);

    client.send(
        Some("turn-2"),
        ClientRequest::FollowOnce {
            run_id: "run-idem-2".to_owned(),
            message_id: "msg-beta".to_owned(),
            prompt: "turn beta".into(),
            no_review: true,
            written_ms: None,
        },
    );
    let second = h.observer.wait_for_run_completed("run-idem-2");
    assert_eq!(second.status, RunStatus::Completed);
    assert_eq!(invocation_count(&h.invocations_log), 2);
    assert_eq!(store.list_runs(10).expect("list runs").len(), 1);

    let user_texts: Vec<String> = store
        .list_events("run-idem-2")
        .expect("list events")
        .into_iter()
        .filter(|e| e.role == "user")
        .filter_map(|e| match e.event {
            AgentEvent::TextDelta { text } => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(user_texts, vec!["turn alpha", "turn beta"]);
}

#[test]
fn rejected_follow_once_releases_receipt_for_same_message_id_retry() {
    // Start the server before seeding a Running run so recover_stale_runs() does not flip it.
    let mut h = start_harness("df-idem3", None);
    let store = SqliteStore::open(&h.data.0.join("state.db")).expect("open store");
    seed_run(&store, "run-idem-3", &h.repo.0, RunStatus::Running);

    let mut client = TestClient::connect(&h.sock);
    client.send(
        Some("rej-1"),
        ClientRequest::FollowOnce {
            run_id: "run-idem-3".to_owned(),
            message_id: "msg-retry".to_owned(),
            prompt: "retryable turn".into(),
            no_review: true,
            written_ms: None,
        },
    );
    let err_env = client.read_envelope();
    assert_eq!(err_env.req_id.as_deref(), Some("rej-1"));
    match err_env.message {
        ServerMessage::Error { message } => {
            assert!(
                message.contains("cannot be continued"),
                "unexpected rejection error: {message}"
            );
        }
        other => panic!("expected Error for rejected FollowOnce, got {other:?}"),
    }
    assert_eq!(invocation_count(&h.invocations_log), 0);

    // Run becomes continuable; retrying with the same message_id must now succeed.
    store
        .transition_run_status("run-idem-3", RunStatus::Failed, None, Some("released"))
        .expect("transition run to failed");

    client.send(
        Some("retry-ok"),
        ClientRequest::FollowOnce {
            run_id: "run-idem-3".to_owned(),
            message_id: "msg-retry".to_owned(),
            prompt: "retryable turn".into(),
            no_review: true,
            written_ms: None,
        },
    );
    let retry_prior = client.ping_sync("sync-ok");
    assert!(
        !retry_prior
            .iter()
            .any(|e| matches!(e.message, ServerMessage::Error { .. })),
        "retry after rejection must succeed, got: {retry_prior:?}"
    );

    let completed = h.observer.wait_for_run_completed("run-idem-3");
    assert_eq!(completed.status, RunStatus::Completed);
    assert_eq!(invocation_count(&h.invocations_log), 1);

    // A subsequent replay of the now-accepted message_id stays idempotent.
    client.send(
        Some("replay-ok"),
        ClientRequest::FollowOnce {
            run_id: "run-idem-3".to_owned(),
            message_id: "msg-retry".to_owned(),
            prompt: "retryable turn".into(),
            no_review: true,
            written_ms: None,
        },
    );
    let replay_prior = client.ping_sync("sync-replay");
    assert!(
        !replay_prior
            .iter()
            .any(|e| matches!(e.message, ServerMessage::Error { .. })),
        "replay after acceptance must return Ok, got: {replay_prior:?}"
    );
    assert_eq!(invocation_count(&h.invocations_log), 1);
}
