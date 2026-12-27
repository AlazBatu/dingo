//! What a run says about its end. The CLIs are shell scripts that speak the real protocol of
//! Codex, which brings its own sandbox: these tests also pass inside another one.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use dingo_core::adapter::{CliAdapter, ProgramAgent, ProviderId};
use dingo_core::engine::{continue_run, execute_run, ContinueOptions, RunOptions, RunStatus};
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
        self.run_as(agent, by_daemon, dingo_core::actor::ActorContext::user())
    }

    fn run_as(
        &self,
        agent: &dyn CliAdapter,
        by_daemon: bool,
        actor: dingo_core::actor::ActorContext,
    ) -> RunRecord {
        let options = RunOptions {
            actor,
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

/// How Codex 0.179 tells that a subscription is used up.
fn used_up(resets_at: i64) -> String {
    codex(&format!(
        r#"echo '{{"method":"account/rateLimits/updated","params":{{"rateLimits":{{"limitId":"codex","primary":{{"usedPercent":100,"windowDurationMins":300,"resetsAt":{resets_at}}},"secondary":{{"usedPercent":30,"windowDurationMins":10080,"resetsAt":{}}}}}}}}}'
echo '{{"method":"turn/completed","params":{{"threadId":"s-1","turn":{{"id":"t-1","status":"failed","error":{{"message":"You have reached the limit of this window.","codexErrorInfo":"usageLimitExceeded"}}}}}}}}'"#,
        resets_at + 500_000
    ))
}

#[test]
fn a_used_up_subscription_waits_and_survives_a_restart() {
    let project = Project::new();
    let resets_at = now_ms() / 1000 + 3600;
    let binary = project.cli(&used_up(resets_at));
    let run = project.run(ProviderId::CODEX, &binary, true);
    assert_eq!(run.status, RunStatus::Waiting, "{:?}", run.error);
    assert_eq!(run.waits_until_ms, Some(resets_at * 1000));
    assert_eq!(run.session_id.as_deref(), Some("s-1"), "the same session");
    assert_eq!(run.provider, ProviderId::CODEX);
    assert_eq!(run.end, None, "it is not over");

    let next = SqliteStore::open(&project.root.join("data/state.db")).unwrap();
    let before = next.get_run(&run.id).unwrap().unwrap();
    assert_eq!(before.status, RunStatus::Waiting);
    next.recover_stale_runs(None).unwrap();
    next.recover_stale_direct_runs(0).unwrap();
    assert_eq!(next.get_run(&run.id).unwrap().unwrap(), before);

    // Then the same conversation of Codex goes on.
    let heard = project.root.join("heard");
    let done = r#"echo '{"method":"turn/completed","params":{"threadId":"s-1","turn":{"id":"t-1","status":"completed"}}}'"#;
    let script = codex(done).replace(
        "read -r line",
        &format!(
            "read -r line; printf '%s\\n' \"$line\" >> '{}'",
            heard.display()
        ),
    );
    dingo_core::inbox::enqueue_message(
        &project.root.join("data"),
        &run.id,
        "resumed",
        dingo_core::inbox::DeliveryLane::Steer,
        "go on with the task",
        false,
        now_ms(),
    )
    .unwrap();
    let options = ContinueOptions {
        data_dir: project.root.join("data"),
        follow_up_prompt: String::new(),
        watchdog: None,
        max_retries: 0,
        max_tool_calls: 10,
        context_window_tokens: 200_000,
        auto_compact_threshold_pct: 80,
        verify: Default::default(),
        role_instructions: None,
        watchdog_instructions: None,
        cancel_flag: None,
        permission_policy: Default::default(),
        approval_handler: Some(Arc::new(|_| true)),
    };
    let agent = ProgramAgent::with_binary(ProviderId::CODEX, project.cli(&script));
    let run = continue_run(&next, &run.id, &agent, None, &options, &mut |_| {}).unwrap();
    assert_eq!(run.status, RunStatus::Completed, "{:?}", run.error);
    assert_eq!((run.waits_until_ms, run.error), (None, None));
    let heard = fs::read_to_string(heard).unwrap();
    let resume = heard.lines().find(|line| line.contains("thread/resume"));
    assert!(resume.is_some_and(|line| line.contains("s-1")), "{heard}");
    assert!(heard.contains("go on with the task"), "{heard}");
}

#[test]
fn a_limit_fails_as_before_without_a_time_or_without_the_daemon() {
    let project = Project::new();
    let long_ago = project.run(ProviderId::CODEX, &project.cli(&used_up(1_000)), true);
    assert_eq!(long_ago.status, RunStatus::Failed);
    let binary = project.cli(&used_up(now_ms() / 1000 + 3600));
    let agent = ProgramAgent::with_binary(ProviderId::CODEX, &binary);
    let actor = |trigger: &str| {
        let mut actor = dingo_core::actor::ActorContext::user();
        actor.trigger = Some(trigger.to_owned());
        actor
    };
    assert_eq!(
        project.run_as(&agent, true, actor("room")).status,
        RunStatus::Failed
    );

    // `codex exec`, which gives nothing but a text.
    let exec = r#"case "$*" in *"sandbox -P"*) exit 0 ;; esac
cat > /dev/null
echo '{"type":"turn.failed","error":{"message":"You have hit your usage limit. Try again at Jan 5th, 2099 3:45 PM."}}'
exit 1"#;
    let run = project.run(ProviderId::CODEX, &project.cli(exec), false);
    assert_eq!(run.status, RunStatus::Failed, "nobody would start it again");
    assert_eq!(run.waits_until_ms, None);
}
