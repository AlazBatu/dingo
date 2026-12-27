// Genuine Unix-only case: the bidirectional app-server mock is a POSIX shell
// script that relies on executable script permissions and `read`/`case` builtins.
#![cfg(unix)]

use dingo_core::adapter::{
    AdapterError, AdapterRequest, AgentEvent, CliAdapter, ProgramAgent, ProviderId,
};
use dingo_core::permissions::ApprovalRequest;
use dingo_core::tools::{enter_run_context, ToolRunContext};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[path = "common/isolated_home.rs"]
mod isolated_home;

// Script a bidirectional app-server. Commands in the transcript are data only.
const SERVER: &str = r#"#!/bin/sh
set -eu
check() { case "$1" in *"$2"*) ;; *) echo "missing: $2" >&2; exit 2 ;; esac; }
check "$*" "app-server"
check "$*" "mcp_servers.dingo_session"
IFS= read -r msg; check "$msg" '"method":"initialize"'
echo '{"id":1,"result":{}}'
IFS= read -r msg; check "$msg" '"method":"initialized"'
IFS= read -r msg; check "$msg" '"approvalPolicy":"on-request"'
check "$msg" '"sandbox":"workspace-write"'
check "$msg" '"developerInstructions":"test rules"'
case "$msg" in
  *thread/resume*) check "$msg" '"threadId":"session-1"' ;;
  *) check "$msg" '"method":"thread/start"' ;;
esac
echo '{"id":2,"result":{"thread":{"id":"session-1"},"model":"test-model"}}'
IFS= read -r msg; check "$msg" '"method":"turn/start"'
check "$msg" '"threadId":"session-1"'
check "$msg" '"approvalsReviewer":"user"'
check "$msg" '"model":"test-model"'
check "$msg" 'test prompt'
case "$msg" in *"test rules"*) echo "instructions sent twice" >&2; exit 2 ;; esac
echo '{"id":3,"result":{"turn":{"id":"turn-1","status":"inProgress"}}}'
IFS= read -r msg; check "$msg" '"method":"skills/list"'
echo '{"id":5,"error":{"code":-32601,"message":"an older Codex does not know it"}}'
ask() {
    printf '%s\n' "$1"
    IFS= read -r reply
    check "$reply" "$2"
    check "$reply" "$3"
}
echo '{"method":"item/started","params":{"threadId":"session-1","turnId":"turn-1","item":{"id":"1","type":"commandExecution","command":"/bin/zsh -lc '"'"'docker ps'"'"'"}}}'
ask '{"method":"item/commandExecution/requestApproval","id":"a","params":{"threadId":"session-1","turnId":"turn-1","itemId":"1","reason":"List containers"}}' '"id":"a"' '"decision":"accept"'
ask '{"method":"item/commandExecution/requestApproval","id":19,"params":{"threadId":"session-1","turnId":"turn-1","itemId":"2","command":"curl http://localhost:8080"}}' '"id":19' '"decision":"decline"'
ask '{"method":"item/commandExecution/requestApproval","id":20,"params":{"threadId":"session-1","turnId":"turn-1","itemId":"3","command":"sudo echo forbidden"}}' '"id":20' '"decision":"decline"'
ask '{"method":"item/commandExecution/requestApproval","id":21,"params":{"threadId":"session-1","turnId":"wrong","itemId":"4","command":"docker ps"}}' '"id":21' '"decision":"decline"'
ask '{"method":"item/commandExecution/requestApproval","id":22,"params":{"threadId":"session-1","turnId":"turn-1","itemId":"5","networkApprovalContext":{"host":"localhost","protocol":"http","port":8080}}}' '"id":22' '"decision":"accept"'
ask '{"method":"item/commandExecution/requestApproval","id":23,"params":{"threadId":"session-1","turnId":"turn-1","itemId":"6","command":"docker ps","availableDecisions":["acceptForSession","decline"]}}' '"id":23' '"decision":"decline"'
ask '{"method":"item/permissions/requestApproval","id":24,"params":{"threadId":"session-1","turnId":"turn-1","itemId":"7","permissions":{"network":{"enabled":true}}}}' '"id":24' '"permissions":{"network":{"enabled":true}}'
echo '{"method":"thread/tokenUsage/updated","params":{"threadId":"session-1","turnId":"turn-1","tokenUsage":{"last":{"inputTokens":20,"cachedInputTokens":5,"outputTokens":3}}}}'
echo '{"method":"item/completed","params":{"threadId":"session-1","turnId":"turn-1","item":{"id":"2","type":"commandExecution","command":"curl http://localhost:8080","status":"declined"}}}'
echo '{"method":"item/completed","params":{"threadId":"session-1","turnId":"turn-1","item":{"id":"out","type":"agentMessage","text":"done"}}}'
echo '{"method":"turn/completed","params":{"threadId":"session-1","turn":{"id":"turn-1","status":"completed"}}}'
"#;

/// On macOS Dingo gives Codex a permission profile instead of the older sandbox setting, and
/// asks `codex exec` for it before the turn.
fn for_this_system(script: &str) -> String {
    if !cfg!(target_os = "macos") {
        return script.to_owned();
    }
    script
        .replace(
            "set -eu\n",
            "set -eu\ncase \"$*\" in *\"sandbox -P dingo-run /usr/bin/true\") exit 0 ;; esac\n",
        )
        .replace(
            r#"check "$msg" '"sandbox":"workspace-write"'"#,
            r#"check "$*" 'default_permissions="dingo-run"'; check "$*" ':workspace'
case "$msg" in *'"sandbox"'*) echo "replaces the profile" >&2; exit 2 ;; esac"#,
        )
        .replace(
            r#"check "$msg" '"sandbox":"read-only"'"#,
            r#"check "$*" ':read-only'"#,
        )
        .replace(
            r#""model":"test-model"}}"#,
            r#""model":"test-model","activePermissionProfile":{"id":"dingo-run"}}}"#,
        )
        .replace(
            r"*exec\ --json\ --sandbox\ read-only*",
            r"*read-only*exec\ --json*",
        )
}

fn run_mock(
    script: &str,
    resume: Option<&str>,
    read_only: bool,
    cancel: Arc<AtomicBool>,
    handler: impl Fn(ApprovalRequest) -> bool + Send + Sync + 'static,
) -> Result<Vec<AgentEvent>, AdapterError> {
    let root = std::env::temp_dir().join(format!("dingo-approval-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&root).unwrap();
    run_mock_in(root, script, resume, read_only, cancel, handler)
}

fn run_mock_in(
    root: std::path::PathBuf,
    script: &str,
    resume: Option<&str>,
    read_only: bool,
    cancel: Arc<AtomicBool>,
    handler: impl Fn(ApprovalRequest) -> bool + Send + Sync + 'static,
) -> Result<Vec<AgentEvent>, AdapterError> {
    let binary = root.join("mock-server");
    fs::write(&binary, for_this_system(script)).unwrap();
    // Dingo's own data directory exists before any run.
    fs::create_dir_all(root.join("data")).unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
    let adapter = ProgramAgent::with_binary(ProviderId::CODEX, &binary)
        .with_model("test-model")
        .with_timeouts(Some(Duration::from_secs(8)), Some(Duration::from_secs(1)));
    let _guard = enter_run_context(ToolRunContext {
        run_id: "run".into(),
        data_dir: root.join("data"),
        project_root: root.clone(),
        read_only,
        max_tool_calls: 10,
        cancel_flag: Some(cancel),
        permission_policy: Default::default(),
        approval_handler: Some(Arc::new(handler)),
        actor: dingo_core::actor::ActorContext::user(),
    });
    let mut events = Vec::new();
    let result = adapter.run_with_session(
        &AdapterRequest {
            working_dir: root.clone(),
            prompt: "test prompt".into(),
            role_instructions: Some("test rules".to_owned()),
        },
        resume,
        &mut |ev| events.push(ev),
    );
    fs::remove_dir_all(root).unwrap();
    result.map(|_| events)
}

/// app-server marks a project as trusted by itself when a turn may write, and then runs the
/// repository's MCP servers. The repository need not have any yet.
#[test]
fn a_writable_turn_does_not_let_codex_trust_an_unapproved_repo() {
    let root = std::env::temp_dir().join(format!("dingo-codex-trust-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    let real = fs::canonicalize(&root).unwrap();
    let level = format!(r#"{}={{trust_level="untrusted"}}"#, serde_json::json!(real));
    let script = SERVER.replace(
        "check \"$*\" \"app-server\"\n",
        &format!("check \"$*\" \"app-server\"\ncheck \"$*\" '{level}'\n"),
    );
    // The script expects its second question to be declined.
    let asked = std::sync::atomic::AtomicUsize::new(0);
    let answer = move |_| asked.fetch_add(1, Ordering::Relaxed) != 1;
    run_mock_in(root, &script, None, false, Arc::default(), answer).unwrap();
}

#[test]
fn writable_codex_turn_round_trips_each_decision_on_start_and_resume() {
    for resume in [None, Some("session-1")] {
        let approvals = Arc::new(Mutex::new(Vec::<ApprovalRequest>::new()));
        let seen = approvals.clone();
        let events = run_mock(SERVER, resume, false, Arc::default(), move |req| {
            let mut list = seen.lock().unwrap();
            list.push(req);
            if resume.is_none() && list.len() == 1 {
                // A human reply can arrive after the normal idle timeout.
                std::thread::sleep(Duration::from_millis(1250));
            }
            list.len() != 2
        })
        .unwrap();
        let list = approvals.lock().unwrap();
        assert_eq!(list.len(), 4);
        assert!(events.iter().any(|e| matches!(
            e,
            AgentEvent::Usage {
                input_tokens: 15,
                output_tokens: 3,
                cache_read_tokens: 5,
                ..
            }
        )));
        assert!(list.iter().all(|r| r.run_id == "run"));
        assert_ne!(list[0].request_id, list[1].request_id);
        // The shell Codex starts for each command is no news to the user.
        assert!(list[0].input_json.contains(r#""command":"docker ps""#));
        assert!(list[1].input_preview.contains("localhost:8080"));
        assert!(
            list[2].input_preview.contains("localhost") && list[2].input_preview.contains("8080")
        );
        assert!(
            matches!(events.first(), Some(AgentEvent::Started {session_id:Some(id), ..}) if id=="session-1")
        );
        assert!(events
            .iter()
            .any(|e| matches!(e, AgentEvent::ToolResult { is_error: true, .. })));
        assert!(events
            .iter()
            .any(|e| matches!(e, AgentEvent::TextDelta{text} if text=="done")));
        assert!(matches!(events.last(), Some(AgentEvent::Completed { .. })));
    }
}

#[test]
fn cancellation_while_awaiting_approval_ends_the_turn() {
    let cancel = Arc::new(AtomicBool::new(false));
    let result = run_mock(SERVER, None, false, cancel.clone(), move |_| {
        cancel.store(true, Ordering::Release);
        true
    });
    assert!(matches!(result, Err(AdapterError::Cancelled)));
}

#[test]
fn a_read_only_turn_gets_no_more_than_reading() {
    let script = SERVER
        .replace("check \"$*\" \"mcp_servers.dingo_session\"\n", "")
        .replace("workspace-write", "read-only")
        .replace(
            r#"'"id":"a"' '"decision":"accept"'"#,
            r#"'"id":"a"' '"decision":"decline"'"#,
        )
        .replace(
            r#"'"id":22' '"decision":"accept"'"#,
            r#"'"id":22' '"decision":"decline"'"#,
        )
        .replace(
            r#"'"id":24' '"permissions":{"network":{"enabled":true}}'"#,
            r#"'"id":24' '"permissions":{}'"#,
        )
        .replace("docker ps", "make deploy");
    run_mock(&script, None, true, Arc::default(), |_| {
        panic!("unexpected approval")
    })
    .unwrap();
}

#[test]
fn unexpected_eof_is_not_a_successful_turn() {
    let err = run_mock(
        "#!/bin/sh\nread -r msg\n",
        None,
        false,
        Arc::default(),
        |_| false,
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("in the middle of its turn"),
        "{err}"
    );
}

/// An older Codex skips a profile it does not know, and its commands could reach the database.
#[cfg(target_os = "macos")]
#[test]
fn a_codex_that_does_not_use_the_profile_does_not_start() {
    let without = SERVER.replace(
        "test-model\"}}",
        "test-model\",\"activePermissionProfile\":null}}",
    );
    let err = run_mock(&without, None, false, Arc::default(), |_| true).unwrap_err();
    assert!(err.to_string().contains("Update it"), "{err}");
}

/// Codex shows its own subagents, tools and plan in its CLI, so the chat has them too.
#[test]
fn what_codex_does_beside_commands_is_in_the_chat() {
    const END: &str = r#"echo '{"method":"turn/completed","params""#;
    let line = |method: &str, thread: &str, rest: &str| {
        format!(
            r#"echo '{{"method":"{method}","params":{{"threadId":"{thread}","turnId":"turn-1",{rest}}}}}'"#
        )
    };
    let item = |method: &str, item: &str| line(method, "session-1", &format!(r#""item":{item}"#));
    let tool = r#"{"id":"m","type":"mcpToolCall","server":"docs","tool":"find","arguments":{"q":"a"},"result":{"content":[{"type":"text","text":"found"}]}}"#;
    let agent = |method: &str, thread: &str, kind: &str| {
        let life = format!(
            r#"{{"id":"{thread}-{kind}","type":"subAgentActivity","kind":"{kind}","agentThreadId":"{thread}","agentPath":"/root/{thread}","model":null}}"#
        );
        item(method, &life)
    };
    let says = |thread: &str, text: &str| {
        let message = format!(r#""item":{{"id":"x","type":"agentMessage","text":"{text}"}}"#);
        line("item/completed", thread, &message)
    };
    let retry = r#""willRetry":true,"error":{"message":"Reconnecting"}"#;
    let steps = [
        line(
            "turn/plan/updated",
            "session-1",
            r#""plan":[{"step":"Look","status":"inProgress"}]"#,
        ),
        line("error", "session-1", retry),
        line("error", "session-1", retry),
        line("error", "session-1", retry),
        item("item/completed", r#"{"id":"c","type":"contextCompaction"}"#),
        item("item/started", tool),
        agent("item/started", "ping", "started"),
        agent("item/completed", "ping", "started"),
        agent("item/completed", "pong", "started"),
        agent("item/completed", "slow", "started"),
        item("item/completed", tool),
        says("pong", "PONG"),
        agent("item/completed", "pong", "completed"),
        says("ping", "PING"),
        agent("item/completed", "ping", "completed"),
    ];
    let script = SERVER.replace(END, &format!("{}\n{END}", steps.join("\n")));
    let asked = std::sync::atomic::AtomicUsize::new(0);
    let answer = move |_| asked.fetch_add(1, Ordering::Relaxed) != 1;
    let events = run_mock(&script, None, false, Arc::default(), answer).unwrap();
    let seen: Vec<String> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ToolCall { name, .. } => Some(format!("{name} starts")),
            AgentEvent::ToolResult { name, output, .. } => Some(format!("{name}: {output}")),
            AgentEvent::TextDelta { text } | AgentEvent::Notice { text, .. } => Some(text.clone()),
            _ => None,
        })
        .skip_while(|step| step != "done")
        .collect();
    assert_eq!(
        seen,
        [
            "done",
            "todo_write starts",
            "todo_write: ",
            "Codex cannot reach its service. It keeps trying, and goes on by itself.",
            "The conversation became long, so Codex shortened what it remembers of it.",
            "mcp__docs__find starts",
            "spawn_agent starts",
            "spawn_agent starts",
            "spawn_agent starts",
            "mcp__docs__find: found",
            "spawn_agent: PING",
            "spawn_agent: PONG",
            "spawn_agent: Still at work when this answer ended.",
        ]
    );
}
