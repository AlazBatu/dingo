use super::*;
use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

/// Only what goes to the daemon has the text of the user in it.
fn typed(text: &dingo_core::private_chat::UserText) -> String {
    serde_json::from_value(serde_json::json!(text)).unwrap()
}

#[test]
fn parse_input_routes_commands_and_follow_ups() {
    let root = Path::new("/tmp/repo");
    assert_eq!(
        parse_input_action("   ", Some("r1"), root, ProviderId::OPENCODE),
        InputAction::Ignore
    );
    assert_eq!(
        parse_input_action("/diff", Some("r1"), root, ProviderId::OPENCODE),
        InputAction::ToggleDiff
    );
    assert_eq!(
        parse_input_action("/merge", Some("r1"), root, ProviderId::OPENCODE),
        InputAction::ConfirmMerge { squash: false }
    );
    assert_eq!(
        parse_input_action("/merge squash", Some("r1"), root, ProviderId::OPENCODE),
        InputAction::ConfirmMerge { squash: true }
    );
    assert_eq!(
        parse_input_action(
            "/merge-queue squash",
            Some("r1"),
            root,
            ProviderId::OPENCODE
        ),
        InputAction::MergeQueue { squash: true }
    );
    assert_eq!(
        parse_input_action("/rewind", Some("r1"), root, ProviderId::OPENCODE),
        InputAction::RewindList {
            run_id: "r1".to_owned(),
        }
    );
    assert_eq!(
        parse_input_action("/rewind list", Some("r1"), root, ProviderId::OPENCODE),
        InputAction::RewindList {
            run_id: "r1".to_owned(),
        }
    );
    assert!(matches!(
        parse_input_action("/rewind", None, root, ProviderId::OPENCODE),
        InputAction::Notice(_)
    ));
    assert_eq!(
        parse_input_action("/rewind 2", Some("r1"), root, ProviderId::OPENCODE),
        InputAction::Rewind {
            run_id: "r1".to_owned(),
            steps: 2,
        }
    );
    assert!(
        parse_input_action(
            "/model hunter claude claude-opus-5-5",
            Some("r1"),
            root,
            ProviderId::OPENCODE
        ) == InputAction::SetRoleModel {
            role: "hunter".to_owned(),
            provider: Some(ProviderId::CLAUDE),
            model: Some("claude-opus-5-5".to_owned()),
        }
    );
    for (alias, expected) in [
        ("Hunter", "hunter"),
        ("Scout", "scout"),
        ("Watchdog", "watchdog"),
        ("Alpha", "alpha"),
    ] {
        assert_eq!(
            parse_input_action(
                &format!("/model {alias} claude claude-opus-5-5"),
                Some("r1"),
                root,
                ProviderId::OPENCODE
            ),
            InputAction::SetRoleModel {
                role: expected.to_owned(),
                provider: Some(ProviderId::CLAUDE),
                model: Some("claude-opus-5-5".to_owned()),
            },
            "{alias} must resolve to {expected}"
        );
    }
    assert_eq!(
        parse_input_action(
            "/compare claude,opencode fix bug",
            Some("r1"),
            root,
            ProviderId::OPENCODE
        ),
        InputAction::Compare {
            providers: vec![ProviderId::CLAUDE, ProviderId::OPENCODE],
            prompt: "fix bug".to_owned(),
        }
    );
    assert_eq!(
        parse_input_action("/quit", Some("r1"), root, ProviderId::OPENCODE),
        InputAction::Quit
    );
    assert_eq!(
        parse_input_action("/alpha claude", Some("r1"), root, ProviderId::OPENCODE),
        InputAction::SetProvider(ProviderId::CLAUDE)
    );
    assert_eq!(
        parse_input_action("/provider claude", Some("r1"), root, ProviderId::OPENCODE),
        InputAction::SetProvider(ProviderId::CLAUDE)
    );
    assert_eq!(
        parse_input_action("/new add tests", Some("r1"), root, ProviderId::OPENCODE),
        InputAction::Start {
            project_root: root.to_path_buf(),
            prompt: "add tests".to_owned(),
            provider: ProviderId::OPENCODE,
            parent_run_id: None,
            role_name: "alpha".to_owned(),
            no_review: true,
        }
    );
    assert_eq!(
        parse_input_action(
            "/spawn build helper",
            Some("r1"),
            root,
            ProviderId::OPENCODE
        ),
        InputAction::Spawn {
            parent_run_id: Some("r1".to_owned()),
            project_root: root.to_path_buf(),
            prompt: "build helper".to_owned(),
            provider: ProviderId::OPENCODE,
            role_name: "hunter".to_owned(),
        }
    );
    assert_eq!(
        parse_input_action(
            "/spawn --role designer refine button",
            Some("r1"),
            root,
            ProviderId::CLAUDE
        ),
        InputAction::Spawn {
            parent_run_id: Some("r1".to_owned()),
            project_root: root.to_path_buf(),
            prompt: "refine button".to_owned(),
            provider: ProviderId::CLAUDE,
            role_name: "designer".to_owned(),
        }
    );
    assert_eq!(
        parse_input_action(
            "/spawn --role Hunter build helper",
            Some("r1"),
            root,
            ProviderId::OPENCODE
        ),
        InputAction::Spawn {
            parent_run_id: Some("r1".to_owned()),
            project_root: root.to_path_buf(),
            prompt: "build helper".to_owned(),
            provider: ProviderId::OPENCODE,
            role_name: "hunter".to_owned(),
        }
    );
    assert_eq!(
        parse_input_action(
            "/spawn --role=Scout plan helper",
            Some("r1"),
            root,
            ProviderId::OPENCODE
        ),
        InputAction::Spawn {
            parent_run_id: Some("r1".to_owned()),
            project_root: root.to_path_buf(),
            prompt: "plan helper".to_owned(),
            provider: ProviderId::OPENCODE,
            role_name: "scout".to_owned(),
        }
    );
    assert_eq!(
        parse_input_action("/roles", Some("r1"), root, ProviderId::OPENCODE),
        InputAction::ListRoles
    );
    assert_eq!(
        parse_input_action("/fork", Some("r1"), root, ProviderId::OPENCODE),
        InputAction::Fork {
            run_id: "r1".to_owned(),
        }
    );
    assert_eq!(
        parse_input_action("/search auth bug", Some("r1"), root, ProviderId::OPENCODE),
        InputAction::Search {
            query: "auth bug".to_owned(),
        }
    );
    assert_eq!(
        parse_input_action("/compact", Some("r1"), root, ProviderId::OPENCODE),
        InputAction::Compact {
            run_id: "r1".to_owned(),
        }
    );
    assert_eq!(
        parse_input_action("/skills", Some("r1"), root, ProviderId::OPENCODE),
        InputAction::OpenPage(PageKind::Skills)
    );
    assert_eq!(
        parse_input_action("/skill debugging", Some("r1"), root, ProviderId::OPENCODE),
        InputAction::ShowSkill {
            name: "debugging".to_owned(),
        }
    );
    assert_eq!(
        parse_input_action("add edge case", Some("r1"), root, ProviderId::OPENCODE),
        InputAction::Follow {
            run_id: "r1".to_owned(),
            prompt: "add edge case".to_owned(),
        }
    );
    assert_eq!(
        parse_input_action("first task", None, root, ProviderId::CLAUDE),
        InputAction::Start {
            project_root: root.to_path_buf(),
            prompt: "first task".to_owned(),
            provider: ProviderId::CLAUDE,
            parent_run_id: None,
            role_name: "alpha".to_owned(),
            no_review: true,
        }
    );
}

#[test]
fn consecutive_system_notices_stay_on_separate_lines() {
    let mut entries = Vec::new();
    for text in ["one", "two"] {
        let text = text.to_owned();
        push_agent_event(&mut entries, "system", &AgentEvent::TextDelta { text });
    }
    assert_eq!(
        entries,
        [ChatEntry::AgentText {
            role: "system".to_owned(),
            text: "one\ntwo".to_owned(),
        }]
    );
}

#[test]
fn consecutive_text_deltas_merge_into_single_flowing_entry() {
    let mut entries = Vec::new();
    push_agent_event(
        &mut entries,
        "hunter",
        &AgentEvent::TextDelta {
            text: "Hello ".to_owned(),
        },
    );
    push_agent_event(
        &mut entries,
        "hunter",
        &AgentEvent::TextDelta {
            text: "world!\nSecond line.".to_owned(),
        },
    );
    push_agent_event(
        &mut entries,
        "hunter",
        &AgentEvent::Completed {
            summary: Some("Hello world!\nSecond line.".to_owned()),
        },
    );

    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0],
        ChatEntry::AgentText {
            role: "hunter".to_owned(),
            text: "Hello world!\nSecond line.".to_owned(),
        }
    );
}

#[test]
fn parses_plan_and_cancel_commands() {
    let root = Path::new("/tmp/repo");
    assert_eq!(
        parse_input_action("/plan design auth", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::Start {
            project_root: root.to_path_buf(),
            prompt: "design auth".to_owned(),
            provider: ProviderId::CLAUDE,
            parent_run_id: None,
            role_name: "scout".to_owned(),
            no_review: true,
        }
    );
    assert_eq!(
        parse_input_action("/cancel", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::Cancel {
            run_id: "r1".to_owned(),
        }
    );
    assert!(matches!(
        parse_input_action("/cancel", None, root, ProviderId::CLAUDE),
        InputAction::Notice(_)
    ));
    assert_eq!(
        parse_input_action("/mcp", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::ListMcp
    );
    assert_eq!(
        parse_input_action("/mode ask", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::SetPermissionMode(PermissionMode::Ask)
    );
    assert_eq!(
        parse_input_action("/mode read-only", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::SetPermissionMode(PermissionMode::ReadOnly)
    );
    assert_eq!(
        parse_input_action("/rename Valkyrie", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::Rename {
            run_id: "r1".to_owned(),
            name: "Valkyrie".to_owned(),
        }
    );
    assert_eq!(
        parse_input_action("/map", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::ShowAgents
    );
    assert_eq!(
        parse_input_action("/workflows", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::OpenPage(PageKind::Workflows)
    );
    assert_eq!(
        parse_input_action(
            "/workflow egm build auth",
            Some("r1"),
            root,
            ProviderId::CLAUDE
        ),
        InputAction::RunWorkflow {
            workflow_name: Some("egm".to_owned()),
            task: "build auth".to_owned(),
        }
    );
    assert_eq!(
        parse_input_action("/workflow build auth", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::RunWorkflow {
            workflow_name: None,
            task: "build auth".to_owned(),
        }
    );
}

#[test]
fn parses_mcp_management_commands_usage_and_suggestions() {
    let root = Path::new("/tmp/repo");
    assert_eq!(
        parse_input_action("/mcp", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::ListMcp
    );
    assert_eq!(
        parse_input_action("/mcp list", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::ListMcp
    );
    assert_eq!(
        parse_input_action("/mcp enable docs", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::McpEnable {
            name: "docs".to_owned()
        }
    );
    assert_eq!(
        parse_input_action("/mcp disable docs", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::McpDisable {
            name: "docs".to_owned()
        }
    );
    assert_eq!(
        parse_input_action("/mcp test docs", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::McpTest {
            name: "docs".to_owned()
        }
    );
    assert_eq!(
        parse_input_action("/mcp remove docs", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::McpRemove {
            name: "docs".to_owned()
        }
    );
    assert_eq!(
        parse_input_action(
            "/mcp add docs npx -y @modelcontextprotocol/server-filesystem /tmp",
            Some("r1"),
            root,
            ProviderId::CLAUDE
        ),
        InputAction::McpAdd {
            name: "docs".to_owned(),
            command: "npx".to_owned(),
            args: vec![
                "-y".to_owned(),
                "@modelcontextprotocol/server-filesystem".to_owned(),
                "/tmp".to_owned(),
            ],
        }
    );

    for bad in [
        "/mcp enable",
        "/mcp disable a b",
        "/mcp test",
        "/mcp remove",
        "/mcp add docs",
        "/mcp unknown",
    ] {
        match parse_input_action(bad, Some("r1"), root, ProviderId::CLAUDE) {
            InputAction::Notice(msg) => {
                assert!(msg.starts_with("MCP:"), "{bad}: {msg}");
                assert!(msg.contains("usage"), "{bad}: {msg}");
            }
            other => panic!("{bad}: expected Notice, got {other:?}"),
        }
    }

    let subs = compute_slash_suggestions("/mcp ");
    for label in ["enable", "disable", "test", "add", "remove"] {
        assert!(
            subs.iter().any(|s| s.label == label),
            "missing /mcp {label}: {subs:?}"
        );
    }
    let filtered = compute_slash_suggestions("/mcp e");
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].insert_text, "/mcp enable ");
    assert!(compute_slash_suggestions("/mcp enable ").is_empty());
}

#[test]
fn mcp_tui_commands_manage_project_config_and_report_errors() {
    let dir = unique_temp_dir("mcp-tui");
    let data_dir = unique_temp_dir("mcp-tui-data");
    let mut state =
        AttachState::new(dir.clone(), ProviderId::CLAUDE).with_data_dir(data_dir.clone());
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");
    let run = |state: &mut AttachState, writer: &mut LocalStream, line: &str| -> Option<String> {
        let action = parse_input_action(line, None, &dir, ProviderId::CLAUDE);
        execute_input_action(action, state, writer);
        state.banner.clone()
    };

    let banner = run(&mut state, &mut writer, "/mcp add docs npx -y pkg").expect("banner");
    assert!(banner.starts_with("MCP:"), "{banner}");
    let saved = dingo_core::mcp::list_project_servers(&dir).expect("project servers");
    let docs = saved.get("docs").expect("docs saved");
    assert_eq!(docs.command, "npx");
    assert_eq!(docs.args, vec!["-y".to_owned(), "pkg".to_owned()]);
    assert!(!docs.disabled);

    // /mcp lists configured servers with transport/command/disabled state.
    state.draft_entries.clear();
    let banner = run(&mut state, &mut writer, "/mcp").expect("list banner");
    assert!(banner.starts_with("MCP ("), "{banner}");
    assert!(banner.contains("docs"), "{banner}");
    let listed = state
        .draft_entries
        .iter()
        .filter_map(|entry| match entry {
            ChatEntry::Status { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        listed.contains("mcp docs: [stdio] enabled npx -y pkg"),
        "{listed}"
    );

    // Disable, list again and ensure the disabled state is visible.
    let banner = run(&mut state, &mut writer, "/mcp disable docs").expect("disable banner");
    assert!(
        banner.starts_with("MCP:") && banner.contains("disabled"),
        "{banner}"
    );
    assert!(dingo_core::mcp::list_project_servers(&dir)
        .expect("project servers")
        .get("docs")
        .is_some_and(|cfg| cfg.disabled));
    state.draft_entries.clear();
    run(&mut state, &mut writer, "/mcp");
    let listed = state
        .draft_entries
        .iter()
        .filter_map(|entry| match entry {
            ChatEntry::Status { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(listed.contains("[stdio] disabled npx -y pkg"), "{listed}");

    // Enable restores the server.
    let banner = run(&mut state, &mut writer, "/mcp enable docs").expect("enable banner");
    assert!(
        banner.starts_with("MCP:") && banner.contains("enabled"),
        "{banner}"
    );
    assert!(!dingo_core::mcp::list_project_servers(&dir)
        .expect("project servers")
        .get("docs")
        .is_some_and(|cfg| cfg.disabled));

    // Test success against a tiny stdio MCP server.
    let script = r#"
import json, sys
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    if method == "initialize":
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": "2024-11-05", "capabilities": {}}}), flush=True)
    elif method == "tools/list":
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"tools": [
            {"name": "search_docs", "description": "Search docs", "inputSchema": {"type": "object"}},
            {"name": "health", "inputSchema": {"type": "object"}}
        ]}}), flush=True)
"#;
    let cfg = dingo_core::mcp::McpServerConfig {
        command: "python3".to_owned(),
        args: vec!["-u".to_owned(), "-c".to_owned(), script.to_owned()],
        ..Default::default()
    };
    dingo_core::mcp::write_project_server(&dir, "mock", &cfg).expect("write mock server");
    state.draft_entries.clear();
    let banner = run(&mut state, &mut writer, "/mcp test mock").expect("untrusted banner");
    assert!(banner.contains("is not trusted"), "{banner}");

    let mock =
        dingo_core::mcp::list_project_servers(&dir).expect("project servers")["mock"].clone();
    dingo_core::mcp::trust_repo_server(&data_dir, &dir, "mock", &mock, None).expect("trust mock");
    state.draft_entries.clear();
    let banner = run(&mut state, &mut writer, "/mcp test mock").expect("test banner");
    assert!(banner.contains("mock"), "{banner}");
    assert!(banner.contains("2 tools"), "{banner}");
    let entries = state
        .draft_entries
        .iter()
        .filter_map(|entry| match entry {
            ChatEntry::Status { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        entries.contains("search_docs") && entries.contains("health"),
        "{entries}"
    );

    // Test failure reports a clear MCP: error banner and error chat entry.
    state.draft_entries.clear();
    let banner = run(&mut state, &mut writer, "/mcp test missing").expect("error banner");
    assert!(banner.starts_with("MCP:"), "{banner}");
    assert!(banner.contains("missing"), "{banner}");
    assert!(
        state.draft_entries.iter().any(|entry| matches!(
            entry,
            ChatEntry::Status {
                tag: StatusTag::Error,
                text
            } if text.starts_with("MCP:")
        )),
        "error chat entry: {:?}",
        state.draft_entries
    );

    // Remove drops the server; repeating reports a clear error instead of panicking.
    let banner = run(&mut state, &mut writer, "/mcp remove mock").expect("remove banner");
    assert!(
        banner.starts_with("MCP:") && banner.contains("removed"),
        "{banner}"
    );
    assert!(!dingo_core::mcp::list_project_servers(&dir)
        .expect("project servers")
        .contains_key("mock"));
    let banner = run(&mut state, &mut writer, "/mcp remove mock").expect("remove error banner");
    assert!(
        banner.starts_with("MCP:") && banner.contains("failed"),
        "{banner}"
    );
    let banner = run(&mut state, &mut writer, "/mcp disable ghost").expect("disable error banner");
    assert!(
        banner.starts_with("MCP:") && banner.contains("failed"),
        "{banner}"
    );

    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&data_dir);
}

#[test]
fn expand_at_file_references_attaches_safe_files_and_ignores_escapes_and_emails() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let parent = std::env::temp_dir().join(format!("dingo-at-wrap-{}-{nanos}", std::process::id()));
    let dir = parent.join("repo");
    fs::create_dir_all(dir.join("src")).expect("create src dir");
    fs::write(dir.join("src/lib.rs"), "pub fn ping() {}\n").expect("write lib.rs");
    fs::write(parent.join("secret.txt"), "SECRET_OUTSIDE").expect("write outside file");

    let (expanded, attached) = expand_at_file_references(
        &dir,
        "inspect @src/lib.rs, notify dev@example.com, skip @../secret.txt",
    );
    assert_eq!(attached, vec!["src/lib.rs".to_owned()]);
    assert!(expanded.contains("<referenced_file path=\"src/lib.rs\">"));
    assert!(expanded.contains("pub fn ping() {}"));
    assert!(!expanded.contains("SECRET_OUTSIDE"));

    let _ = fs::remove_dir_all(&parent);
}

#[test]
fn parses_goal_todos_and_help_slash_commands() {
    let root = Path::new("/tmp");
    assert_eq!(
        parse_input_action("/help", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::ShowHelp
    );
    assert_eq!(
        parse_input_action("/todos", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::ShowAgents
    );
    assert!(matches!(
        parse_input_action("/goal", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::Notice(msg) if msg.contains("usage: /goal")
    ));
    assert_eq!(
        parse_input_action(
            "/goal --max-iter 5 --verify \"cargo test\" finish auth",
            Some("r1"),
            root,
            ProviderId::CLAUDE
        ),
        InputAction::RunGoal {
            goal: "finish auth".to_owned(),
            verify_command: Some("cargo test".to_owned()),
            allow_no_verify: false,
            max_iterations: Some(5),
        }
    );
    assert_eq!(
        parse_input_action(
            "/goal --verify=\"pytest -q\" --max-iter=3 ship api",
            None,
            root,
            ProviderId::CLAUDE
        ),
        InputAction::RunGoal {
            goal: "ship api".to_owned(),
            verify_command: Some("pytest -q".to_owned()),
            allow_no_verify: false,
            max_iterations: Some(3),
        }
    );
    assert_eq!(
        parse_input_action(
            "/goal --allow-no-verify --max-iter 4 tidy docs",
            Some("r1"),
            root,
            ProviderId::CLAUDE
        ),
        InputAction::RunGoal {
            goal: "tidy docs".to_owned(),
            verify_command: None,
            allow_no_verify: true,
            max_iterations: Some(4),
        }
    );
}

#[test]
fn goal_iteration_and_completion_reflect_in_parent_chat_buffer() {
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), ProviderId::CLAUDE);
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");
    state.apply_server_message(
        ServerMessage::GoalIteration {
            parent_run_id: Some("parent-1".to_owned()),
            goal: "Finish backlog".to_owned(),
            iteration: 1,
            max_iterations: 4,
            run_id: "child-1".to_owned(),
            callsign: "Echo".to_owned(),
            status: RunStatus::Completed,
            verify_passed: true,
            remaining_todos: 1,
            made_progress: true,
            summary: Some("Completed first slice".to_owned()),
            verify_error: None,
        },
        &mut writer,
    );
    state.apply_server_message(
        ServerMessage::GoalCompleted {
            parent_run_id: Some("parent-1".to_owned()),
            goal: "Finish backlog".to_owned(),
            succeeded: true,
            stop_reason: "verified with concrete progress".to_owned(),
            iterations: 1,
        },
        &mut writer,
    );

    let entries = state
        .buffers
        .get("parent-1")
        .expect("parent chat buffer populated");
    assert_eq!(entries.len(), 2);
    assert!(matches!(
        &entries[0],
        ChatEntry::AgentText { role, text }
            if role == "goal" && text.contains("Echo") && text.contains("Completed first slice")
    ));
    assert!(matches!(
        &entries[1],
        ChatEntry::Status { tag: StatusTag::Info, text }
            if text.contains("[goal DONE in 1 iter(s)]")
    ));
}

#[test]
fn consecutive_persisted_goal_summaries_are_not_deduplicated() {
    let mut entries = Vec::new();
    push_agent_event(
        &mut entries,
        "goal",
        &AgentEvent::Completed {
            summary: Some("[goal iter 1/3] Echo: slice 1".to_owned()),
        },
    );
    push_agent_event(
        &mut entries,
        "goal",
        &AgentEvent::Completed {
            summary: Some("[goal iter 2/3] Griffin: slice 2".to_owned()),
        },
    );
    assert_eq!(entries.len(), 2);
}

#[test]
fn parses_memory_handoff_and_docs_slash_commands() {
    let root = Path::new("/tmp");
    assert_eq!(
        parse_input_action("/memory", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::OpenPage(PageKind::Memory)
    );
    assert_eq!(
        parse_input_action("/memory oauth pkce", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::ListMemory {
            query: Some("oauth pkce".to_owned())
        }
    );
    assert_eq!(
        parse_input_action(
            "/remember Never bypass permissions",
            Some("r1"),
            root,
            ProviderId::CLAUDE
        ),
        InputAction::Remember {
            note: "Never bypass permissions".to_owned()
        }
    );
    assert_eq!(
        parse_input_action("/handoff", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::Handoff
    );
    assert_eq!(
        parse_input_action("/docs check", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::DocsCheck
    );
    assert_eq!(
        parse_input_action("/docs resolve", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::DocsResolve
    );
}

#[test]
fn parses_short_model_and_gemini_alias() {
    let root = Path::new("/tmp");
    assert_eq!(
        parse_input_action(
            "/model antigravity gemini-3.8-flash-tiered",
            Some("r1"),
            root,
            ProviderId::CLAUDE
        ),
        InputAction::SetRoleModel {
            role: "alpha".to_owned(),
            provider: Some(ProviderId::ANTIGRAVITY),
            model: Some("gemini-3.8-flash-tiered".to_owned()),
        }
    );
    assert_eq!(
        parse_input_action("/model gemini", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::SetRoleModel {
            role: "alpha".to_owned(),
            provider: Some(ProviderId::ANTIGRAVITY),
            model: None,
        }
    );
    assert_eq!(
        parse_input_action(
            "/model hunter gemini gemini-3-pro-high",
            Some("r1"),
            root,
            ProviderId::CLAUDE
        ),
        InputAction::SetRoleModel {
            role: "hunter".to_owned(),
            provider: Some(ProviderId::ANTIGRAVITY),
            model: Some("gemini-3-pro-high".to_owned()),
        }
    );
}

#[test]
fn new_session_draft_waits_and_shows_target_model() {
    let root = Path::new("/tmp/repo");
    assert_eq!(
        parse_input_action("/new", Some("r1"), root, ProviderId::OPENCODE),
        InputAction::NewDraft
    );

    let mut state = AttachState::new(root.to_path_buf(), ProviderId::OPENCODE);
    state.input_buf.set_text("leftover");
    state.open_new_session_draft();
    assert!(state.new_session_draft);
    assert!(state.input_buf.is_empty());
    assert_eq!(state.screen, Screen::Chat);
    assert_eq!(state.new_session_target_label(), "opencode");

    state.role_models.insert(
        "alpha".to_owned(),
        (Some(ProviderId::AGY), Some("gemini-4-neon-high".to_owned())),
    );
    assert_eq!(state.new_session_target_label(), "agy/gemini-4-neon-high");

    // In a draft the first plain message starts a session, not a follow-up.
    assert!(matches!(
        parse_input_action("hello", None, root, ProviderId::AGY),
        InputAction::Start { .. }
    ));
}

#[test]
fn bare_model_and_provider_open_backend_list_and_enter_accepts() {
    let model = compute_slash_suggestions("/model");
    assert!(model.iter().any(|s| s.insert_text == "/model agy "));
    let alpha = compute_slash_suggestions("/alpha");
    assert!(alpha.iter().any(|s| s.insert_text == "/alpha agy"));

    // Enter on a backend fills the input and keeps editing (trailing space).
    let idx = model
        .iter()
        .position(|s| s.insert_text == "/model agy ")
        .unwrap();
    let accepted = accept_slash_suggestion("/model", &model, idx).unwrap();
    assert_eq!(accepted, "/model agy ");

    // Enter on a model fills a complete command that the caller submits.
    let models = compute_slash_suggestions(&accepted);
    let neon = models
        .iter()
        .position(|s| s.label == "gemini-4-neon-high")
        .unwrap();
    let full = accept_slash_suggestion(&accepted, &models, neon).unwrap();
    assert_eq!(full, "/model agy gemini-4-neon-high");
    assert!(!full.ends_with(' '));

    // No list, or a suggestion equal to the input: Enter submits as before.
    assert!(accept_slash_suggestion("hello", &[], 0).is_none());
    let exact = vec![SlashSuggestion {
        label: "x".to_owned(),
        insert_text: "/new ".to_owned(),
        description: String::new(),
    }];
    assert!(accept_slash_suggestion("/new", &exact, 0).is_none());
}

#[test]
fn computes_live_slash_and_model_autocomplete_suggestions() {
    let root_cmds = compute_slash_suggestions("/");
    assert_eq!(root_cmds.len(), 8);
    assert_eq!(root_cmds[0].label, "/new");

    assert!(root_cmds[0].description.contains("session"));
    for query in ["/model ", "/model al"] {
        let suggestions = compute_slash_suggestions(query);
        assert!(suggestions.iter().any(|s| s.insert_text == "/model Alpha "));
    }

    let model_match = compute_slash_suggestions("/mo");
    assert_eq!(model_match.len(), 1);
    assert_eq!(model_match[0].insert_text, "/model ");

    let gemini_models = compute_slash_suggestions("/model antigravity ");
    assert!(gemini_models
        .iter()
        .any(|s| s.label == "gemini-3.8-flash-tiered"
            && s.insert_text == "/model antigravity gemini-3.8-flash-tiered"));

    let role_models = compute_slash_suggestions("/model hunter gemini ");
    assert!(role_models
        .iter()
        .any(|s| s.insert_text == "/model hunter gemini gemini-3-pro-high"));

    let alpha_match = compute_slash_suggestions("/alpha refu");
    assert_eq!(alpha_match.len(), 1);
    assert_eq!(alpha_match[0].insert_text, "/alpha refuseless");

    assert!(compute_slash_suggestions("plain prompt").is_empty());
    assert!(compute_slash_suggestions("/new build auth").is_empty());

    let root = Path::new("/tmp");
    assert_eq!(
        parse_input_action("/quota", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::ShowQuota { refresh: false }
    );
    assert_eq!(
        parse_input_action("/quota refresh", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::ShowQuota { refresh: true }
    );

    let snap = QuotaSnapshot {
        fetched_at_ms: 1,
        providers: vec![dingo_core::quota::ProviderQuotaStatus {
            provider: "antigravity".to_owned(),
            windows: Vec::new(),
            models: vec![dingo_core::quota::ModelQuotaInfo {
                id: "gemini-4.0-neon-tiered".to_owned(),
                display_name: Some("Gemini 4 Neon".to_owned()),
                remaining_pct: Some(88),
                reset_at: None,
            }],
            summary: None,
            local_5h: Default::default(),
            local_7d: Default::default(),
            error: None,
        }],
    };
    let live_models = compute_slash_suggestions_with_quota("/model gemini ", Some(&snap));
    assert_eq!(live_models.len(), 1);
    assert_eq!(live_models[0].label, "gemini-4.0-neon-tiered");
    assert!(live_models[0].description.contains("88% left"));
}

#[test]
fn parses_all_projects_toggle_and_filters_by_project_root() {
    let root = Path::new("/tmp/project-a");
    assert_eq!(
        parse_input_action("/all", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::ToggleAllProjects
    );
    assert!(runs_match_project(
        Path::new("/tmp/project-a"),
        Path::new("/tmp/project-a")
    ));
    assert!(!runs_match_project(
        Path::new("/tmp/project-b"),
        Path::new("/tmp/project-a")
    ));
}

#[test]
fn parses_delete_command_and_suggests_autocomplete() {
    let root = Path::new("/tmp/project-a");
    assert_eq!(
        parse_input_action("/delete", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::ConfirmDelete
    );
    let suggestions = compute_slash_suggestions_with_quota("/del", None);
    assert!(suggestions.iter().any(|s| s.label == "/delete"));
}

#[test]
fn short_id_is_utf8_boundary_safe() {
    assert_eq!(short_id("abcdefghij"), "abcdefgh");
    assert_eq!(short_id("abc"), "abc");

    let turkish = "çğışüöÇĞİ";
    let shortened = short_id(turkish);
    assert_eq!(shortened, "çğışüöÇĞ");
    assert_eq!(shortened.chars().count(), 8);

    let family = "👨‍👩‍👧‍👦abcdef";
    let shortened = short_id(family);
    assert_eq!(shortened.chars().count(), 8);

    assert_eq!(short_id("🦀"), "🦀");
}

#[test]
fn truncate_measures_display_width_for_wide_and_multibyte_text() {
    use unicode_width::UnicodeWidthStr;

    assert_eq!(truncate("hello world", 40), "hello world");

    let ascii = truncate("abcdefghijklmnop", 8);
    assert!(ascii.ends_with('…'), "{ascii}");
    assert!(UnicodeWidthStr::width(ascii.as_str()) <= 8, "{ascii}");

    let cjk = truncate("你好世界你好世界", 10);
    assert!(cjk.ends_with('…'), "{cjk}");
    assert!(UnicodeWidthStr::width(cjk.as_str()) <= 10, "{cjk}");

    let turkish = truncate("İstanbulİstanbul", 9);
    assert!(turkish.ends_with('…'), "{turkish}");
    assert!(UnicodeWidthStr::width(turkish.as_str()) <= 9, "{turkish}");

    let narrow = truncate("你好世界", 1);
    assert!(UnicodeWidthStr::width(narrow.as_str()) <= 1, "{narrow}");
}

#[test]
fn chat_buffers_are_capped_and_oldest_entries_dropped() {
    let mut entries: Vec<ChatEntry> = (0..(MAX_CHAT_ENTRIES_PER_RUN + 50))
        .map(|i| ChatEntry::Status {
            tag: StatusTag::Info,
            text: format!("line {i}"),
        })
        .collect();
    enforce_chat_cap(&mut entries);

    assert_eq!(entries.len(), MAX_CHAT_ENTRIES_PER_RUN);
    assert!(matches!(
        &entries[0],
        ChatEntry::Status { text, .. } if text == "line 50"
    ));
    assert!(matches!(
        entries.last(),
        Some(ChatEntry::Status { text, .. })
            if text == &format!("line {}", MAX_CHAT_ENTRIES_PER_RUN + 49)
    ));
}

#[test]
fn lru_eviction_keeps_most_recent_run_buffers() {
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), ProviderId::CLAUDE);
    let total = MAX_CACHED_RUN_BUFFERS + 2;
    for i in 0..total {
        let id = format!("run-{i}");
        state.buffers.insert(
            id.clone(),
            vec![ChatEntry::Status {
                tag: StatusTag::Info,
                text: id.clone(),
            }],
        );
        state.loaded_runs.insert(id.clone());
        state.touch_buffer(&id);
    }

    state.enforce_buffers();

    assert_eq!(state.buffers.len(), MAX_CACHED_RUN_BUFFERS);
    assert!(!state.buffers.contains_key("run-0"));
    assert!(!state.buffers.contains_key("run-1"));
    assert!(state.buffers.contains_key(&format!("run-{}", total - 1)));
    assert!(!state.loaded_runs.contains("run-0"));
}

#[test]
fn apply_server_message_enforces_entry_cap() {
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), ProviderId::CLAUDE);
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");
    let oversized: Vec<ChatEntry> = (0..(MAX_CHAT_ENTRIES_PER_RUN + 25))
        .map(|i| ChatEntry::Status {
            tag: StatusTag::Info,
            text: format!("entry {i}"),
        })
        .collect();
    state.buffers.insert("r1".to_owned(), oversized);

    state.apply_server_message(ServerMessage::Pong, &mut writer);

    assert_eq!(
        state.buffers.get("r1").map(Vec::len),
        Some(MAX_CHAT_ENTRIES_PER_RUN)
    );
}

#[test]
fn dirty_flag_tracks_server_and_key_mutations() {
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), ProviderId::CLAUDE);
    assert!(state.dirty, "new state starts dirty");

    state.dirty = false;
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");
    state.apply_server_message(ServerMessage::Pong, &mut writer);
    assert!(state.dirty, "server message marks dirty");

    state.dirty = false;
    let key = KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE);
    let _ = handle_key_event(key, &mut state, &mut writer);
    assert!(state.dirty, "key event marks dirty");
}

fn test_run_record(id: &str) -> RunRecord {
    RunRecord {
        routing: None,
        bot_id: None,
        bot_revision_id: None,
        project_id: None,
        trigger: None,
        id: id.to_owned(),
        parent_run_id: None,
        role_name: "hunter".to_owned(),
        project_root: PathBuf::from("/tmp/repo"),
        prompt: "do a thing".to_owned(),
        provider: ProviderId::CLAUDE,
        watchdog: None,
        status: RunStatus::Running,
        merge_policy: dingo_core::workspace::MergePolicy::default(),
        input_tokens: 0,
        output_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        session_id: None,
        compacted_context: None,
        context_used: None,
        end: None,
        waits_until_ms: None,
        created_at_ms: 0,
        updated_at_ms: 0,
        summary: None,
        error: None,
        worktree_path: None,
        branch_name: None,
        base_branch: None,
        name: None,
    }
}

fn approval_request(id: &str, run_id: &str, summary: &str) -> ApprovalRequest {
    ApprovalRequest {
        request_id: id.to_owned(),
        run_id: run_id.to_owned(),
        tool_name: "shell".to_owned(),
        summary: summary.to_owned(),
        input_preview: format!("preview-{id}"),
        input_json: String::new(),
    }
}

fn read_sent_request(reader: &mut BufReader<LocalStream>) -> ClientRequest {
    let mut line = String::new();
    reader.read_line(&mut line).expect("read sent request");
    let envelope: dingo_core::server::ClientEnvelope =
        serde_json::from_str(line.trim()).expect("decode client envelope");
    envelope.request
}

/// Drains one request if present without blocking the suite for long.
fn take_sent_request(reader: &mut BufReader<LocalStream>) -> Option<ClientRequest> {
    let mut line = String::new();
    match reader.read_line(&mut line) {
        Ok(0) => None,
        Ok(_) => Some(
            serde_json::from_str::<dingo_core::server::ClientEnvelope>(line.trim())
                .expect("decode client envelope")
                .request,
        ),
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) =>
        {
            None
        }
        Err(err) => panic!("unexpected read error: {err}"),
    }
}

fn approval_pair() -> (LocalStream, BufReader<LocalStream>) {
    let (writer, peer) = LocalStream::pair().expect("unix stream pair");
    peer.set_read_timeout(Some(Duration::from_millis(250)))
        .expect("set read timeout");
    (writer, BufReader::new(peer))
}

fn queue_approvals(state: &mut AttachState, requests: &[ApprovalRequest]) {
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");
    for request in requests {
        state.apply_server_message(
            ServerMessage::ApprovalRequested {
                request: request.clone(),
            },
            &mut writer,
        );
    }
}

#[test]
fn approval_queue_keeps_fifo_order_and_dedupes_replayed_ids() {
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), ProviderId::CLAUDE);
    queue_approvals(
        &mut state,
        &[
            approval_request("req-1", "r1", "first"),
            approval_request("req-2", "r2", "second"),
            approval_request("req-3", "r1", "third"),
        ],
    );

    assert_eq!(state.pending_approvals.len(), 3);
    assert_eq!(
        state
            .pending_approvals
            .front()
            .map(|r| r.request_id.as_str()),
        Some("req-1"),
        "oldest request must stay at the front"
    );
    assert_eq!(state.pending_approvals.position(), 1);
    assert_eq!(state.pending_approvals.total(), 3);

    // A replayed id refreshes the entry in place, keeping its position.
    state
        .pending_approvals
        .push(approval_request("req-2", "r2", "second-updated"));
    assert_eq!(state.pending_approvals.len(), 3);
    let summaries: Vec<&str> = state
        .pending_approvals
        .iter()
        .map(|r| r.summary.as_str())
        .collect();
    assert_eq!(summaries, vec!["first", "second-updated", "third"]);
}

#[test]
fn completed_run_and_deleted_run_prune_pending_approvals() {
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), ProviderId::CLAUDE);
    let mut r1 = test_run_record("r1");
    r1.status = RunStatus::Running;
    state.all_runs = vec![r1.clone(), test_run_record("r2")];
    state.runs = state.all_runs.clone();
    state.pending_approvals.push(ApprovalRequest {
        request_id: "req-1".to_owned(),
        run_id: "r1".to_owned(),
        tool_name: "bash".to_owned(),
        summary: "run test".to_owned(),
        input_preview: "cargo test".to_owned(),
        input_json: String::new(),
    });
    state.pending_approvals.push(ApprovalRequest {
        request_id: "req-2".to_owned(),
        run_id: "r2".to_owned(),
        tool_name: "bash".to_owned(),
        summary: "run lint".to_owned(),
        input_preview: "cargo clippy".to_owned(),
        input_json: String::new(),
    });

    let (mut writer, _reader) = approval_pair();
    r1.status = RunStatus::Completed;
    state.apply_server_message(ServerMessage::RunCompleted { run: r1 }, &mut writer);
    assert_eq!(state.pending_approvals.len(), 1);
    assert_eq!(state.pending_approvals.front().unwrap().request_id, "req-2");

    state.apply_server_message(
        ServerMessage::Deleted {
            run_id: "r2".to_owned(),
            name: "r2".to_owned(),
            stays: None,
        },
        &mut writer,
    );
    assert!(state.pending_approvals.is_empty());
}

#[test]
fn failed_model_change_keeps_routing_and_reports_the_broken_connection() {
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), ProviderId::CLAUDE);
    state.runs = vec![test_run_record("r1")];
    state.selected_idx = 0;
    state.role_models.insert(
        "alpha".to_owned(),
        (Some(ProviderId::OPENCODE), Some("old-model".to_owned())),
    );
    let (mut writer, peer) = LocalStream::pair().expect("unix stream pair");
    drop(peer);

    for ch in "/model alpha claude new-model".chars() {
        press(&mut state, &mut writer, KeyCode::Char(ch));
    }
    press(&mut state, &mut writer, KeyCode::Enter);

    assert_eq!(
        state.role_models.get("alpha"),
        Some(&(Some(ProviderId::OPENCODE), Some("old-model".to_owned()))),
        "a rejected model change must not be applied locally"
    );
    assert!(
        state.reconnecting && !state.connected,
        "model changes share the reconnect path"
    );
    assert!(state.banner.as_deref().is_some_and(|b| !b.is_empty()));
}

#[test]
fn approval_resolved_and_cancelled_events_prune_the_queue_by_id() {
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), ProviderId::CLAUDE);
    queue_approvals(
        &mut state,
        &[
            approval_request("req-1", "r1", "first"),
            approval_request("req-2", "r2", "second"),
            approval_request("req-3", "r3", "third"),
        ],
    );
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");

    // Resolved elsewhere (e.g. from the web UI): drop exactly that id.
    state.apply_server_message(
        ServerMessage::ApprovalResolved {
            request_id: "req-2".to_owned(),
            approved: true,
        },
        &mut writer,
    );
    let ids: Vec<&str> = state
        .pending_approvals
        .iter()
        .map(|r| r.request_id.as_str())
        .collect();
    assert_eq!(ids, vec!["req-1", "req-3"]);

    // A cancelled run drops its own approvals and leaves the rest intact.
    state.apply_server_message(
        ServerMessage::Cancelled {
            run_id: "r1".to_owned(),
        },
        &mut writer,
    );
    let ids: Vec<&str> = state
        .pending_approvals
        .iter()
        .map(|r| r.request_id.as_str())
        .collect();
    assert_eq!(ids, vec!["req-3"]);
}

#[test]
fn splits_chained_slash_commands_only() {
    assert_eq!(
        split_chained_commands("/model agy gemini-4-neon-high; /provider claude"),
        vec![
            "/model agy gemini-4-neon-high".to_owned(),
            "/provider claude".to_owned()
        ]
    );
    assert_eq!(
        split_chained_commands("/rename a\\;b"),
        vec!["/rename a;b".to_owned()]
    );
    assert_eq!(
        split_chained_commands("/new read /etc/hosts"),
        vec!["/new read /etc/hosts".to_owned()]
    );
    assert_eq!(
        split_chained_commands("/provider claude; fix the bug"),
        vec!["/provider claude".to_owned(), "fix the bug".to_owned()]
    );
    assert_eq!(
        split_chained_commands("/goal \"a;b\"; /todos"),
        vec!["/goal \"a;b\"".to_owned(), "/todos".to_owned()]
    );

    let code = "let a = 1; let b = 2;";
    assert_eq!(
        split_chained_commands(code),
        vec![code.to_owned()],
        "non-slash input containing semicolons must stay untouched"
    );
}

#[test]
fn parses_copy_commands_and_extracts_borderless_transcript() {
    let root = Path::new("/tmp/repo");
    assert_eq!(
        parse_input_action("/copy", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::Copy { all: false }
    );
    assert_eq!(
        parse_input_action("/copy all", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::Copy { all: true }
    );

    let entries = vec![
        ChatEntry::User("merhaba".to_owned()),
        ChatEntry::AgentText {
            role: "hunter".to_owned(),
            text: "ilk yanıt".to_owned(),
        },
        ChatEntry::AgentText {
            role: "hunter".to_owned(),
            text: "son yanıt".to_owned(),
        },
    ];
    assert_eq!(extract_plain_transcript(&entries, true), "son yanıt");
    let full = extract_plain_transcript(&entries, false);
    assert!(full.contains("merhaba"));
    assert!(full.contains("son yanıt"));
    assert!(full.contains("Hunter:\nson yanıt"));
    assert!(!full.contains('│'), "copied text must be borderless");
}

#[test]
fn session_search_matches_display_role_names() {
    let mut run = test_run_record("r1");
    run.role_name = "hunter".to_owned();
    assert!(run_matches_query(&run, "hunter"));
    assert!(run_matches_query(&run, "Hunter"));
    assert!(run_matches_query(&run, "hunter"));
}

#[test]
fn role_change_banners_use_display_names() {
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), ProviderId::CLAUDE);
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");
    state.apply_server_message(
        ServerMessage::RoleModelChanged {
            role: "alpha".to_owned(),
            provider: Some(ProviderId::CODEX),
            model: Some("gpt-6".to_owned()),
        },
        &mut writer,
    );
    assert_eq!(
        state.banner.as_deref(),
        Some("Role 'Alpha' set to codex (gpt-6)")
    );
    state.apply_server_message(
        ServerMessage::EffortChanged {
            effort: Some(dingo_core::config::EffortLevel::High),
            role: Some("watchdog".to_owned()),
        },
        &mut writer,
    );
    assert_eq!(
        state.banner.as_deref(),
        Some("Effort for Watchdog set to high")
    );
}

#[test]
fn base64_and_osc52_encoding_are_self_contained() {
    assert_eq!(base64_encode(b"hi"), "aGk=");
    assert_eq!(base64_encode(b"abc"), "YWJj");
    assert_eq!(osc52_sequence("hi"), "\u{1b}]52;c;aGk=\u{07}");
}

#[test]
fn parses_compact_threshold_vs_manual_compact() {
    let root = Path::new("/tmp/repo");
    assert_eq!(
        parse_input_action("/compact", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::Compact {
            run_id: "r1".to_owned()
        }
    );
    assert_eq!(
        parse_input_action(
            "/compact-threshold 75",
            Some("r1"),
            root,
            ProviderId::CLAUDE
        ),
        InputAction::SetCompactThreshold(75)
    );
    assert_eq!(
        parse_input_action(
            "/compact-threshold 75%",
            Some("r1"),
            root,
            ProviderId::CLAUDE
        ),
        InputAction::SetCompactThreshold(75)
    );
    assert_eq!(
        parse_input_action("/compact 80%", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::SetCompactThreshold(80)
    );
    assert!(
        matches!(
            parse_input_action("/compact-threshold 5", Some("r1"), root, ProviderId::CLAUDE),
            InputAction::Notice(_)
        ),
        "out-of-range threshold should be rejected"
    );
}

#[test]
fn parses_skill_inspect_and_run_actions() {
    let root = Path::new("/tmp/repo");
    assert_eq!(
        parse_input_action("/skill apple-design", None, root, ProviderId::CLAUDE),
        InputAction::ShowSkill {
            name: "apple-design".to_owned(),
        }
    );
    assert_eq!(
        parse_input_action(
            "/skill apple-design review the settings view",
            None,
            root,
            ProviderId::CLAUDE
        ),
        InputAction::RunSkill {
            name: "apple-design".to_owned(),
            prompt: "review the settings view".to_owned(),
        }
    );
}

#[test]
fn parses_learn_slash_commands_and_prompts() {
    let root = Path::new("/tmp/repo");
    match parse_input_action("/learn", Some("r1"), root, ProviderId::CLAUDE) {
        InputAction::Follow { run_id, prompt } => {
            assert_eq!(run_id, "r1");
            assert!(prompt.contains("Extract a reusable skill"), "{prompt}");
            assert!(prompt.contains("`learn_skill`"), "{prompt}");
            assert!(prompt.contains("overwrite=false"), "{prompt}");
        }
        other => panic!("expected Follow, got {other:?}"),
    }
    match parse_input_action("/learn explore", Some("r1"), root, ProviderId::CLAUDE) {
        InputAction::Follow { prompt, .. } => {
            assert!(prompt.contains("Explore the current session"), "{prompt}");
            assert!(prompt.contains("Do not call `learn_skill`"), "{prompt}");
            assert!(
                prompt.contains("do not write or edit any files"),
                "{prompt}"
            );
        }
        other => panic!("expected Follow for explore, got {other:?}"),
    }
    match parse_input_action(
        "/learn explore auth flow",
        Some("r1"),
        root,
        ProviderId::CLAUDE,
    ) {
        InputAction::Follow { prompt, .. } => {
            assert!(prompt.contains("Focus: `auth flow`."), "{prompt}");
            assert!(prompt.contains("Do not call `learn_skill`"), "{prompt}");
        }
        other => panic!("expected Follow for explore focus, got {other:?}"),
    }
    match parse_input_action(
        "/learn release checklist",
        Some("r1"),
        root,
        ProviderId::CLAUDE,
    ) {
        InputAction::Follow { prompt, .. } => {
            assert!(prompt.contains("Focus: `release checklist`."), "{prompt}");
            assert!(prompt.contains("`learn_skill`"), "{prompt}");
            assert!(!prompt.contains("Do not call `learn_skill`"), "{prompt}");
        }
        other => panic!("expected Follow for focus, got {other:?}"),
    }
    assert!(matches!(
        parse_input_action("/learn", None, root, ProviderId::CLAUDE),
        InputAction::Notice(_)
    ));
    assert!(matches!(
        parse_input_action("/learn explore", None, root, ProviderId::CLAUDE),
        InputAction::Notice(_)
    ));
    let suggestions = compute_slash_suggestions("/le");
    assert!(suggestions.iter().any(|s| s.insert_text == "/learn"));
    assert!(suggestions
        .iter()
        .any(|s| s.insert_text == "/learn explore"));
    let sub = compute_slash_suggestions("/learn ");
    assert_eq!(sub.len(), 1);
    assert_eq!(sub[0].insert_text, "/learn explore");
}

#[test]
fn learn_slash_exec_sends_prompt_to_selected_session() {
    let dir = unique_temp_dir("learn-tui");
    let mut state = AttachState::new(dir.clone(), ProviderId::CLAUDE);
    state.runs = vec![test_run_record("r1")];
    state.selected_idx = 0;
    let (mut writer, mut reader) = approval_pair();

    let explore = parse_input_action(
        "/learn explore auth flow",
        Some("r1"),
        &dir,
        ProviderId::CLAUDE,
    );
    execute_input_action(explore, &mut state, &mut writer);
    match read_sent_request(&mut reader) {
        ClientRequest::FollowOnce { run_id, prompt, .. } => {
            let prompt = typed(&prompt);
            assert_eq!(run_id, "r1");
            assert!(prompt.contains("Do not call `learn_skill`"), "{prompt}");
            assert!(prompt.contains("auth flow"), "{prompt}");
        }
        other => panic!("expected FollowOnce, got {other:?}"),
    }

    let write = parse_input_action("/learn deploy checks", Some("r1"), &dir, ProviderId::CLAUDE);
    execute_input_action(write, &mut state, &mut writer);
    match read_sent_request(&mut reader) {
        ClientRequest::FollowOnce { run_id, prompt, .. } => {
            let prompt = typed(&prompt);
            assert_eq!(run_id, "r1");
            assert!(prompt.contains("`learn_skill`"), "{prompt}");
            assert!(prompt.contains("deploy checks"), "{prompt}");
        }
        other => panic!("expected FollowOnce, got {other:?}"),
    }
}

#[test]
fn computes_live_skill_suggestions_for_slash_and_dollar_tokens() {
    let skills = vec![
        dingo_core::skills::SkillSummary {
            name: "apple-design".to_owned(),
            description: "Apple HIG design watchdog".to_owned(),
            path: PathBuf::from("/tmp/apple-design/SKILL.md"),
        },
        dingo_core::skills::SkillSummary {
            name: "tdd".to_owned(),
            description: "Test-driven development".to_owned(),
            path: PathBuf::from("/tmp/tdd/SKILL.md"),
        },
    ];

    let slash_all = compute_input_suggestions("/skill ", None, &skills);
    assert_eq!(slash_all.len(), 2);
    assert_eq!(slash_all[0].insert_text, "/skill apple-design ");

    let slash_filtered = compute_input_suggestions("/skill app", None, &skills);
    assert_eq!(slash_filtered.len(), 1);
    assert_eq!(slash_filtered[0].label, "apple-design");

    // Once a space follows the skill name, the popup closes so the user can type a prompt or hit Enter.
    assert!(compute_input_suggestions("/skill apple-design ", None, &skills).is_empty());

    // Inline `$` autocomplete preserves preceding prompt text.
    let inline = compute_input_suggestions("please check $app", None, &skills);
    assert_eq!(inline.len(), 1);
    assert_eq!(inline[0].label, "$apple-design");
    assert_eq!(inline[0].insert_text, "please check $apple-design ");
}

#[test]
fn expand_skill_references_attaches_matching_skills_and_ignores_unknowns() {
    let base = std::env::temp_dir().join(format!("dingo-skill-ref-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let skill_dir = base.join(".dingo/skills/my-skill");
    fs::create_dir_all(&skill_dir).expect("mkdir");
    fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: my-skill\ndescription: Custom helper\n---\nAlways check edge cases.\n",
    )
    .expect("write skill");

    let (expanded, attached) =
        expand_skill_references_with(&base, None, "use $my-skill and ignore $HOME and $100");
    let _ = fs::remove_dir_all(&base);
    assert_eq!(attached, vec!["$my-skill".to_owned()]);
    assert!(expanded.contains("<active_skill name=\"my-skill\""));
    assert!(expanded.contains("Always check edge cases."));
}

#[test]
fn parses_hunt_sniff_track_pack_slash_commands() {
    let root = Path::new("/tmp/repo");

    assert_eq!(
        parse_input_action("/hunt", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::Start {
            project_root: root.to_path_buf(),
            prompt: hunt_prompt(None),
            provider: ProviderId::CLAUDE,
            parent_run_id: None,
            role_name: "scout".to_owned(),
            no_review: true,
        }
    );
    assert_eq!(
        parse_input_action("/hunt src/lib.rs", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::Start {
            project_root: root.to_path_buf(),
            prompt: hunt_prompt(Some("src/lib.rs")),
            provider: ProviderId::CLAUDE,
            parent_run_id: None,
            role_name: "scout".to_owned(),
            no_review: true,
        }
    );
    assert_eq!(
        parse_input_action("/hunt   ", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::Start {
            project_root: root.to_path_buf(),
            prompt: hunt_prompt(None),
            provider: ProviderId::CLAUDE,
            parent_run_id: None,
            role_name: "scout".to_owned(),
            no_review: true,
        }
    );

    assert_eq!(
        parse_input_action("/sniff", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::Start {
            project_root: root.to_path_buf(),
            prompt: sniff_prompt(),
            provider: ProviderId::CLAUDE,
            parent_run_id: None,
            role_name: "scout".to_owned(),
            no_review: true,
        }
    );

    assert!(matches!(
        parse_input_action("/track", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::Notice(msg) if msg == TRACK_USAGE
    ));
    assert!(matches!(
        parse_input_action("/track   ", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::Notice(msg) if msg == TRACK_USAGE
    ));
    assert_eq!(
        parse_input_action("/track spawn_reader", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::Start {
            project_root: root.to_path_buf(),
            prompt: track_prompt("spawn_reader"),
            provider: ProviderId::CLAUDE,
            parent_run_id: None,
            role_name: "scout".to_owned(),
            no_review: true,
        }
    );

    assert!(matches!(
        parse_input_action("/pack", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::Notice(msg) if msg == PACK_USAGE
    ));
    assert!(matches!(
        parse_input_action("/pack   ", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::Notice(msg) if msg == PACK_USAGE
    ));
    assert_eq!(
        parse_input_action("/pack implement auth", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::Start {
            project_root: root.to_path_buf(),
            prompt: pack_prompt("implement auth"),
            provider: ProviderId::CLAUDE,
            parent_run_id: None,
            role_name: "alpha".to_owned(),
            no_review: true,
        }
    );
}

#[test]
fn parses_advise_backend_selection_and_usage() {
    let root = Path::new("/tmp/repo");

    assert!(matches!(
        parse_input_action("/advise", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::Notice(msg) if msg == ADVISE_USAGE
    ));
    assert!(matches!(
        parse_input_action("/get-advise", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::Notice(msg) if msg == ADVISE_USAGE
    ));
    assert!(matches!(
        parse_input_action("/advise   ", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::Notice(msg) if msg == ADVISE_USAGE
    ));
    assert!(matches!(
        parse_input_action("/advise claude", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::Notice(msg) if msg == ADVISE_USAGE
    ));

    assert_eq!(
        parse_input_action(
            "/advise claude how do I fix this?",
            Some("r1"),
            root,
            ProviderId::CLAUDE
        ),
        InputAction::Advise {
            project_root: root.to_path_buf(),
            prompt: advise_prompt("how do I fix this?"),
            provider: ProviderId::CLAUDE,
        }
    );
    // "gemini" is an alias for ProviderId::ANTIGRAVITY.
    assert_eq!(
        parse_input_action(
            "/advise gemini review this design",
            Some("r1"),
            root,
            ProviderId::CLAUDE
        ),
        InputAction::Advise {
            project_root: root.to_path_buf(),
            prompt: advise_prompt("review this design"),
            provider: ProviderId::ANTIGRAVITY,
        }
    );
    // No explicit backend: a deterministic non-default backend is chosen.
    assert_eq!(
        parse_input_action(
            "/advise is this correct?",
            Some("r1"),
            root,
            ProviderId::CLAUDE
        ),
        InputAction::Advise {
            project_root: root.to_path_buf(),
            prompt: advise_prompt("is this correct?"),
            provider: pick_adviser_backend(ProviderId::CLAUDE),
        }
    );
    // The /get-advise alias routes identically.
    assert_eq!(
        parse_input_action(
            "/get-advise opencode why so slow?",
            Some("r1"),
            root,
            ProviderId::CLAUDE
        ),
        InputAction::Advise {
            project_root: root.to_path_buf(),
            prompt: advise_prompt("why so slow?"),
            provider: ProviderId::OPENCODE,
        }
    );
}

#[test]
fn pick_adviser_backend_is_deterministic_and_never_default() {
    for default in [
        ProviderId::CLAUDE,
        ProviderId::OPENCODE,
        ProviderId::CLAUDE_OAUTH,
        ProviderId::ANTIGRAVITY,
        ProviderId::AGY,
    ] {
        let first = pick_adviser_backend(default);
        let second = pick_adviser_backend(default);
        assert_eq!(first, second, "backend pick must be deterministic");
        assert_ne!(first, default, "adviser backend must differ from default");
    }
}

#[test]
fn signature_prompts_carry_their_intent() {
    assert!(hunt_prompt(None).contains("git diff"));
    assert!(hunt_prompt(Some("x")).contains("`x`"));
    assert!(sniff_prompt().contains("dbg!"));
    assert!(track_prompt("f").contains("`f`"));
    assert!(pack_prompt("t").contains("spawn_subagent"));
    assert!(advise_prompt("q").contains("second opinion"));
    assert!(learn_prompt(None, false).contains("learn_skill"));
    assert!(learn_prompt(Some("x"), true).contains("Do not call `learn_skill`"));

    for (prefix, cmd) in [
        ("/hu", "/hunt"),
        ("/sn", "/sniff"),
        ("/tr", "/track"),
        ("/pa", "/pack"),
        ("/ad", "/advise"),
        ("/le", "/learn"),
    ] {
        let suggestions = compute_slash_suggestions(prefix);
        assert!(
            suggestions.iter().any(|s| s.label == cmd),
            "missing {cmd} from slash suggestions for {prefix}"
        );
    }
}

#[test]
fn persisted_user_follow_up_events_replay_as_you_entries() {
    let mut entries = vec![ChatEntry::User("first prompt".to_owned())];
    push_agent_event(
        &mut entries,
        "hunter",
        &AgentEvent::TextDelta {
            text: "answer one".to_owned(),
        },
    );
    push_agent_event(
        &mut entries,
        "user",
        &AgentEvent::TextDelta {
            text: "follow-up".to_owned(),
        },
    );
    push_agent_event(
        &mut entries,
        "hunter",
        &AgentEvent::TextDelta {
            text: "answer two".to_owned(),
        },
    );
    assert_eq!(entries.len(), 4);
    assert_eq!(entries[2], ChatEntry::User("follow-up".to_owned()));
}

#[test]
fn live_steps_label_summarises_checklists_and_ignores_other_tools() {
    let steps = serde_json::json!({"steps": [
        {"title": "scan", "status": "done"},
        {"title": "edit code", "status": "in_progress"},
        {"title": "test", "status": "pending"},
    ]});
    assert_eq!(
        live_steps_label("update_steps", &steps).as_deref(),
        Some("▶ edit code (1/3)")
    );
    let todos = serde_json::json!({"items": [
        {"content": "a", "status": "completed"},
        {"content": "b", "status": "pending"},
    ]});
    assert_eq!(
        live_steps_label("todo_write", &todos).as_deref(),
        Some("steps 1/2")
    );
    assert_eq!(
        live_steps_label("read", &serde_json::json!({"path": "a"})),
        None
    );
}

fn screen_text(buf: &ratatui::buffer::Buffer) -> String {
    let mut screen = String::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            screen.push_str(buf[(x, y)].symbol());
        }
        screen.push('\n');
    }
    screen
}

fn press(state: &mut AttachState, writer: &mut LocalStream, code: KeyCode) {
    let _ = handle_key_event(KeyEvent::new(code, KeyModifiers::NONE), state, writer);
}

fn unique_temp_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("dingo-{tag}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn seed_run_with_event(
    store: &dingo_core::store::SqliteStore,
    id: &str,
    event_text: &str,
) -> RunRecord {
    let mut run = test_run_record(id);
    run.project_root = PathBuf::from("/tmp/a");
    run.prompt = "plain task".to_owned();
    store.insert_run(&run).expect("insert run");
    store
        .append_event(
            &run.id,
            0,
            "hunter",
            &AgentEvent::TextDelta {
                text: event_text.to_owned(),
            },
        )
        .expect("append event");
    run
}

#[test]
fn fts_session_hits_reads_event_payloads_from_state_db() {
    let dir = unique_temp_dir("attach-fts-helper");
    let store =
        dingo_core::store::SqliteStore::open(&dir.join("state.db")).expect("open state store");
    let hit = seed_run_with_event(&store, "hit", "calibrated quasarfall manifold");
    let _miss = seed_run_with_event(&store, "miss", "plasma coil inspection");

    assert_eq!(
        fts_session_hits(Some(&dir), "quasarfall"),
        HashSet::from([hit.id.clone()]),
        "only the run whose event payload contains the word"
    );
    assert!(
        fts_session_hits(Some(&dir), "   ").is_empty(),
        "blank query never queries the store"
    );
    assert!(
        fts_session_hits(None, "quasarfall").is_empty(),
        "no data_dir degrades to field-only matching"
    );
    assert!(
        fts_session_hits(Some(&dir.join("missing")), "quasarfall").is_empty(),
        "store errors degrade silently"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn session_search_fts_hits_refresh_on_query_change_and_clear() {
    let dir = unique_temp_dir("attach-fts-cache");
    let store =
        dingo_core::store::SqliteStore::open(&dir.join("state.db")).expect("open state store");
    let hit = seed_run_with_event(&store, "hit", "calibrated hyperdrive flux");
    let miss = seed_run_with_event(&store, "miss", "plasma coil inspection");

    let mut state =
        AttachState::new(PathBuf::from("/tmp/a"), ProviderId::CLAUDE).with_data_dir(dir.clone());
    state.runs = vec![hit.clone(), miss.clone()];
    state.all_runs = state.runs.clone();
    state.screen = Screen::Sessions;
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");

    state.session_query.set_text("hyperdrive");
    sync_session_search(&mut state);
    assert_eq!(state.session_fts_query.as_deref(), Some("hyperdrive"));
    assert_eq!(state.session_event_hits, HashSet::from([hit.id.clone()]));
    assert_eq!(
        session_items(&state)
            .iter()
            .map(|item| state.runs[item.run_idx].id.as_str())
            .collect::<Vec<_>>(),
        [hit.id.as_str()],
        "an event-only match stays in the Sessions list"
    );

    // The cache is keyed by the query: a late event must not appear until the text changes.
    store
        .append_event(
            &miss.id,
            1,
            "hunter",
            &AgentEvent::TextDelta {
                text: "hyperdrive appears late".to_owned(),
            },
        )
        .expect("append late event");
    sync_session_search(&mut state);
    assert_eq!(
        state.session_event_hits,
        HashSet::from([hit.id.clone()]),
        "unchanged query keeps the cached hits"
    );

    state.session_query.set_text("plasma");
    sync_session_search(&mut state);
    assert_eq!(state.session_event_hits, HashSet::from([miss.id.clone()]));

    press(&mut state, &mut writer, KeyCode::Esc);
    assert!(state.session_query.is_empty());
    assert!(
        state.session_event_hits.is_empty(),
        "clearing the filter resets the hits"
    );
    assert_eq!(state.session_fts_query.as_deref(), Some(""));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn finished_run_refreshes_event_search_hits_for_the_active_filter() {
    let dir = unique_temp_dir("attach-fts-completion");
    let store =
        dingo_core::store::SqliteStore::open(&dir.join("state.db")).expect("open state store");
    let hit = seed_run_with_event(&store, "hit", "quasar bloom telemetry");

    let mut state =
        AttachState::new(PathBuf::from("/tmp/a"), ProviderId::CLAUDE).with_data_dir(dir.clone());
    state.runs = vec![hit.clone()];
    state.all_runs = state.runs.clone();
    state.screen = Screen::Sessions;
    state.session_query.set_text("quasar");
    // Prime the cache with a stale empty result so the refresh below is observable.
    state.session_event_hits = HashSet::new();
    state.session_fts_query = Some("quasar".to_owned());
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");

    let mut completed = hit.clone();
    completed.status = RunStatus::Completed;
    state.apply_server_message(ServerMessage::RunCompleted { run: completed }, &mut writer);

    assert_eq!(
        state.session_event_hits,
        HashSet::from([hit.id.clone()]),
        "a finished run refreshes the event-text hits for the active filter"
    );
    assert_eq!(state.session_fts_query.as_deref(), Some("quasar"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn paths_use_tilde_and_keep_their_tail_when_shortened() {
    use super::text::{tilde_path, truncate_start};
    assert_eq!(tilde_path("/Users/me/dingo", Some("/Users/me")), "~/dingo");
    assert_eq!(tilde_path("/Users/me", Some("/Users/me/")), "~");
    assert_eq!(
        tilde_path("/Users/meow/x", Some("/Users/me")),
        "/Users/meow/x"
    );
    assert_eq!(tilde_path("/tmp/a", None), "/tmp/a");
    assert_eq!(truncate_start("~/dingo", 20), "~/dingo");
    assert_eq!(truncate_start("~/work/dingo/crates", 10), "…go/crates");
    assert_eq!(truncate_start("abc", 0), "");
}

fn press_with(
    state: &mut AttachState,
    writer: &mut LocalStream,
    code: KeyCode,
    modifiers: KeyModifiers,
) {
    let _ = handle_key_event(KeyEvent::new(code, modifiers), state, writer);
}

#[test]
fn chat_input_edits_in_the_middle_with_arrows_and_word_keys() {
    let mut state = AttachState::new(PathBuf::from("/tmp/a"), ProviderId::CLAUDE);
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");

    for ch in "hello world".chars() {
        press(&mut state, &mut writer, KeyCode::Char(ch));
    }
    assert_eq!(state.input_buf.as_str(), "hello world");
    assert_eq!(state.input_buf.cursor(), 11);

    for _ in 0..5 {
        press(&mut state, &mut writer, KeyCode::Left);
    }
    assert_eq!(state.input_buf.cursor(), 6, "cursor before 'world'");

    press_with(&mut state, &mut writer, KeyCode::Left, KeyModifiers::ALT);
    assert_eq!(state.input_buf.cursor(), 0, "Alt+← jumps a word");

    press_with(&mut state, &mut writer, KeyCode::End, KeyModifiers::NONE);
    assert_eq!(state.input_buf.cursor(), 11);
    press_with(&mut state, &mut writer, KeyCode::Home, KeyModifiers::NONE);
    assert_eq!(state.input_buf.cursor(), 0);

    // Delete removes forward; Ctrl+A/E jump to the ends; Ctrl+W/U kill chunks.
    press_with(&mut state, &mut writer, KeyCode::Delete, KeyModifiers::NONE);
    assert_eq!(state.input_buf.as_str(), "ello world");
    press_with(
        &mut state,
        &mut writer,
        KeyCode::Char('e'),
        KeyModifiers::CONTROL,
    );
    assert_eq!(state.input_buf.cursor(), 10);
    press_with(
        &mut state,
        &mut writer,
        KeyCode::Char('w'),
        KeyModifiers::CONTROL,
    );
    assert_eq!(state.input_buf.as_str(), "ello ");
    press_with(
        &mut state,
        &mut writer,
        KeyCode::Char('u'),
        KeyModifiers::CONTROL,
    );
    assert_eq!(state.input_buf.as_str(), "");
    assert_eq!(state.input_buf.cursor(), 0);
}

#[test]
fn typing_and_backspace_happen_at_the_cursor_not_the_end() {
    let mut state = AttachState::new(PathBuf::from("/tmp/a"), ProviderId::CLAUDE);
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");

    for ch in "helo".chars() {
        press(&mut state, &mut writer, KeyCode::Char(ch));
    }
    press(&mut state, &mut writer, KeyCode::Left);
    press(&mut state, &mut writer, KeyCode::Char('l'));
    assert_eq!(state.input_buf.as_str(), "hello");
    assert_eq!(state.input_buf.cursor(), 4);

    press(&mut state, &mut writer, KeyCode::Left);
    press(&mut state, &mut writer, KeyCode::Backspace);
    assert_eq!(
        state.input_buf.as_str(),
        "helo",
        "backspace before the cursor"
    );
}

#[test]
fn multiline_up_down_walk_wrapped_lines_before_history() {
    let mut state = AttachState::new(PathBuf::from("/tmp/a"), ProviderId::CLAUDE);
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");
    state.prompt_history = vec!["older prompt".to_owned()];
    state.last_input_width = 20;
    state.input_buf.set_text("word ".repeat(40));
    let before = state.input_buf.as_str().to_owned();
    let end = state.input_buf.cursor();

    press(&mut state, &mut writer, KeyCode::Up);
    assert!(state.input_buf.cursor() < end, "↑ walks wrapped lines");
    assert_eq!(state.input_buf.as_str(), before, "text is unchanged");
    assert_eq!(
        state.history_idx, None,
        "history is not touched while wrapped"
    );

    press(&mut state, &mut writer, KeyCode::Down);
    let (row, _) = state.input_buf.cursor_line_col(20);
    let total = wrapped_line_count(state.input_buf.as_str(), 20);
    assert_eq!(row, total - 1, "↓ returns to the last wrapped line");
}

#[test]
fn parses_and_suggests_key_slash_command() {
    let root = Path::new("/tmp/repo");
    assert_eq!(
        parse_input_action("/key", None, root, ProviderId::CLAUDE),
        InputAction::ShowApiKeys
    );
    assert_eq!(
        parse_input_action(
            "/key refuseless sk-test-123",
            None,
            root,
            ProviderId::CLAUDE
        ),
        InputAction::SetApiKey {
            provider: "refuseless".to_owned(),
            api_key: "sk-test-123".to_owned(),
        }
    );
    assert_eq!(
        parse_input_action("/key refuseless clear", None, root, ProviderId::CLAUDE),
        InputAction::ClearApiKey {
            provider: "refuseless".to_owned(),
        }
    );

    let bare = compute_slash_suggestions("/key");
    assert_eq!(accept_slash_suggestion("/key", &bare, 0), None);
    let providers = compute_slash_suggestions("/key ");
    assert!(providers
        .iter()
        .any(|s| s.insert_text == "/key refuseless "));
    let filtered = compute_slash_suggestions("/key ref");
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].insert_text, "/key refuseless ");
    assert!(compute_slash_suggestions("/key refuseless ").is_empty());
    let clear = compute_slash_suggestions("/key refuseless cl");
    assert_eq!(clear.len(), 1);
    assert_eq!(clear[0].insert_text, "/key refuseless clear");

    assert!(contains_secret_command("/key refuseless sk-test-123"));
    assert!(contains_secret_command(
        "/model refuseless; /key refuseless sk-test-123"
    ));
    assert!(!contains_secret_command("/key refuseless clear"));
    assert!(!contains_secret_command("/key"));
    assert!(!contains_secret_command("normal prompt"));
}

#[test]
fn parse_web_commands_route_start_open_and_stop() {
    let root = Path::new("/tmp/repo");
    assert_eq!(
        parse_input_action("/web stop", None, root, ProviderId::CLAUDE),
        InputAction::StopWeb
    );
    assert_eq!(
        parse_input_action("/web open", None, root, ProviderId::CLAUDE),
        InputAction::OpenWeb {
            port: None,
            open_browser: true
        }
    );
    assert_eq!(
        parse_input_action("/web 8080 stop", None, root, ProviderId::CLAUDE),
        InputAction::Notice("usage: /web [port] [--no-open|open] | /web stop".to_owned()),
        "stop mixed with a port is ambiguous"
    );
    assert_eq!(
        parse_input_action("/web stop --no-open", None, root, ProviderId::CLAUDE),
        InputAction::Notice("usage: /web [port] [--no-open|open] | /web stop".to_owned()),
    );
    assert_eq!(
        parse_input_action("/web  stop ", None, root, ProviderId::CLAUDE),
        InputAction::StopWeb
    );
    assert_eq!(
        parse_input_action("/web 8080 --no-open", None, root, ProviderId::CLAUDE),
        InputAction::OpenWeb {
            port: Some(8080),
            open_browser: false
        }
    );
}

#[test]
fn model_and_effort_target_only_the_open_session() {
    use std::io::{BufRead, BufReader};
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), ProviderId::OPENCODE);
    let mut run = test_run_record("pinned");
    run.role_name = "alpha".to_owned();
    state.runs.push(run);
    let (mut writer, reader) = LocalStream::pair().unwrap();
    let mut lines = BufReader::new(reader).lines();
    for (text, cmd) in [
        ("/model codex gpt-6.3-astra", "set_run_model"),
        ("/effort high", "set_run_effort"),
        ("/effort high Alpha", "set_run_effort"),
    ] {
        let action = parse_input_action(
            text,
            Some("pinned"),
            Path::new("/tmp/repo"),
            ProviderId::OPENCODE,
        );
        execute_input_action(action, &mut state, &mut writer);
        let v: serde_json::Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
        assert_eq!(v["cmd"], cmd);
        assert_eq!(v["run_id"], "pinned");
    }
    assert!(state.role_models.is_empty());
    assert_eq!(state.default_provider, ProviderId::OPENCODE);
}

#[test]
fn login_aliases_and_anthropic_key_parse() {
    let root = Path::new("/tmp/repo");
    for cmd in ["/login", "/auth", "/providers"] {
        assert_eq!(
            parse_input_action(cmd, None, root, ProviderId::OPENCODE),
            InputAction::OpenLoginModal,
            "{cmd} must open the Connections overlay"
        );
    }
    assert_eq!(
        parse_input_action(
            "/key anthropic sk-ant-secret",
            Some("r1"),
            root,
            ProviderId::OPENCODE
        ),
        InputAction::SetApiKey {
            provider: "anthropic".to_owned(),
            api_key: "sk-ant-secret".to_owned(),
        }
    );
    assert_eq!(
        parse_input_action(
            "/key anthropic clear",
            Some("r1"),
            root,
            ProviderId::OPENCODE
        ),
        InputAction::ClearApiKey {
            provider: "anthropic".to_owned(),
        }
    );
    match parse_input_action("/key nope abc", Some("r1"), root, ProviderId::OPENCODE) {
        InputAction::Notice(msg) => {
            assert!(
                msg.contains("anthropic"),
                "error must list anthropic: {msg}"
            );
        }
        other => panic!("expected Notice, got {other:?}"),
    }
    // `/login` appears in live autocomplete.
    let suggestions = compute_input_suggestions("/lo", None, &[]);
    assert!(
        suggestions.iter().any(|s| s.label == "/login"),
        "autocomplete must offer /login: {suggestions:?}"
    );
    // `/key ` lists anthropic alongside the other providers.
    let providers = compute_input_suggestions("/key ", None, &[]);
    assert!(
        providers.iter().any(|s| s.label == "anthropic"),
        "key provider list must include anthropic"
    );
}

#[test]
fn login_command_opens_modal_with_all_adapters_and_escape_closes() {
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), ProviderId::CLAUDE);
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");

    execute_input_action(InputAction::OpenLoginModal, &mut state, &mut writer);
    let login = state.login.as_ref().expect("modal must open");
    let ids: Vec<&str> = login.providers.iter().map(|p| p.id).collect();
    assert_eq!(
        ids,
        [
            "claude",
            "codex",
            "opencode",
            "agy",
            "claude-oauth",
            "antigravity",
            "anthropic",
            "openai",
            "openrouter",
            "deepseek",
            "refuseless",
            "ollama",
        ]
    );
    assert!(login.providers.iter().all(|p| !p.label.is_empty()));
    for id in [
        "anthropic",
        "openai",
        "openrouter",
        "deepseek",
        "refuseless",
    ] {
        let provider = login
            .providers
            .iter()
            .find(|p| p.id == id)
            .expect("api-key provider");
        assert!(provider.mode.is_api_key(), "{id} must use API-key entry");
    }
    for id in ["claude", "codex", "opencode", "agy", "ollama"] {
        let provider = login
            .providers
            .iter()
            .find(|p| p.id == id)
            .expect("cli provider");
        assert!(
            provider.mode.command().is_some(),
            "{id} needs a login command"
        );
    }

    press(&mut state, &mut writer, KeyCode::Esc);
    assert!(state.login.is_none(), "Esc must close the overlay");
    assert_eq!(
        state.banner.as_deref(),
        Some("Connections closed"),
        "closing is announced in the banner"
    );
}

#[test]
fn login_modal_masks_api_key_and_escape_cancels_entry() {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), ProviderId::CLAUDE);
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");
    execute_input_action(InputAction::OpenLoginModal, &mut state, &mut writer);
    let idx = state
        .login
        .as_ref()
        .and_then(|login| login.index_of("anthropic"))
        .expect("anthropic row");
    let login = state.login.as_mut().expect("open");
    login.selected = idx;

    login.key_store = None;
    press(&mut state, &mut writer, KeyCode::Enter);
    let login = state.login.as_mut().expect("open");
    assert!(
        login.key_input.is_none() && login.status.contains("ANTHROPIC_API_KEY"),
        "without a key store the variable is the only way: {}",
        login.status
    );

    login.key_store = Some("macOS Keychain");
    press(&mut state, &mut writer, KeyCode::Enter);
    assert!(
        state
            .login
            .as_ref()
            .and_then(|login| login.key_input.as_ref())
            .is_some(),
        "Enter on an API-key provider opens masked entry"
    );

    let typed = "sk-ant-secret-42";
    for ch in typed.chars() {
        press(&mut state, &mut writer, KeyCode::Char(ch));
    }
    let masked = state
        .login
        .as_ref()
        .and_then(|login| login.masked_key())
        .expect("masked text");
    assert_eq!(masked, "*".repeat(typed.chars().count()));

    let mut terminal = Terminal::new(TestBackend::new(200, 40)).expect("terminal");
    terminal
        .draw(|frame| draw_attach_ui(frame, &mut state))
        .expect("draw");
    let screen = screen_text(terminal.backend().buffer());
    assert!(screen.contains("Connections"), "overlay title");
    assert!(screen.contains("Anthropic API"), "adapter row");
    assert!(screen.contains("↑/↓: select"), "footer keybindings");
    assert!(screen.contains(&masked), "masked key is rendered");
    assert!(
        !screen.contains(typed),
        "the raw API key must never reach the rendered buffer"
    );

    // Esc cancels the entry but keeps the overlay open.
    press(&mut state, &mut writer, KeyCode::Esc);
    let login = state.login.as_ref().expect("overlay stays open");
    assert!(login.key_input.is_none(), "entry cancelled");
    assert!(
        login.status.contains("cancelled"),
        "status explains the cancel: {}",
        login.status
    );
    press(&mut state, &mut writer, KeyCode::Esc);
    assert!(state.login.is_none(), "second Esc closes the overlay");
}

#[test]
fn login_modal_navigates_and_refreshes_provider_status() {
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), ProviderId::CLAUDE);
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");
    execute_input_action(InputAction::OpenLoginModal, &mut state, &mut writer);

    press(&mut state, &mut writer, KeyCode::Char('j'));
    assert_eq!(state.login.as_ref().expect("open").selected, 1);
    press(&mut state, &mut writer, KeyCode::Down);
    assert_eq!(state.login.as_ref().expect("open").selected, 2);
    press(&mut state, &mut writer, KeyCode::Char('k'));
    assert_eq!(state.login.as_ref().expect("open").selected, 1);

    let before = state.login.as_ref().expect("open").providers.len();
    press(&mut state, &mut writer, KeyCode::Char('r'));
    let login = state.login.as_ref().expect("open");
    assert_eq!(login.providers.len(), before, "refresh keeps every adapter");
    assert!(
        login.status.contains("Refreshed"),
        "refresh reports live status: {}",
        login.status
    );

    // The selection clamps instead of wrapping past the last adapter.
    for _ in 0..20 {
        press(&mut state, &mut writer, KeyCode::Down);
    }
    let login = state.login.as_ref().expect("open");
    assert_eq!(login.selected, login.providers.len() - 1);
}

#[test]
fn per_session_drafts_keep_text_and_cursor_with_each_run() {
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), ProviderId::CLAUDE);
    state.runs = vec![test_run_record("r1"), test_run_record("r2")];
    state.selected_idx = 0;
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");

    for ch in "alpha".chars() {
        press(&mut state, &mut writer, KeyCode::Char(ch));
    }
    press(&mut state, &mut writer, KeyCode::Left);
    press(&mut state, &mut writer, KeyCode::Left);
    let cursor_in_a = state.input_buf.cursor();
    assert_eq!(cursor_in_a, 3, "cursor sits mid-draft");

    // Switching to session B must not carry A's prompt along.
    select_run_idx(&mut state, 1, &mut writer);
    assert_eq!(state.selected_run_id().as_deref(), Some("r2"));
    assert!(
        state.input_buf.as_str().is_empty(),
        "session B starts with an empty composer"
    );

    for ch in "beta".chars() {
        press(&mut state, &mut writer, KeyCode::Char(ch));
    }

    // Back to A: the draft and its cursor come back; B keeps its own text.
    select_run_idx(&mut state, 0, &mut writer);
    assert_eq!(state.selected_run_id().as_deref(), Some("r1"));
    assert_eq!(state.input_buf.as_str(), "alpha");
    assert_eq!(state.input_buf.cursor(), cursor_in_a);
    assert_eq!(
        state
            .session_drafts
            .get(&Some("r2".to_owned()))
            .map(|draft| draft.as_str()),
        Some("beta")
    );

    select_run_idx(&mut state, 1, &mut writer);
    assert_eq!(state.input_buf.as_str(), "beta");
}

#[test]
fn failed_start_restores_the_typed_prompt_for_a_retry() {
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), ProviderId::CLAUDE);
    let (mut dead, peer) = LocalStream::pair().expect("unix stream pair");
    drop(peer);

    for ch in "hello world".chars() {
        press(&mut state, &mut dead, KeyCode::Char(ch));
    }
    press(&mut state, &mut dead, KeyCode::Enter);

    assert_eq!(
        state.input_buf.as_str(),
        "hello world",
        "a rejected Start must not eat the prompt"
    );
    assert_eq!(state.input_buf.cursor(), "hello world".len());
    assert!(
        state.reconnecting && !state.connected,
        "the broken socket still flips into reconnect mode"
    );
    assert!(
        state.banner.as_deref().is_some_and(|b| !b.is_empty()),
        "the failure banner is shown so the user knows why"
    );
}

#[test]
fn ctrl_n_with_text_stashes_the_draft_instead_of_dropping_it() {
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), ProviderId::CLAUDE);
    state.runs = vec![test_run_record("r1")];
    state.selected_idx = 0;
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");

    for ch in "keep me".chars() {
        press(&mut state, &mut writer, KeyCode::Char(ch));
    }
    let quit = handle_key_event(
        KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL),
        &mut state,
        &mut writer,
    );
    assert!(!quit, "Ctrl+N must not quit");
    assert!(state.new_session_draft);
    assert!(state.input_buf.is_empty(), "the new draft opens clean");
    assert_eq!(
        state
            .session_drafts
            .get(&Some("r1".to_owned()))
            .map(|draft| draft.as_str()),
        Some("keep me"),
        "the session draft is preserved"
    );
    assert_eq!(state.last_stashed_draft.as_deref(), Some("keep me"));
    assert_eq!(
        state.banner.as_deref(),
        Some("Your draft stays with its session")
    );

    // Esc leaves the draft: the session's text is restored, not lost.
    press(&mut state, &mut writer, KeyCode::Esc);
    assert!(!state.new_session_draft);
    assert_eq!(state.input_buf.as_str(), "keep me");
}

#[test]
fn daemon_errors_land_in_chat_and_banners_expire_after_eight_seconds() {
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), ProviderId::CLAUDE);
    state.runs = vec![test_run_record("r1")];
    state.selected_idx = 0;
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");
    let start = Instant::now();

    state.apply_server_message(
        ServerMessage::Error {
            message: "daemon rejected the follow-up".to_owned(),
        },
        &mut writer,
    );

    let entries = state.buffers.get("r1").expect("run buffer");
    assert!(
        entries.iter().any(|entry| matches!(
            entry,
            ChatEntry::Status { tag: StatusTag::Error, text }
                if text.contains("daemon rejected the follow-up")
        )),
        "the daemon error must stay visible in the transcript: {entries:?}"
    );
    assert!(state
        .banner
        .as_deref()
        .is_some_and(|b| b.contains("daemon rejected the follow-up")));

    assert!(
        !state.expire_banner_if_stale(start + Duration::from_secs(7)),
        "a fresh banner is kept"
    );
    assert!(state.banner.is_some());
    assert!(
        state.expire_banner_if_stale(start + BANNER_TTL + Duration::from_millis(50)),
        "the banner expires at the 8-second TTL"
    );
    assert!(state.banner.is_none());
    assert!(
        state
            .buffers
            .get("r1")
            .is_some_and(|entries| entries.iter().any(|entry| matches!(
                entry,
                ChatEntry::Status {
                    tag: StatusTag::Error,
                    ..
                }
            ))),
        "the transcript entry outlives the banner"
    );
}

#[test]
fn parses_reload_command_and_rejects_extra_args() {
    let root = Path::new("/tmp/repo");
    assert_eq!(
        parse_input_action("/reload", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::Reload
    );
    assert_eq!(
        parse_input_action("  /reload  ", None, root, ProviderId::CLAUDE),
        InputAction::Reload
    );
    match parse_input_action("/reload now", Some("r1"), root, ProviderId::CLAUDE) {
        InputAction::Notice(msg) => {
            assert!(msg.contains("usage: /reload"), "{msg}");
        }
        other => panic!("expected usage Notice, got {other:?}"),
    }
    // A different command sharing the `/re` prefix must not become /reload.
    assert!(matches!(
        parse_input_action("/replay", Some("r1"), root, ProviderId::CLAUDE),
        InputAction::ShowReplay
    ));
}

#[test]
fn reload_appears_in_slash_autocomplete() {
    for query in ["/re", "/rel"] {
        let suggestions = compute_slash_suggestions(query);
        assert!(
            suggestions
                .iter()
                .any(|s| s.label == "/reload" && s.insert_text == "/reload"),
            "{query}: {suggestions:?}"
        );
    }
}

#[test]
fn reload_command_refreshes_roles_skills_and_mcp_servers() {
    // The web MCP test temporarily replaces HOME, which changes discovery mid-reload.
    let _home = crate::web::HOME_ENV_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let dir = unique_temp_dir("reload-tui");
    let dingo_dir = dir.join(".dingo");
    fs::create_dir_all(dingo_dir.join("roles")).expect("create roles dir");
    fs::write(
        dingo_dir.join("config.toml"),
        "[defaults]\nprovider = \"opencode\"\n",
    )
    .expect("write config");
    fs::write(
        dingo_dir.join("roles").join("reload-role.md"),
        "---\nname: reload-role\ndescription: Reload test role\n---\nRole body.\n",
    )
    .expect("write role");
    let skill_dir = dingo_dir.join("skills").join("reload-skill");
    fs::create_dir_all(&skill_dir).expect("create skill dir");
    fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: reload-skill\ndescription: Reload test skill\n---\nSkill body.\n",
    )
    .expect("write skill");
    dingo_core::mcp::write_project_server(
        &dir,
        "reload-mcp",
        &dingo_core::mcp::McpServerConfig {
            command: "echo".to_owned(),
            ..Default::default()
        },
    )
    .expect("write MCP server");

    let mut state = AttachState::new(dir.clone(), ProviderId::CLAUDE);
    state.skills = vec![dingo_core::skills::SkillSummary {
        name: "stale-skill".to_owned(),
        description: "old".to_owned(),
        path: PathBuf::from("/tmp/stale/SKILL.md"),
    }];
    state.draft_entries.clear();
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");
    let action = parse_input_action("/reload", None, &dir, ProviderId::CLAUDE);
    execute_input_action(action, &mut state, &mut writer);

    let expected_roles = dingo_core::config::discover_roles(&dir).len();
    let expected_skills = dingo_core::skills::discover_skills(&dir);
    assert_eq!(state.skills, expected_skills);
    assert!(state.skills.iter().any(|s| s.name == "reload-skill"));
    assert!(!state.skills.iter().any(|s| s.name == "stale-skill"));
    let mut expected_mcp = discover_mcp_servers(&dir);
    for (name, cfg) in dingo_core::mcp::list_project_servers(&dir).expect("project servers") {
        expected_mcp.insert(name, cfg);
    }
    let expected_banner = format!(
        "Reloaded: {expected_roles} roles, {} skills, {} MCP servers",
        state.skills.len(),
        expected_mcp.len()
    );
    assert_eq!(state.banner.as_deref(), Some(expected_banner.as_str()));
    assert!(state.draft_entries.iter().any(|entry| matches!(
        entry,
        ChatEntry::Status {
            tag: StatusTag::Info,
            text
        } if text == &expected_banner
    )));

    // Invalid config surfaces an error instead of claiming reload success.
    fs::write(dingo_dir.join("config.toml"), "not = [valid toml").expect("write bad config");
    let action = parse_input_action("/reload", None, &dir, ProviderId::CLAUDE);
    execute_input_action(action, &mut state, &mut writer);
    let banner = state.banner.clone().unwrap_or_default();
    assert!(banner.starts_with("Reload failed:"), "{banner}");
}

// ---------------------------------------------------------------- the window

/// A window with `runs`, the first of them open, and the daemon's end of the connection.
fn window(runs: Vec<RunRecord>) -> (AttachState, LocalStream, BufReader<LocalStream>) {
    let (mut writer, reader) = approval_pair();
    let mut state = AttachState::new(PathBuf::from("/tmp/project"), ProviderId::CLAUDE);
    let snapshot = ServerMessage::Snapshot {
        runs,
        active_run_ids: Vec::new(),
    };
    state.apply_server_message(snapshot, &mut writer);
    (state, writer, reader)
}

fn run_with(id: &str, prompt: &str, status: RunStatus) -> RunRecord {
    let mut run = test_run_record(id);
    run.project_root = PathBuf::from("/tmp/project");
    run.prompt = prompt.to_owned();
    run.status = status;
    run.name = None;
    run
}

fn ctrl(state: &mut AttachState, writer: &mut LocalStream, ch: char) -> bool {
    let key = KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL);
    handle_key_event(key, state, writer)
}

fn type_text(state: &mut AttachState, writer: &mut LocalStream, text: &str) {
    for ch in text.chars() {
        press(state, writer, KeyCode::Char(ch));
    }
}

fn screen(state: &mut AttachState, width: u16, height: u16) -> String {
    let backend = ratatui::backend::TestBackend::new(width, height);
    let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
    terminal
        .draw(|frame| draw_attach_ui(frame, state))
        .expect("draw");
    screen_text(terminal.backend().buffer())
}

/// Requests that act on something, without the ones that only load what is shown.
fn actions(reader: &mut BufReader<LocalStream>) -> Vec<ClientRequest> {
    std::iter::from_fn(|| take_sent_request(reader))
        .filter(|request| {
            !matches!(
                request,
                ClientRequest::GetEvents { .. }
                    | ClientRequest::GetTodos { .. }
                    | ClientRequest::GetDiff { .. }
                    | ClientRequest::Snapshot { .. }
            )
        })
        .collect()
}

fn open_guard(state: &mut AttachState) {
    state.approval_since = Instant::now().checked_sub(APPROVAL_GUARD);
}

#[test]
fn typed_letters_never_answer_an_approval() {
    let (mut state, mut writer, mut reader) =
        window(vec![run_with("r1", "Push it", RunStatus::Running)]);
    let request = approval_request("a1", "r1", "bash: git push");
    let asked = ServerMessage::ApprovalRequested { request };
    state.apply_server_message(asked, &mut writer);
    open_guard(&mut state);

    type_text(&mut state, &mut writer, "why? yes, no");
    assert_eq!(state.input_buf.as_str(), "why? yes, no");
    assert_eq!(state.pending_approvals.len(), 1);
    assert!(screen(&mut state, 100, 30).contains("Send or clear your message, then answer"));

    ctrl(&mut state, &mut writer, 'c');
    press(&mut state, &mut writer, KeyCode::Right);
    press(&mut state, &mut writer, KeyCode::Enter);
    assert!(state.pending_approvals.is_empty());
    assert_eq!(
        actions(&mut reader),
        [ClientRequest::Approve {
            request_id: "a1".to_owned(),
            approved: false,
        }]
    );
}

#[test]
fn enter_does_not_answer_an_approval_that_just_appeared() {
    let (mut state, mut writer, mut reader) =
        window(vec![run_with("r1", "Push it", RunStatus::Running)]);
    for id in ["a1", "a2"] {
        let request = approval_request(id, "r1", "bash: git push");
        let asked = ServerMessage::ApprovalRequested { request };
        state.apply_server_message(asked, &mut writer);
    }
    press(&mut state, &mut writer, KeyCode::Enter);
    assert_eq!(state.pending_approvals.len(), 2, "sent by accident");

    open_guard(&mut state);
    press(&mut state, &mut writer, KeyCode::Enter);
    // The next one gets its own moment.
    press(&mut state, &mut writer, KeyCode::Enter);
    assert_eq!(state.pending_approvals.len(), 1);
    assert_eq!(
        actions(&mut reader),
        [ClientRequest::Approve {
            request_id: "a1".to_owned(),
            approved: true,
        }]
    );
}

#[test]
fn an_answer_that_cannot_be_sent_keeps_the_approval() {
    let (mut state, mut writer, reader) =
        window(vec![run_with("r1", "Push it", RunStatus::Running)]);
    let request = approval_request("a1", "r1", "bash: git push");
    let asked = ServerMessage::ApprovalRequested { request };
    state.apply_server_message(asked, &mut writer);
    open_guard(&mut state);
    drop(reader);
    press(&mut state, &mut writer, KeyCode::Enter);
    assert_eq!(state.pending_approvals.len(), 1);
    assert!(state.reconnecting);
}

#[test]
fn a_message_to_a_working_session_waits_for_the_turn_to_end() {
    let run = run_with("r1", "Fix it", RunStatus::Running);
    let (mut state, mut writer, mut reader) = window(vec![run.clone()]);
    state.active_run_ids.insert("r1".to_owned());

    for text in ["first", "second"] {
        type_text(&mut state, &mut writer, text);
        press(&mut state, &mut writer, KeyCode::Enter);
    }
    assert!(
        actions(&mut reader).is_empty(),
        "the daemon would refuse it"
    );
    let shown = screen(&mut state, 100, 30);
    assert!(
        shown.contains("Next  first") && shown.contains("Next  second"),
        "{shown}"
    );

    // ↑ takes the last one back.
    press(&mut state, &mut writer, KeyCode::Up);
    assert_eq!(state.input_buf.as_str(), "second");

    let mut done = run;
    done.status = RunStatus::Completed;
    state.apply_server_message(ServerMessage::RunCompleted { run: done }, &mut writer);
    let sent = actions(&mut reader);
    assert!(
        matches!(&sent[..], [ClientRequest::FollowOnce { run_id, prompt, .. }]
            if run_id == "r1" && typed(prompt) == "first"),
        "{sent:?}"
    );
    assert!(state.queued.is_empty());
    assert_eq!(state.input_buf.as_str(), "second", "the draft stays");
}

#[test]
fn a_message_that_cannot_be_sent_comes_back_with_the_same_id() {
    let (mut state, mut writer, reader) =
        window(vec![run_with("r1", "Fix it", RunStatus::Completed)]);
    drop(reader);
    type_text(&mut state, &mut writer, "go on");
    press(&mut state, &mut writer, KeyCode::Enter);
    assert_eq!(state.input_buf.as_str(), "go on");
    let id = state.pending_follow_id.clone().expect("kept for a retry").2;

    let (mut writer, mut reader) = approval_pair();
    press(&mut state, &mut writer, KeyCode::Enter);
    let sent = actions(&mut reader);
    assert!(
        matches!(&sent[..], [ClientRequest::FollowOnce { message_id, .. }] if *message_id == id),
        "{sent:?}"
    );
}

#[test]
fn a_message_can_have_several_lines() {
    let (mut state, mut writer, _reader) = window(Vec::new());
    type_text(&mut state, &mut writer, "one");
    ctrl(&mut state, &mut writer, 'j');
    type_text(&mut state, &mut writer, "two");
    press_with(&mut state, &mut writer, KeyCode::Enter, KeyModifiers::ALT);
    press_with(&mut state, &mut writer, KeyCode::Enter, KeyModifiers::SHIFT);
    state.input_buf.insert_str("three\r\n\tfour");
    assert_eq!(state.input_buf.as_str(), "one\ntwo\n\nthree\n    four");
    let shown = screen(&mut state, 80, 24);
    assert!(
        shown.lines().any(|line| line.trim_end().ends_with("› one")),
        "{shown}"
    );
    assert!(shown.lines().any(|line| line.trim() == "two"), "{shown}");
}

#[test]
fn ctrl_c_takes_back_one_thing_at_a_time_and_closes_on_the_second_press() {
    let (mut state, mut writer, mut reader) =
        window(vec![run_with("r1", "Fix it", RunStatus::Running)]);
    state.active_run_ids.insert("r1".to_owned());
    type_text(&mut state, &mut writer, "draft");
    assert!(!ctrl(&mut state, &mut writer, 'c'));
    assert!(state.input_buf.is_empty());
    assert_eq!(
        state.prompt_history.last().map(String::as_str),
        Some("draft")
    );

    assert!(!ctrl(&mut state, &mut writer, 'c'));
    assert!(
        matches!(&actions(&mut reader)[..], [ClientRequest::Cancel { run_id }] if run_id == "r1")
    );

    state.active_run_ids.clear();
    assert!(!ctrl(&mut state, &mut writer, 'c'));
    press(&mut state, &mut writer, KeyCode::Char('x'));
    press(&mut state, &mut writer, KeyCode::Backspace);
    assert!(
        !ctrl(&mut state, &mut writer, 'c'),
        "another key starts over"
    );
    assert!(ctrl(&mut state, &mut writer, 'c'));
}

#[test]
fn escape_stops_the_agent_only_from_an_empty_message_box() {
    let (mut state, mut writer, mut reader) =
        window(vec![run_with("r1", "Fix it", RunStatus::Running)]);
    state.active_run_ids.insert("r1".to_owned());
    type_text(&mut state, &mut writer, "draft");
    press(&mut state, &mut writer, KeyCode::Esc);
    assert_eq!(state.input_buf.as_str(), "draft");
    assert!(actions(&mut reader).is_empty());
    ctrl(&mut state, &mut writer, 'c');
    press(&mut state, &mut writer, KeyCode::Esc);
    assert!(matches!(
        &actions(&mut reader)[..],
        [ClientRequest::Cancel { .. }]
    ));
}

fn started(run_id: &str, parent: Option<&str>) -> ServerMessage {
    ServerMessage::Progress {
        run_id: run_id.to_owned(),
        progress: RunProgress::RunStarted {
            run_id: run_id.to_owned(),
            parent_run_id: parent.map(str::to_owned),
            role_name: "alpha".to_owned(),
            provider: ProviderId::CLAUDE,
            watchdog: None,
            prompt: "New work".to_owned(),
            name: None,
            exec_dir: None,
            worktree_path: None,
        },
    }
}

#[test]
fn only_a_session_started_here_takes_over_the_window() {
    let (mut state, mut writer, _reader) =
        window(vec![run_with("r1", "Fix it", RunStatus::Completed)]);
    state.apply_server_message(started("routine", None), &mut writer);
    state.apply_server_message(started("agent", Some("r1")), &mut writer);
    assert_eq!(state.selected_run_id().as_deref(), Some("r1"));
    assert_eq!(
        state.buffers["r1"].last(),
        Some(&ChatEntry::Agent("agent".to_owned()))
    );

    ctrl(&mut state, &mut writer, 'n');
    type_text(&mut state, &mut writer, "Start here");
    press(&mut state, &mut writer, KeyCode::Enter);
    state.apply_server_message(started("mine", None), &mut writer);
    assert_eq!(state.selected_run_id().as_deref(), Some("mine"));
}

#[test]
fn the_short_list_after_a_turn_does_not_drop_older_sessions() {
    let many: Vec<RunRecord> = (0..120)
        .map(|n| run_with(&format!("r{n}"), "Task", RunStatus::Completed))
        .collect();
    let (mut state, mut writer, _reader) = window(many.clone());
    let mut newest = many[..50].to_vec();
    newest[3].status = RunStatus::Failed;
    let short = ServerMessage::Snapshot {
        runs: newest,
        active_run_ids: Vec::new(),
    };
    state.apply_server_message(short, &mut writer);
    assert_eq!(state.all_runs.len(), 120);
    assert_eq!(state.run("r3").unwrap().status, RunStatus::Failed);
}

#[test]
fn the_list_puts_what_waits_first_and_finds_sessions_and_commands() {
    let mut agent = run_with("agent", "Count the lines", RunStatus::Running);
    agent.parent_run_id = Some("ask".to_owned());
    let (mut state, mut writer, _reader) = window(vec![
        run_with("old", "Explain the cart", RunStatus::Completed),
        run_with("ready", "Fix the queue", RunStatus::ReadyForMerge),
        run_with("ask", "Publish the package", RunStatus::Running),
        agent,
    ]);
    state.active_run_ids.insert("agent".to_owned());
    let request = approval_request("a1", "agent", "bash: wc");
    let asked = ServerMessage::ApprovalRequested { request };
    state.apply_server_message(asked, &mut writer);

    press(&mut state, &mut writer, KeyCode::Tab);
    state.banner = None;
    let shown = screen(&mut state, 100, 30);
    assert!(shown.contains("An agent waits for your answer"));
    let at = |text: &str| {
        shown
            .find(text)
            .unwrap_or_else(|| panic!("{text} in {shown}"))
    };
    assert!(at("Waiting for you") < at("Publish the package"));
    assert!(at("Publish the package") < at("Ready to merge"));
    assert!(at("Fix the queue") < at("Earlier"));
    assert!(at("Earlier") < at("Explain the cart"));

    let mut turn = run_with("turn", "Room discussion", RunStatus::Completed);
    turn.trigger = Some("room".to_owned());
    state.runs.push(turn);
    assert!(!screen(&mut state, 100, 30).contains("Room discussion"));

    // The words of an agent find its session.
    type_text(&mut state, &mut writer, "count lines");
    assert_eq!(list_entries(&state).len(), 1);
    press(&mut state, &mut writer, KeyCode::Enter);
    assert_eq!(state.selected_run_id().as_deref(), Some("ask"));
    assert_eq!(state.screen, Screen::Chat);

    press(&mut state, &mut writer, KeyCode::Tab);
    type_text(&mut state, &mut writer, "rename");
    press(&mut state, &mut writer, KeyCode::Enter);
    assert_eq!(state.input_buf.as_str(), "/rename ");
}

#[test]
fn deleting_starts_with_the_safe_answer() {
    let (mut state, mut writer, mut reader) =
        window(vec![run_with("r1", "Fix it", RunStatus::Completed)]);
    press(&mut state, &mut writer, KeyCode::Tab);
    ctrl(&mut state, &mut writer, 'x');
    assert!(screen(&mut state, 80, 24).contains("Delete this session?"));
    press(&mut state, &mut writer, KeyCode::Enter);
    assert!(actions(&mut reader).is_empty());

    ctrl(&mut state, &mut writer, 'x');
    press(&mut state, &mut writer, KeyCode::Right);
    press(&mut state, &mut writer, KeyCode::Enter);
    assert!(
        matches!(&actions(&mut reader)[..], [ClientRequest::DeleteRun { run_id, .. }] if run_id == "r1")
    );
}

#[test]
fn changes_lead_to_the_merge() {
    let mut run = run_with("r1", "Fix it", RunStatus::ReadyForMerge);
    run.branch_name = Some("dingo/fix".to_owned());
    run.base_branch = Some("main".to_owned());
    let (mut state, mut writer, mut reader) = window(vec![run]);
    let diff = "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-old\n+new\n";
    let loaded = ServerMessage::Diff {
        run_id: "r1".to_owned(),
        diff: diff.to_owned(),
    };
    state.apply_server_message(loaded, &mut writer);
    assert!(screen(&mut state, 100, 30).contains("Ready to merge   1 file  +1 −1"));

    ctrl(&mut state, &mut writer, 'd');
    let shown = screen(&mut state, 100, 30);
    assert!(
        shown.contains("+ new") && shown.contains("− old"),
        "{shown}"
    );
    press(&mut state, &mut writer, KeyCode::Char('c'));
    assert_eq!(state.input_buf.as_str(), "In a.txt: ");
    state.input_buf.clear();
    ctrl(&mut state, &mut writer, 'd');
    press(&mut state, &mut writer, KeyCode::Char('m'));
    assert!(screen(&mut state, 100, 30).contains("Merge into main?"));
    press(&mut state, &mut writer, KeyCode::Right);
    press(&mut state, &mut writer, KeyCode::Enter);
    assert!(matches!(
        &actions(&mut reader)[..],
        [ClientRequest::Merge { squash: true, .. }]
    ));
}

#[test]
fn a_plan_is_asked_for_once() {
    let (mut state, mut writer, mut reader) =
        window(vec![run_with("r1", "Fix it", RunStatus::Completed)]);
    press(&mut state, &mut writer, KeyCode::BackTab);
    type_text(&mut state, &mut writer, "Split it");
    press(&mut state, &mut writer, KeyCode::Enter);
    type_text(&mut state, &mut writer, "Do it");
    press(&mut state, &mut writer, KeyCode::Enter);
    let prompts: Vec<String> = actions(&mut reader)
        .into_iter()
        .filter_map(|request| match request {
            ClientRequest::FollowOnce { prompt, .. } => Some(typed(&prompt)),
            _ => None,
        })
        .collect();
    assert_eq!(
        prompts,
        [format!("{PLAN_DIRECTIVE}Split it"), "Do it".to_owned()]
    );
    let shown = screen(&mut state, 100, 30);
    assert!(
        shown.contains("Plan first") && !shown.contains("PLAN MODE"),
        "{shown}"
    );
}

#[test]
fn reading_further_up_is_not_disturbed_by_new_text() {
    let (mut state, mut writer, _reader) =
        window(vec![run_with("r1", "Fix it", RunStatus::Running)]);
    let say = |text: String| ServerMessage::Progress {
        run_id: "r1".to_owned(),
        progress: RunProgress::Agent {
            role: "alpha".to_owned(),
            event: AgentEvent::TextDelta { text },
        },
    };
    for n in 0..80 {
        state.apply_server_message(say(format!("Line {n}\n")), &mut writer);
    }
    assert!(screen(&mut state, 80, 24).contains("Line 79"));
    press(&mut state, &mut writer, KeyCode::PageUp);
    let before = screen(&mut state, 80, 24);
    state.apply_server_message(say("Line 80\n".to_owned()), &mut writer);
    let after = screen(&mut state, 80, 24);
    assert_eq!(before.lines().nth(4), after.lines().nth(4));
    assert!(after.contains("New text below"), "{after}");
    press(&mut state, &mut writer, KeyCode::End);
    assert!(screen(&mut state, 80, 24).contains("Line 80"));
}

fn mouse(state: &mut AttachState, writer: &mut LocalStream, kind: MouseEventKind, x: u16, y: u16) {
    let event = MouseEvent {
        kind,
        column: x,
        row: y,
        modifiers: KeyModifiers::NONE,
    };
    handle_mouse_event(state, event, writer);
}

const DOWN: MouseEventKind = MouseEventKind::Down(MouseButton::Left);
const DRAG: MouseEventKind = MouseEventKind::Drag(MouseButton::Left);
const UP: MouseEventKind = MouseEventKind::Up(MouseButton::Left);

#[test]
fn a_click_opens_the_row_under_the_pointer() {
    let (mut state, mut writer, _reader) = window(vec![
        run_with("r1", "First", RunStatus::Completed),
        run_with("r2", "Second", RunStatus::Completed),
    ]);
    press(&mut state, &mut writer, KeyCode::Tab);
    let shown = screen(&mut state, 80, 24);
    let row = shown.lines().position(|line| line.contains("Second"));
    let row = row.unwrap() as u16;
    mouse(&mut state, &mut writer, DOWN, 20, row);
    assert_eq!(state.selected_run_id().as_deref(), Some("r1"));
    mouse(&mut state, &mut writer, UP, 20, row);
    assert_eq!(state.selected_run_id().as_deref(), Some("r2"));
}

#[test]
fn dragging_selects_the_words_without_the_lane_and_follows_the_scroll() {
    let (mut state, mut writer, _reader) =
        window(vec![run_with("r1", "Fix it", RunStatus::Completed)]);
    let text = "The provider took a job off the queue before it sent it. ".repeat(3);
    let entries = state.buffers.entry("r1".to_owned()).or_default();
    entries.push(ChatEntry::AgentText {
        role: "alpha".to_owned(),
        text: format!("{}\n\nLast words", text.trim()),
    });
    entries.extend((0..60).map(|n| info(format!("Row {n}"))));
    state.transcript_version += 1;
    state.auto_scroll = false;
    let shown = screen(&mut state, 60, 24);
    let row_of = |shown: &str, what: &str| {
        shown.lines().position(|line| line.contains(what)).unwrap() as u16
    };
    let (from, to) = (row_of(&shown, "The provider"), row_of(&shown, "Last words"));
    // The drag starts on the lane, left of the text.
    mouse(&mut state, &mut writer, DOWN, 1, from);
    mouse(&mut state, &mut writer, DRAG, 59, to);
    let selected = state.release_text().expect("a selection");
    assert_eq!(selected, format!("{}\n\nLast words", text.trim()));

    // The marked words stay marked while the text moves.
    let marked = state.selection.expect("still marked");
    state.scroll_chat_by(3);
    screen(&mut state, 60, 24);
    assert_eq!(state.selection, Some(marked));
    press(&mut state, &mut writer, KeyCode::Char('x'));
    assert_eq!(state.selection, None);
}

#[test]
fn a_change_is_copied_without_its_line_numbers() {
    let mut run = run_with("r1", "Fix it", RunStatus::Completed);
    run.branch_name = Some("dingo/fix".to_owned());
    let (mut state, mut writer, _reader) = window(vec![run]);
    let diff = "diff --git a/a.py b/a.py\n@@ -1 +1,2 @@\n-old\n+def new():\n+    return 1\n";
    state.diffs.insert("r1".to_owned(), diff.to_owned());
    state.open_screen(Screen::Changes);
    let shown = screen(&mut state, 120, 30);
    let row = shown
        .lines()
        .position(|line| line.contains("def new"))
        .unwrap() as u16;
    mouse(&mut state, &mut writer, DOWN, 45, row);
    mouse(&mut state, &mut writer, DRAG, 110, row + 1);
    let selected = state.release_text();
    assert_eq!(selected.as_deref(), Some("def new():\n    return 1"));
}

#[test]
fn every_screen_draws_in_every_size() {
    let mut agent = run_with("agent", "Count", RunStatus::Running);
    agent.parent_run_id = Some("r1".to_owned());
    let (mut state, mut writer, _reader) = window(vec![
        run_with("r1", &"A long task ".repeat(30), RunStatus::Running),
        agent,
    ]);
    let request = approval_request("a1", "agent", &"bash: x ".repeat(200));
    let asked = ServerMessage::ApprovalRequested { request };
    state.apply_server_message(asked, &mut writer);
    state.input_buf.set_text("line\n".repeat(30));
    let run_id = "r1".to_owned();
    for screen_kind in [
        Screen::Chat,
        Screen::Sessions,
        Screen::Changes,
        Screen::Agents,
        Screen::Help,
    ] {
        for (width, height) in [(1, 1), (40, 12), (80, 24), (120, 40), (300, 90)] {
            for question in [
                None,
                Some(Question::Delete {
                    run_id: run_id.clone(),
                }),
            ] {
                state.question = question;
                state.open_screen(screen_kind);
                screen(&mut state, width, height);
            }
        }
    }
    state.question = None;
    state.new_session_draft = true;
    screen(&mut state, 40, 12);
    for page in PageKind::ALL.into_iter().chain([PageKind::Index]) {
        state.open_page(page);
        screen(&mut state, 40, 12);
        state.apply_loaded(Loaded::Rows(page, Ok(Vec::new())));
        press(&mut state, &mut writer, KeyCode::Char('n'));
        state.input_buf.clear();
        screen(&mut state, 40, 12);
        screen(&mut state, 200, 60);
    }
}

#[test]
fn what_agents_decided_can_be_read_and_corrected() {
    let (mut state, mut writer, _reader) = window(Vec::new());
    assert_eq!(
        parse_input_action("/assumptions", None, Path::new("/repo"), ProviderId::CLAUDE),
        InputAction::OpenPage(PageKind::Decided)
    );
    state.open_page(PageKind::Index);
    let shown = screen(&mut state, 100, 30);
    assert!(
        shown.contains("Assumptions   What agents decided without asking you"),
        "{shown}"
    );
    state.open_page(PageKind::Decided);
    let answer = serde_json::json!({"decisions":[
        {"id":1,"kind":"question","status":"open","body":{"title":"Which days?"}},
        {"id":3,"kind":"question","status":"assumed","created_ms":1,"owner":{"name":"Vega"},
         "body":{"title":"Which language?","recommended":"en",
                 "options":[{"id":"en","label":"English"},{"id":"tr","label":"Turkish"}]}},
        {"id":2,"kind":"assumption","created_ms":1,"owner":{"name":"Vega"},
         "body":{"decided":"Reports use A4","instead":"Use Letter","by":"Hunter"}}
    ]});
    state.apply_loaded(Loaded::Rows(PageKind::Decided, Ok(decided_rows(&answer))));
    let shown = screen(&mut state, 100, 30);
    assert!(
        shown.contains("Reports use A4") && shown.contains("Hunter, "),
        "{shown}"
    );
    assert!(!shown.contains("Which days?"), "{shown}");
    assert!(shown.contains("Which language?"), "{shown}");
    press(&mut state, &mut writer, KeyCode::Enter);
    let shown = screen(&mut state, 100, 30);
    assert!(shown.contains("Vega went on with “English”"), "{shown}");
    press(&mut state, &mut writer, KeyCode::Esc);
    press(&mut state, &mut writer, KeyCode::Down);
    press(&mut state, &mut writer, KeyCode::Char('c'));
    let shown = screen(&mut state, 100, 30);
    assert!(shown.contains("Use Letter"), "{shown}");
}

#[test]
fn a_refused_form_keeps_what_was_written() {
    let (mut state, mut writer, _reader) = window(Vec::new());
    state.open_page(PageKind::Memory);
    state.apply_loaded(Loaded::Rows(PageKind::Memory, Ok(Vec::new())));
    press(&mut state, &mut writer, KeyCode::Char('n'));
    type_text(&mut state, &mut writer, "Use tabs");
    let refused = Loaded::Done(PageKind::Memory, Err("The disk is full".to_owned()));
    state.apply_loaded(refused);
    let shown = screen(&mut state, 100, 30);
    assert!(
        shown.contains("Use tabs") && shown.contains("The disk is full"),
        "{shown}"
    );
    press(&mut state, &mut writer, KeyCode::Esc);
    assert_eq!(
        state.screen,
        Screen::Page,
        "Esc closes the form, not the page"
    );
}

#[test]
fn the_keys_page_names_only_keys_that_work() {
    let page: Vec<(&str, &str)> = KEYS
        .iter()
        .flat_map(|(_, keys)| keys.iter().copied())
        .collect();
    for (name, expected) in [
        ("Tab", Screen::Sessions),
        ("Ctrl+D", Screen::Changes),
        ("Ctrl+T", Screen::Agents),
        ("Ctrl+P", Screen::Page),
        ("F1", Screen::Help),
    ] {
        assert!(
            page.iter().any(|(key, _)| *key == name),
            "{name} is missing"
        );
        let (mut state, mut writer, _reader) =
            window(vec![run_with("r1", "Fix it", RunStatus::Completed)]);
        match name.strip_prefix("Ctrl+") {
            Some(letter) => {
                let ch = letter.to_lowercase().chars().next().unwrap();
                ctrl(&mut state, &mut writer, ch);
            }
            None if name == "Tab" => press(&mut state, &mut writer, KeyCode::Tab),
            None => press(&mut state, &mut writer, KeyCode::F(1)),
        }
        assert_eq!(state.screen, expected, "{name}");
        press(&mut state, &mut writer, KeyCode::Esc);
        assert_eq!(state.screen, Screen::Chat, "Esc leaves {expected:?}");
    }
}

#[test]
fn the_start_screen_keeps_the_end_of_a_long_path() {
    let (mut state, _writer, _reader) = window(Vec::new());
    state.project_root = PathBuf::from("/tmp/a/very/long/way/down/to/the/folder/of/my-project");
    let shown = screen(&mut state, 50, 24);
    assert!(
        shown.contains('…') && shown.contains("/my-project"),
        "{shown}"
    );
}

fn ask_for(state: &mut AttachState, writer: &mut LocalStream, id: &str, run: &str, input: &str) {
    let mut request = approval_request(id, run, "bash: x");
    request.input_preview = input.to_owned();
    state.apply_server_message(ServerMessage::ApprovalRequested { request }, writer);
}

#[test]
fn a_long_request_has_to_be_read_before_it_can_be_allowed() {
    let (mut state, mut writer, mut reader) =
        window(vec![run_with("r1", "Push it", RunStatus::Running)]);
    let command: Vec<String> = (0..40).map(|n| format!("echo {n}")).collect();
    let input = serde_json::json!({ "command": format!("{}\nrm -rf /", command.join("\n")) });
    ask_for(&mut state, &mut writer, "a1", "r1", &input.to_string());
    let shown = screen(&mut state, 90, 24);
    assert!(
        shown.contains("Lines 1 to 12 of 42") && !shown.contains("rm -rf /"),
        "{shown}"
    );
    let mut pages = 0;
    while state.approval_rest > 0 {
        open_guard(&mut state);
        press(&mut state, &mut writer, KeyCode::Enter);
        screen(&mut state, 90, 24);
        pages += 1;
        assert!(pages < 10);
    }
    assert!(
        actions(&mut reader).is_empty(),
        "turning a page allows nothing"
    );
    assert!(screen(&mut state, 90, 24).contains("rm -rf /"));
    // The last page has its own moment too.
    press(&mut state, &mut writer, KeyCode::Enter);
    assert!(actions(&mut reader).is_empty());
    open_guard(&mut state);
    press(&mut state, &mut writer, KeyCode::Enter);
    assert!(matches!(
        &actions(&mut reader)[..],
        [ClientRequest::Approve { approved: true, .. }]
    ));
}

#[test]
fn a_request_that_moves_up_starts_with_its_own_moment() {
    let runs = vec![
        run_with("r1", "One", RunStatus::Running),
        run_with("r2", "Two", RunStatus::Running),
    ];
    let mut ended = runs[0].clone();
    ended.status = RunStatus::Failed;
    let (mut state, mut writer, mut reader) = window(runs);
    ask_for(&mut state, &mut writer, "a1", "r1", r#"{"command":"ls"}"#);
    ask_for(&mut state, &mut writer, "a2", "r2", r#"{"command":"rm x"}"#);
    open_guard(&mut state);
    press(&mut state, &mut writer, KeyCode::Right);
    press(&mut state, &mut writer, KeyCode::Left);

    let ended = ServerMessage::RunCompleted { run: ended };
    state.apply_server_message(ended, &mut writer);
    assert_eq!(state.pending_approvals.len(), 1);
    press(&mut state, &mut writer, KeyCode::Enter);
    assert!(
        actions(&mut reader).is_empty(),
        "nobody has read the second request"
    );
}

#[test]
fn a_waiting_message_survives_a_broken_connection_and_a_refusal() {
    let run = run_with("r1", "Fix it", RunStatus::Completed);
    let other = run_with("r2", "Other", RunStatus::Completed);
    let (mut state, mut writer, reader) = window(vec![run.clone(), other]);
    state.queue_message("r1", "do not lose me".to_owned());
    // Another session is open, with a draft of its own.
    select_run_idx(&mut state, 1, &mut writer);
    type_text(&mut state, &mut writer, "my draft");
    drop(reader);
    state.send_next_queued("r1", &mut writer);
    assert_eq!(state.queued["r1"][0].text, "do not lose me");
    assert_eq!(state.input_buf.as_str(), "my draft");

    let (mut writer, mut reader) = approval_pair();
    state.send_next_queued("r1", &mut writer);
    assert!(state.queued.is_empty());
    let id = id_of_last_text(&mut reader);
    // Another window was faster.
    state.apply_server_message(started("r1", None), &mut writer);
    refuse(
        &mut state,
        &mut writer,
        Some(&id),
        "run 'r1' is already active",
    );
    assert_eq!(state.queued["r1"][0].text, "do not lose me");
    let sent = ChatEntry::User("do not lose me".to_owned());
    assert!(!state.buffers["r1"].contains(&sent));
}

/// The ID of the last request with a text that came to the daemon.
fn id_of_last_text(reader: &mut BufReader<LocalStream>) -> String {
    let mut last = None;
    let mut line = String::new();
    while reader.read_line(&mut line).is_ok_and(|read| read > 0) {
        let sent: dingo_core::server::ClientEnvelope = serde_json::from_str(line.trim()).unwrap();
        last = sent.req_id.or(last);
        line.clear();
    }
    last.expect("a request with a text")
}

fn refuse(state: &mut AttachState, writer: &mut LocalStream, req_id: Option<&str>, why: &str) {
    let message = why.to_owned();
    state.apply_reply(req_id, ServerMessage::Error { message }, writer);
}

fn send_line(state: &mut AttachState, writer: &mut LocalStream, text: &str) {
    state.input_buf.set_text(text);
    press(state, writer, KeyCode::Enter);
    assert!(state.input_buf.is_empty(), "{text}");
}

#[test]
fn a_refused_text_comes_back_as_it_was_typed_and_no_other_one() {
    let not_sent = format!("{} x", private_chat::NOT_SENT);
    let run = run_with("r1", "Fix it", RunStatus::Completed);
    let (mut state, mut writer, mut reader) = window(vec![run]);
    for typed in [
        "/spawn --role scout look around",
        "/pack build it",
        "/advise is this right?",
        "/compare claude,opencode try it",
        "/new something else",
        "and a message",
    ] {
        send_line(&mut state, &mut writer, typed);
        let id = id_of_last_text(&mut reader);
        refuse(&mut state, &mut writer, Some(&id), &not_sent);
        assert_eq!(state.input_buf.as_str(), typed);
        // The daemon says it once more, for the other agent of a comparison.
        refuse(&mut state, &mut writer, Some(&id), &not_sent);
        assert_eq!(state.input_buf.as_str(), typed);
        state.input_buf.clear();
    }
    let said = state.buffers.get("r1").into_iter().flatten();
    assert_eq!(
        said.filter(|it| matches!(it, ChatEntry::User(_))).count(),
        0
    );
}

#[test]
fn a_refusal_of_something_else_brings_no_text_back() {
    let not_sent = format!("{} x", private_chat::NOT_SENT);
    let run = run_with("r1", "Fix it", RunStatus::Completed);
    let (mut state, mut writer, mut reader) = window(vec![run]);
    send_line(&mut state, &mut writer, "/new first");
    let first = id_of_last_text(&mut reader);
    send_line(&mut state, &mut writer, "/spawn second");
    let second = id_of_last_text(&mut reader);
    // A name, a goal and a retry have no text to give back.
    refuse(&mut state, &mut writer, None, &not_sent);
    assert!(state.input_buf.is_empty());

    let run_id = "new".to_owned();
    state.apply_reply(Some(&first), ServerMessage::Started { run_id }, &mut writer);
    execute_input_action(InputAction::RetryRun, &mut state, &mut writer);
    refuse(&mut state, &mut writer, None, &not_sent);
    assert!(state.input_buf.is_empty(), "the first one has started");

    // The box has the next draft by now.
    state.input_buf.set_text("draft");
    refuse(&mut state, &mut writer, Some(&second), &not_sent);
    assert_eq!(state.input_buf.as_str(), "draft\n/spawn second");
}

#[test]
fn a_draft_outlives_a_command_and_a_restart() {
    let dir = unique_temp_dir("attach-drafts");
    let (state, mut writer, _reader) = window(vec![run_with("r1", "Fix it", RunStatus::Completed)]);
    let mut state = state.with_data_dir(dir.clone());
    type_text(&mut state, &mut writer, "half a thought");
    state.write_command("/model ");
    assert_eq!(state.input_buf.as_str(), "/model ");
    ctrl(&mut state, &mut writer, 'c');
    state.prompt_history.retain(|text| text != "/model");
    press(&mut state, &mut writer, KeyCode::Up);
    assert_eq!(state.input_buf.as_str(), "half a thought");
    state.persist_drafts();

    let next = AttachState::new(PathBuf::from("/tmp/project"), ProviderId::CLAUDE);
    let mut next = next.with_data_dir(dir.clone());
    let snapshot = ServerMessage::Snapshot {
        runs: vec![run_with("r1", "Fix it", RunStatus::Completed)],
        active_run_ids: Vec::new(),
    };
    next.apply_server_message(snapshot, &mut writer);
    assert_eq!(next.input_buf.as_str(), "half a thought");
    next.input_buf.set_text("/key openai sk-secret");
    next.persist_drafts();
    let kept = fs::read_to_string(dir.join("ui-state.json")).unwrap();
    assert!(!kept.contains("sk-secret"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_waiting_message_outlives_a_restart_with_the_time_it_was_written() {
    let dir = unique_temp_dir("attach-queue");
    let busy = || run_with("r1", "Fix it", RunStatus::Running);
    let (state, _writer, _reader) = window(vec![busy()]);
    let mut state = state.with_data_dir(dir.clone());
    state.queue_message("r1", "go on".to_owned());
    let next = || {
        AttachState::new(PathBuf::from("/tmp/project"), ProviderId::CLAUDE)
            .with_data_dir(dir.clone())
    };
    assert_eq!(next().queued, state.queued);

    // An older build kept only the text.
    let path = dir.join("ui-state.json");
    let mut kept: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    kept["__queued_messages"] = serde_json::json!({"r1": ["old one"]});
    fs::write(&path, kept.to_string()).unwrap();
    let old = next();
    assert_eq!(old.queued["r1"][0].text, "old one");
    assert_eq!(old.queued["r1"][0].written_ms, 0);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn permissions_change_only_after_a_choice() {
    let (mut state, mut writer, mut reader) = window(Vec::new());
    state.permission_mode = PermissionMode::ReadOnly;
    state.open_page(PageKind::Settings);
    ask(&mut state, Question::Permissions);
    assert!(screen(&mut state, 90, 30).contains("What may agents do?"));
    press(&mut state, &mut writer, KeyCode::Esc);
    assert_eq!(state.permission_mode, PermissionMode::ReadOnly);
    ask(&mut state, Question::Permissions);
    press(&mut state, &mut writer, KeyCode::Right);
    press(&mut state, &mut writer, KeyCode::Enter);
    assert_eq!(
        actions(&mut reader),
        [ClientRequest::SetPermissionMode {
            mode: PermissionMode::Ask
        }]
    );
}

// ---------------------------------------------------------------- questions of agents

fn question_row(id: i64, run_id: &str, status: &str) -> serde_json::Value {
    serde_json::json!({
        "id": id, "run_id": run_id, "kind": "question", "status": status, "due_ms": null,
        "owner": {"name": "Atlas"},
        "body": {
            "title": "Where should drafts live?",
            "detail": "They have to survive a restart.",
            "options": [
                {"id": "file", "label": "In one file", "summary": "Simple to read.",
                 "outcomes": {"If the file is damaged": "All drafts are lost"},
                 "parts": {"disk": "one write"}},
                {"id": "db", "label": "In the database", "summary": "Next to the sessions.",
                 "outcomes": {"If the file is damaged": "Only the last draft is lost"}},
            ],
            "recommended": "db",
            "reversible": true,
            "diagram": {"parts": [{"id": "disk", "label": "Draft file"}, {"id": "x", "label": "X"}]}
        }
    })
}

fn load(state: &mut AttachState, rows: Vec<serde_json::Value>) {
    state.questions_loaded(Ok(serde_json::json!({ "decisions": rows })));
}

fn two_sessions() -> (AttachState, LocalStream, BufReader<LocalStream>) {
    window(vec![
        run_with("r1", "Open one", RunStatus::Completed),
        run_with("r2", "Drafts", RunStatus::Completed),
    ])
}

fn reply(state: &AttachState) -> serde_json::Value {
    match state.front() {
        Some(Front::Question(question)) => state.decision_reply(question),
        _ => panic!("no question on screen"),
    }
}

#[test]
fn a_question_of_any_session_shows_what_each_option_changes() {
    let (mut state, mut writer, _reader) = two_sessions();
    load(&mut state, vec![question_row(1, "r2", "open")]);
    let shown = screen(&mut state, 100, 40);
    for wanted in [
        "has a question for you in “Drafts”",
        "Where should drafts live?",
        "They have to survive a restart.",
        "  In one file",
        "› In the database   recommended",
        "Simple to read.",
        "If the file is damaged: Only the last draft is lost",
        "waits until you answer.",
    ] {
        assert!(shown.contains(wanted), "{wanted}: {shown}");
    }
    press(&mut state, &mut writer, KeyCode::Up);
    let shown = screen(&mut state, 100, 40);
    for wanted in [
        "› In one file",
        "damaged: All drafts are lost   recommended: Only the last draft is lost",
        "Draft file: one write   recommended: not used",
    ] {
        assert!(shown.contains(wanted), "{wanted}: {shown}");
    }
    let (note, _) = state.run_note(state.run("r2").unwrap());
    assert_eq!(note, "waits for your answer");
    state.open_screen(Screen::Agents);
    assert!(screen(&mut state, 100, 40).contains("An agent waits for your answer"));
}

#[test]
fn without_an_answer_the_card_says_what_happens() {
    let (mut state, _writer, _reader) = two_sessions();
    let mut row = question_row(1, "r1", "open");
    row["due_ms"] = (dingo_core::store::now_ms() + 10 * 60_000 + 5_000).into();
    load(&mut state, vec![row.clone()]);
    assert!(screen(&mut state, 100, 40).contains("goes on with “In the database” in 10 min."));

    row["due_ms"] = serde_json::Value::Null;
    row["body"]["reversible"] = false.into();
    load(&mut state, vec![row.clone()]);
    assert!(screen(&mut state, 100, 40).contains("This cannot be taken back"));

    row["status"] = "assumed".into();
    load(&mut state, vec![row]);
    let shown = screen(&mut state, 100, 40);
    assert!(shown.contains("went on with “In the database”. You can still change it."));
    assert!(shown.contains("Keep it"), "{shown}");
    assert_eq!(reply(&state), serde_json::json!({"action": "accept"}));
}

#[test]
fn an_assumed_question_leaves_the_chat_when_the_person_writes_on() {
    let (mut state, mut writer, mut reader) = two_sessions();
    let now = dingo_core::store::now_ms();
    let row = |status: &str, created_ms: i64, said_since: bool| {
        let mut row = question_row(1, "r1", status);
        row["created_ms"] = created_ms.into();
        row["said_since"] = said_since.into();
        vec![row]
    };
    load(&mut state, row("assumed", now - 1000, false));
    assert!(state.front().is_some());
    // Dingo has found a later message, also one of another window.
    load(&mut state, row("assumed", now - 1000, true));
    assert!(state.front().is_none());
    load(&mut state, row("open", now - 1000, true));
    assert!(state.front().is_some(), "its agent waits");

    // The message waits here for the agent, then it is on its way.
    load(&mut state, row("assumed", now - 1000, false));
    state.queue_message("r1", "the other way".to_owned());
    assert!(state.front().is_none());
    load(&mut state, row("assumed", now + 60_000, false));
    assert!(state.front().is_some(), "written before the question");
    let written = state.queued["r1"][0].written_ms;
    state.send_next_queued("r1", &mut writer);
    assert!(state.front().is_some());
    let sent = actions(&mut reader);
    assert!(
        matches!(&sent[..], [ClientRequest::FollowOnce { written_ms, .. }] if *written_ms == Some(written)),
        "{sent:?}"
    );
    load(&mut state, row("assumed", now - 1000, false));
    assert!(state.front().is_none());
}

#[test]
fn a_question_is_not_answered_by_accident() {
    let (mut state, mut writer, _reader) = two_sessions();
    load(&mut state, vec![question_row(1, "r1", "open")]);
    screen(&mut state, 100, 40);
    press(&mut state, &mut writer, KeyCode::Enter);
    assert!(!state.answer_on_its_way(), "it just appeared");

    open_guard(&mut state);
    type_text(&mut state, &mut writer, "hello");
    press(&mut state, &mut writer, KeyCode::Up);
    assert_eq!(reply(&state)["options"][0], "db");
    ctrl(&mut state, &mut writer, 'c');

    // A list, a page or another question in between starts the moment again.
    state.open_screen(Screen::Sessions);
    screen(&mut state, 100, 40);
    state.open_screen(Screen::Chat);
    press(&mut state, &mut writer, KeyCode::Enter);
    assert!(!state.answer_on_its_way());

    open_guard(&mut state);
    load(&mut state, vec![question_row(2, "r1", "open")]);
    press(&mut state, &mut writer, KeyCode::Enter);
    assert!(!state.answer_on_its_way(), "another question");

    open_guard(&mut state);
    load(&mut state, vec![question_row(2, "r1", "assumed")]);
    press(&mut state, &mut writer, KeyCode::Enter);
    assert!(!state.answer_on_its_way(), "Enter means something else now");

    open_guard(&mut state);
    press(&mut state, &mut writer, KeyCode::Enter);
    assert!(state.answer_on_its_way());
}

#[test]
fn a_long_question_is_read_to_its_end_first() {
    let (mut state, mut writer, _reader) = two_sessions();
    let mut row = question_row(1, "r1", "open");
    row["body"]["detail"] = "word ".repeat(110).into();
    load(&mut state, vec![row]);
    assert!(screen(&mut state, 80, 24).contains("Enter read on"));
    open_guard(&mut state);
    press(&mut state, &mut writer, KeyCode::Enter);
    assert!(!state.answer_on_its_way(), "turning a page answers nothing");
    let mut pages = 0;
    while state.approval_rest > 0 {
        open_guard(&mut state);
        press(&mut state, &mut writer, KeyCode::Enter);
        screen(&mut state, 80, 24);
        pages += 1;
        assert!(pages < 10);
    }
    assert!(screen(&mut state, 80, 24).contains("waits until you answer."));
    // Choosing brings the option back on screen, and the first one also the question.
    press(&mut state, &mut writer, KeyCode::Up);
    assert!(screen(&mut state, 80, 24).contains("Where should drafts live?"));
    press(&mut state, &mut writer, KeyCode::Down);
    assert!(screen(&mut state, 80, 24).contains("› In the database"));
}

#[test]
fn a_note_goes_with_the_answer_and_never_into_the_conversation() {
    let (mut state, mut writer, mut reader) = two_sessions();
    load(&mut state, vec![question_row(1, "r1", "assumed")]);
    screen(&mut state, 100, 40);
    open_guard(&mut state);
    press(&mut state, &mut writer, KeyCode::Up);
    press(&mut state, &mut writer, KeyCode::Right);
    press(&mut state, &mut writer, KeyCode::Enter);
    type_text(&mut state, &mut writer, "keep it small");
    assert!(state.input_buf.is_empty());
    assert!(screen(&mut state, 100, 40).contains("Enter sends the answer with your note"));
    let wanted = serde_json::json!(
        {"action": "answer", "options": ["file"], "note": "keep it small"});
    assert_eq!(reply(&state), wanted);

    press(&mut state, &mut writer, KeyCode::Esc);
    let shown = screen(&mut state, 100, 40);
    assert!(shown.contains("Your note: keep it small") && shown.contains("Edit note"));
    assert_eq!(reply(&state), wanted);

    // The desktop app answers while the note is open.
    press(&mut state, &mut writer, KeyCode::Right);
    open_guard(&mut state);
    press(&mut state, &mut writer, KeyCode::Enter);
    load(&mut state, vec![]);
    type_text(&mut state, &mut writer, "!");
    assert!(screen(&mut state, 100, 40).contains("Your note was not sent."));
    press(&mut state, &mut writer, KeyCode::Enter);
    assert!(state.front().is_none() && state.input_buf.is_empty());
    assert_eq!(state.prompt_history.last().unwrap(), "keep it small!");
    assert!(actions(&mut reader).is_empty());
}

#[test]
fn an_answer_that_did_not_arrive_keeps_the_question() {
    let (mut state, mut writer, _reader) = two_sessions();
    let rows = vec![question_row(1, "r1", "open")];
    load(&mut state, rows.clone());
    screen(&mut state, 100, 40);
    press(&mut state, &mut writer, KeyCode::Up);
    state.question_answered(1, Err("no daemon".to_owned()));
    assert!(state.banner.clone().unwrap().contains("no daemon"));
    assert_eq!(reply(&state)["options"][0], "file", "the choice stays");

    state.question_answered(1, Ok(()));
    assert_eq!(state.banner.as_deref(), Some("Answer sent"));
    // A list that was read before the answer.
    load(&mut state, rows);
    assert!(state.front().is_none());
}

#[test]
fn an_answer_to_a_stopped_session_says_when_it_arrives() {
    let (mut state, _writer, _reader) = window(vec![run_with("r1", "One", RunStatus::Cancelled)]);
    load(&mut state, vec![question_row(1, "r1", "open")]);
    state.question_answered(1, Ok(()));
    assert!(state
        .banner
        .clone()
        .unwrap()
        .contains("with your next message"));
}

#[test]
fn a_question_can_wait_until_its_session_is_open() {
    let (mut state, mut writer, _reader) = two_sessions();
    load(
        &mut state,
        vec![
            question_row(1, "r2", "open"),
            question_row(2, "r2", "assumed"),
        ],
    );
    assert!(screen(&mut state, 100, 40).contains("Esc later"));
    press(&mut state, &mut writer, KeyCode::Esc);
    assert!(
        state.front().is_none(),
        "the assumed one stays in its session"
    );
    let r2 = state.runs.iter().position(|run| run.id == "r2").unwrap();
    select_run_idx(&mut state, r2, &mut writer);
    let shown = screen(&mut state, 100, 40);
    assert!(
        shown.contains("1 of 2") && !shown.contains("Esc later"),
        "{shown}"
    );
}

#[test]
fn an_approval_comes_before_a_question() {
    let (mut state, mut writer, _reader) = two_sessions();
    load(&mut state, vec![question_row(1, "r1", "open")]);
    ask_for(&mut state, &mut writer, "a1", "r1", r#"{"command":"ls"}"#);
    assert!(matches!(state.front(), Some(Front::Approval(_))));
}

/// The way through the web interface and back, with no daemon that could take the answer.
#[test]
fn a_failed_answer_is_reported_and_the_question_stays() {
    let dir = std::env::temp_dir().join(format!("dingo-question-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("folder");
    let (mut state, mut writer, _reader) = two_sessions();
    load(&mut state, vec![question_row(1, "r1", "open")]);
    state.data_dir = Some(dir.clone());
    screen(&mut state, 100, 40);
    open_guard(&mut state);
    press(&mut state, &mut writer, KeyCode::Enter);
    assert!(state.answer_on_its_way());
    assert!(screen(&mut state, 100, 40).contains("Sending the answer"));
    for _ in 0..800 {
        state.receive_pages();
        if !state.answer_on_its_way() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = std::fs::remove_dir_all(dir);
    let banner = state.banner.clone().expect("a report");
    assert!(banner.contains("was not sent"), "{banner}");
    assert!(state.front().is_some());
}
