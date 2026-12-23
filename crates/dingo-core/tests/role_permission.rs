//! A role's `permission: read-only` must hold on every turn and spawn path, observed through
//! the arguments an offline `opencode` stub receives.

#![cfg(unix)]

#[path = "common/isolated_home.rs"]
mod isolated_home;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use dingo_core::adapter::CliKind;
use dingo_core::engine::RunStatus;
use dingo_core::server::{
    run_server, socket_path, ClientEnvelope, ClientRequest, ServerEnvelope, ServerMessage,
    PROTOCOL_VERSION,
};
use dingo_core::store::{RunRecord, SqliteStore};
use dingo_core::workspace::MergePolicy;

static ENV_LOCK: Mutex<()> = Mutex::new(());

/// A project with a read-only `auditor` role and an `opencode` stub that logs its arguments.
struct Fixture {
    root: PathBuf,
    _env: MutexGuard<'static, ()>,
}

impl Fixture {
    fn new() -> Self {
        let env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let id = &uuid::Uuid::new_v4().to_string()[..8];
        let root = std::env::temp_dir().join(format!("dg-role-{id}"));
        for dir in ["repo/.dingo/roles", "data", "bin"] {
            fs::create_dir_all(root.join(dir)).expect("create dirs");
        }
        fs::write(
            root.join("repo/.dingo/roles/auditor.md"),
            "---\nname: auditor\ndescription: Audits\nworker: opencode\npermission: read-only\n---\n\nAudit.\n",
        )
        .expect("write role");
        let stub = root.join("bin/opencode");
        fs::write(
            &stub,
            format!(
                "#!/bin/sh\necho \"$@\" >> '{}'\n\
                 echo '{{\"type\":\"text\",\"part\":{{\"type\":\"text\",\"text\":\"done\"}}}}'\n\
                 echo '{{\"type\":\"step_finish\",\"part\":{{\"reason\":\"stop\"}}}}'\n",
                root.join("args.log").display()
            ),
        )
        .expect("write stub");
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).expect("chmod stub");
        let path = std::env::var_os("PATH").unwrap_or_default();
        let dirs = std::iter::once(root.join("bin")).chain(std::env::split_paths(&path));
        std::env::set_var("PATH", std::env::join_paths(dirs).expect("join PATH"));
        std::env::set_var("DINGO_HOME", root.join("data"));
        Self { root, _env: env }
    }

    fn repo(&self) -> PathBuf {
        self.root.join("repo")
    }

    fn data(&self) -> PathBuf {
        self.root.join("data")
    }

    fn assert_worker_was_read_only(&self) {
        let args = fs::read_to_string(self.root.join("args.log")).expect("the worker ran");
        assert!(args.contains("--agent plan"), "worker arguments: {args}");
        assert!(!args.contains("--auto"), "worker arguments: {args}");
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn completed_auditor_run(repo: &Path) -> RunRecord {
    RunRecord {
        routing: None,
        bot_id: None,
        bot_revision_id: None,
        project_id: None,
        trigger: None,
        id: "audit-1".to_owned(),
        parent_run_id: None,
        role_name: "auditor".to_owned(),
        project_root: repo.to_path_buf(),
        prompt: "audit".to_owned(),
        worker: CliKind::OpenCode,
        reviewer: None,
        status: RunStatus::Completed,
        merge_policy: MergePolicy::ManualApproval,
        input_tokens: 0,
        output_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        session_id: None,
        compacted_context: None,
        context_used: None,
        created_at_ms: 1,
        updated_at_ms: 1,
        summary: None,
        error: None,
        worktree_path: None,
        branch_name: None,
        base_branch: None,
        name: Some("Auditor".to_owned()),
    }
}

#[test]
fn follow_up_turn_keeps_the_role_read_only() {
    let fixture = Fixture::new();
    let data = fixture.data();
    SqliteStore::open(&data.join("state.db"))
        .and_then(|store| store.insert_run(&completed_auditor_run(&fixture.repo())))
        .expect("seed run");
    let server_dir = data.clone();
    std::thread::spawn(move || run_server(&server_dir));

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut stream = loop {
        match UnixStream::connect(socket_path(&data)) {
            Ok(stream) => break stream,
            Err(err) => assert!(Instant::now() < deadline, "connect to daemon: {err}"),
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .expect("set read timeout");
    let request = ClientEnvelope {
        req_id: Some("follow".to_owned()),
        protocol_version: Some(PROTOCOL_VERSION),
        request: ClientRequest::FollowOnce {
            run_id: "audit-1".to_owned(),
            message_id: "m1".to_owned(),
            prompt: "now fix it".to_owned(),
            no_review: true,
        },
    };
    let request = serde_json::to_string(&request).expect("serialize request");
    writeln!(stream, "{request}").expect("send follow-up");
    for line in BufReader::new(stream).lines() {
        let line = line.expect("read daemon reply");
        let reply: ServerEnvelope = serde_json::from_str(&line).expect("parse reply");
        match reply.message {
            ServerMessage::RunCompleted { .. } => break,
            ServerMessage::Error { message } => panic!("daemon error: {message}"),
            _ => {}
        }
    }
    fixture.assert_worker_was_read_only();
}

#[test]
fn spawned_subagent_without_a_daemon_keeps_the_role_read_only() {
    let fixture = Fixture::new();
    let out = dingo_core::tools::execute_tool(
        &fixture.repo(),
        "spawn_subagent",
        &serde_json::json!({ "prompt": "audit", "role": "auditor", "no_review": true }),
    );
    assert!(!out.is_error, "{}", out.output);
    fixture.assert_worker_was_read_only();
}
