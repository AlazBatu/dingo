//! What a run says about its end. The CLIs are shell scripts that speak the real protocol of
//! Codex, which brings its own sandbox: these tests also pass inside another one.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use dingo_core::adapter::{CliAdapter, ProgramAgent, ProviderId};
use dingo_core::engine::{execute_run, RunOptions};
use dingo_core::store::{now_ms, RunRecord, SqliteStore};
use dingo_core::workspace::MergePolicy;
use serde_json::Value;

#[path = "common/isolated_home.rs"]
mod isolated_home;

struct Project {
    root: PathBuf,
    store: SqliteStore,
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Project {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("dingo-run-ends-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(root.join("data")).unwrap();
        fs::create_dir_all(root.join("work")).unwrap();
        let store = SqliteStore::open(&root.join("data/state.db")).unwrap();
        Self { root, store }
    }

    fn cli(&self, script: &str) -> PathBuf {
        let path = self.root.join("cli");
        fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn run(&self, cli: ProviderId, binary: &Path, by_daemon: bool) -> RunRecord {
        self.run_with(&ProgramAgent::with_binary(cli, binary), by_daemon)
    }

    /// Runs one turn. Only the daemon can start a later one, and it has somebody to ask.
    fn run_with(&self, agent: &dyn CliAdapter, by_daemon: bool) -> RunRecord {
        let options = RunOptions {
            actor: dingo_core::actor::ActorContext::user(),
            project_root: self.root.join("work"),
            data_dir: self.root.join("data"),
            prompt: "do the work".into(),
            provider: agent.kind(),
            watchdog: None,
            merge_policy: MergePolicy::ManualApproval,
            isolated_worktree: false,
            max_retries: 0,
            max_tool_calls: 10,
            verify: Default::default(),
            role_instructions: None,
            watchdog_instructions: None,
            parent_run_id: None,
            role_name: "alpha".into(),
            cancel_flag: None,
            permission_policy: Default::default(),
            approval_handler: by_daemon
                .then(|| Arc::new(|_| true) as dingo_core::permissions::ApprovalCallback),
        };
        execute_run(&self.store, agent, None, &options, &mut |_| {}).unwrap()
    }
}

/// An app-server of Codex that starts the turn and then does what `then` says.
fn codex(then: &str) -> String {
    format!(
        r#"case "$*" in *"sandbox -P"*) exit 0 ;; esac
read -r line; echo '{{"id":1,"result":{{}}}}'
read -r line; read -r line
echo '{{"id":2,"result":{{"thread":{{"id":"s-1"}},"model":"m","activePermissionProfile":{{"id":"dingo-run"}}}}}}'
read -r line
echo '{{"id":3,"result":{{"turn":{{"id":"t-1"}}}}}}'
{then}"#
    )
}

fn end_of(run: &RunRecord) -> Value {
    serde_json::to_value(run).unwrap()["end"].clone()
}

#[test]
fn a_cli_that_breaks_off_leaves_its_code_and_its_last_words() {
    let project = Project::new();
    let key = "sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789";
    let script = codex(&format!(
        "echo 'starting' >&2; echo 'token {key} is bad' >&2; echo 'giving up' >&2; exit 3"
    ));
    let run = project.run(ProviderId::CODEX, &project.cli(&script), true);
    assert_eq!(run.status.as_str(), "failed");
    let end = end_of(&run);
    assert_eq!(end["exit_code"], 3, "{end}");
    assert_eq!(end["signal"], Value::Null);
    assert_eq!(end["stopped_by"], "unknown", "nobody said that they did");
    let said = end["last_error"].as_str().unwrap();
    assert!(said.contains("giving up"), "{said}");
    assert!(!said.contains(key), "{said}");
    assert!((now_ms() - end["at_ms"].as_i64().unwrap()).abs() < 60_000);
}

#[test]
fn a_cli_that_was_killed_leaves_the_signal() {
    let project = Project::new();
    let run = project.run(ProviderId::CODEX, &project.cli(&codex("kill -9 $$")), true);
    let end = end_of(&run);
    assert_eq!(end["signal"], 9, "{end}");
    assert_eq!(end["exit_code"], Value::Null);
    assert_eq!(end["stopped_by"], "unknown");
}

#[test]
fn a_run_that_reached_its_time_limit_says_so() {
    let project = Project::new();
    let binary = project.cli(&codex("sleep 20"));
    let agent = ProgramAgent::with_binary(ProviderId::CODEX, &binary)
        .with_timeouts(Some(std::time::Duration::from_millis(400)), None);
    let run = project.run_with(&agent, true);
    let end = end_of(&run);
    assert_eq!(end["stopped_by"], "time_limit", "{end}");
    assert_eq!(end["exit_code"], Value::Null, "Dingo ended it");
}

#[test]
fn a_run_that_works_again_has_no_end() {
    let project = Project::new();
    let run = project.run(ProviderId::CODEX, &project.cli(&codex("exit 3")), true);
    assert!(run.end.is_some());
    let done = codex(
        r#"echo '{"method":"turn/completed","params":{"threadId":"s-1","turn":{"id":"t-1","status":"completed"}}}'"#,
    );
    let run = project.run(ProviderId::CODEX, &project.cli(&done), true);
    assert_eq!((run.status.as_str(), run.end), ("completed", None));
}
