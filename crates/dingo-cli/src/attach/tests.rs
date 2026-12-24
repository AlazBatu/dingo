use super::*;
use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

#[test]
fn parse_input_routes_commands_and_follow_ups() {
    let root = Path::new("/tmp/repo");
    assert_eq!(
        parse_input_action("   ", Some("r1"), root, CliKind::OpenCode),
        InputAction::Ignore
    );
    assert_eq!(
        parse_input_action("/diff", Some("r1"), root, CliKind::OpenCode),
        InputAction::ToggleDiff
    );
    assert_eq!(
        parse_input_action("/merge", Some("r1"), root, CliKind::OpenCode),
        InputAction::ConfirmMerge { squash: false }
    );
    assert_eq!(
        parse_input_action("/merge squash", Some("r1"), root, CliKind::OpenCode),
        InputAction::ConfirmMerge { squash: true }
    );
    assert_eq!(
        parse_input_action("/merge-queue squash", Some("r1"), root, CliKind::OpenCode),
        InputAction::MergeQueue { squash: true }
    );
    assert_eq!(
        parse_input_action("/rewind", Some("r1"), root, CliKind::OpenCode),
        InputAction::RewindList {
            run_id: "r1".to_owned(),
        }
    );
    assert_eq!(
        parse_input_action("/rewind list", Some("r1"), root, CliKind::OpenCode),
        InputAction::RewindList {
            run_id: "r1".to_owned(),
        }
    );
    assert!(matches!(
        parse_input_action("/rewind", None, root, CliKind::OpenCode),
        InputAction::Notice(_)
    ));
    assert_eq!(
        parse_input_action("/rewind 2", Some("r1"), root, CliKind::OpenCode),
        InputAction::Rewind {
            run_id: "r1".to_owned(),
            steps: 2,
        }
    );
    assert!(
        parse_input_action(
            "/model worker claude claude-opus-5-5",
            Some("r1"),
            root,
            CliKind::OpenCode
        ) == InputAction::SetRoleModel {
            role: "hunter".to_owned(),
            worker: Some(CliKind::Claude),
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
                CliKind::OpenCode
            ),
            InputAction::SetRoleModel {
                role: expected.to_owned(),
                worker: Some(CliKind::Claude),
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
            CliKind::OpenCode
        ),
        InputAction::Compare {
            workers: vec![CliKind::Claude, CliKind::OpenCode],
            prompt: "fix bug".to_owned(),
        }
    );
    assert_eq!(
        parse_input_action("/filter", Some("r1"), root, CliKind::OpenCode),
        InputAction::CycleFilter
    );
    assert_eq!(
        parse_input_action("/quit", Some("r1"), root, CliKind::OpenCode),
        InputAction::Quit
    );
    assert_eq!(
        parse_input_action("/alpha claude", Some("r1"), root, CliKind::OpenCode),
        InputAction::SetWorker(CliKind::Claude)
    );
    assert_eq!(
        parse_input_action("/worker claude", Some("r1"), root, CliKind::OpenCode),
        InputAction::SetWorker(CliKind::Claude)
    );
    assert_eq!(
        parse_input_action("/new add tests", Some("r1"), root, CliKind::OpenCode),
        InputAction::Start {
            project_root: root.to_path_buf(),
            prompt: "add tests".to_owned(),
            worker: CliKind::OpenCode,
            parent_run_id: None,
            role_name: "alpha".to_owned(),
            no_review: true,
        }
    );
    assert_eq!(
        parse_input_action("/spawn build helper", Some("r1"), root, CliKind::OpenCode),
        InputAction::Spawn {
            parent_run_id: Some("r1".to_owned()),
            project_root: root.to_path_buf(),
            prompt: "build helper".to_owned(),
            worker: CliKind::OpenCode,
            role_name: "hunter".to_owned(),
        }
    );
    assert_eq!(
        parse_input_action(
            "/spawn --role designer refine button",
            Some("r1"),
            root,
            CliKind::Claude
        ),
        InputAction::Spawn {
            parent_run_id: Some("r1".to_owned()),
            project_root: root.to_path_buf(),
            prompt: "refine button".to_owned(),
            worker: CliKind::Claude,
            role_name: "designer".to_owned(),
        }
    );
    assert_eq!(
        parse_input_action(
            "/spawn --role Hunter build helper",
            Some("r1"),
            root,
            CliKind::OpenCode
        ),
        InputAction::Spawn {
            parent_run_id: Some("r1".to_owned()),
            project_root: root.to_path_buf(),
            prompt: "build helper".to_owned(),
            worker: CliKind::OpenCode,
            role_name: "hunter".to_owned(),
        }
    );
    assert_eq!(
        parse_input_action(
            "/spawn --role=Scout plan helper",
            Some("r1"),
            root,
            CliKind::OpenCode
        ),
        InputAction::Spawn {
            parent_run_id: Some("r1".to_owned()),
            project_root: root.to_path_buf(),
            prompt: "plan helper".to_owned(),
            worker: CliKind::OpenCode,
            role_name: "scout".to_owned(),
        }
    );
    assert_eq!(
        parse_input_action("/roles", Some("r1"), root, CliKind::OpenCode),
        InputAction::ListRoles
    );
    assert_eq!(
        parse_input_action("/fork", Some("r1"), root, CliKind::OpenCode),
        InputAction::Fork {
            run_id: "r1".to_owned(),
        }
    );
    assert_eq!(
        parse_input_action("/search auth bug", Some("r1"), root, CliKind::OpenCode),
        InputAction::Search {
            query: "auth bug".to_owned(),
        }
    );
    assert_eq!(
        parse_input_action("/compact", Some("r1"), root, CliKind::OpenCode),
        InputAction::Compact {
            run_id: "r1".to_owned(),
        }
    );
    assert_eq!(
        parse_input_action("/skills", Some("r1"), root, CliKind::OpenCode),
        InputAction::ListSkills
    );
    assert_eq!(
        parse_input_action("/skill debugging", Some("r1"), root, CliKind::OpenCode),
        InputAction::ShowSkill {
            name: "debugging".to_owned(),
        }
    );
    assert_eq!(
        parse_input_action("add edge case", Some("r1"), root, CliKind::OpenCode),
        InputAction::Follow {
            run_id: "r1".to_owned(),
            prompt: "add edge case".to_owned(),
            draft: FollowDraft::Chat,
        }
    );
    assert_eq!(
        parse_input_action("first task", None, root, CliKind::Claude),
        InputAction::Start {
            project_root: root.to_path_buf(),
            prompt: "first task".to_owned(),
            worker: CliKind::Claude,
            parent_run_id: None,
            role_name: "alpha".to_owned(),
            no_review: true,
        }
    );
}

#[test]
fn session_tree_nests_children_below_parent_and_guards_cycles() {
    fn mk_run(id: &str, parent: Option<&str>) -> RunRecord {
        RunRecord {
            routing: None,
            bot_id: None,
            bot_revision_id: None,
            project_id: None,
            trigger: None,
            id: id.to_owned(),
            project_root: PathBuf::from("/tmp/repo"),
            parent_run_id: parent.map(str::to_owned),
            role_name: if parent.is_some() {
                "worker".to_owned()
            } else {
                "orchestrator".to_owned()
            },
            prompt: id.to_owned(),
            worker: CliKind::Claude,
            reviewer: None,
            status: RunStatus::Running,
            merge_policy: dingo_core::workspace::MergePolicy::ManualApproval,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            session_id: None,
            compacted_context: None,
            context_used: None,
            created_at_ms: 0,
            updated_at_ms: 0,
            summary: None,
            error: None,
            worktree_path: None,
            branch_name: None,
            base_branch: None,
            name: Some(format!("N-{id}")),
        }
    }

    let runs = vec![
        mk_run("c1", Some("p1")),
        mk_run("p2", None),
        mk_run("p1", None),
        mk_run("gc1", Some("c1")),
        mk_run("cyc_a", Some("cyc_b")),
        mk_run("cyc_b", Some("cyc_a")),
    ];
    let tree = build_session_tree(&runs);
    let mapped: Vec<(&str, usize)> = tree
        .iter()
        .map(|r| (runs[r.run_idx].id.as_str(), r.depth))
        .collect();
    assert_eq!(
        mapped,
        vec![
            ("p2", 0),
            ("p1", 0),
            ("c1", 1),
            ("gc1", 2),
            ("cyc_a", 0),
            ("cyc_b", 1),
        ]
    );
}

#[test]
fn consecutive_system_notices_stay_on_separate_lines() {
    let mut entries = Vec::new();
    for text in ["[warning] one", "[warning] two"] {
        let text = text.to_owned();
        push_agent_event(&mut entries, "system", &AgentEvent::TextDelta { text });
    }
    let shown: Vec<String> = render_chat_entries(&entries, RoleFilter::All)
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(shown, ["  • [warning] one", "  • [warning] two"]);
}

#[test]
fn consecutive_text_deltas_merge_into_single_flowing_entry() {
    let mut entries = Vec::new();
    push_agent_event(
        &mut entries,
        "worker",
        &AgentEvent::TextDelta {
            text: "Hello ".to_owned(),
        },
    );
    push_agent_event(
        &mut entries,
        "worker",
        &AgentEvent::TextDelta {
            text: "world!\nSecond line.".to_owned(),
        },
    );
    push_agent_event(
        &mut entries,
        "worker",
        &AgentEvent::Completed {
            summary: Some("Hello world!\nSecond line.".to_owned()),
        },
    );

    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0],
        ChatEntry::AgentText {
            role: "worker".to_owned(),
            text: "Hello world!\nSecond line.".to_owned(),
        }
    );
}

#[test]
fn role_filter_cycles_and_matches_chat_entries() {
    let worker_msg = ChatEntry::AgentText {
        role: "worker".to_owned(),
        text: "hi".to_owned(),
    };
    let reviewer_msg = ChatEntry::AgentText {
        role: "reviewer".to_owned(),
        text: "ok".to_owned(),
    };
    let verify_msg = ChatEntry::Verify {
        command: "cargo test".to_owned(),
        exit_code: 0,
        passed: true,
    };

    let f = RoleFilter::All;
    assert!(f.matches(&worker_msg));
    assert!(f.matches(&reviewer_msg));
    assert!(f.matches(&verify_msg));
    assert_eq!(f.label(), "All");

    let f = f.next();
    assert_eq!(f, RoleFilter::Worker);
    assert_eq!(f.label(), "Hunter");
    assert!(f.matches(&worker_msg));
    assert!(!f.matches(&reviewer_msg));
    assert!(!f.matches(&verify_msg));

    let f = f.next();
    assert_eq!(f, RoleFilter::Reviewer);
    assert_eq!(f.label(), "Watchdog");
    assert!(f.matches(&reviewer_msg));
    assert!(!f.matches(&worker_msg));

    let f = f.next();
    assert_eq!(f, RoleFilter::Verify);
    assert_eq!(f.label(), "Verify");
    assert!(f.matches(&verify_msg));
    assert!(!f.matches(&worker_msg));
    assert_eq!(f.next(), RoleFilter::All);
}

#[test]
fn parses_plan_and_cancel_commands() {
    let root = Path::new("/tmp/repo");
    assert_eq!(
        parse_input_action("/plan design auth", Some("r1"), root, CliKind::Claude),
        InputAction::Start {
            project_root: root.to_path_buf(),
            prompt: "design auth".to_owned(),
            worker: CliKind::Claude,
            parent_run_id: None,
            role_name: "scout".to_owned(),
            no_review: true,
        }
    );
    assert_eq!(
        parse_input_action("/cancel", Some("r1"), root, CliKind::Claude),
        InputAction::Cancel {
            run_id: "r1".to_owned(),
        }
    );
    assert!(matches!(
        parse_input_action("/cancel", None, root, CliKind::Claude),
        InputAction::Notice(_)
    ));
    assert_eq!(
        parse_input_action("/mcp", Some("r1"), root, CliKind::Claude),
        InputAction::ListMcp
    );
    assert_eq!(
        parse_input_action("/mode ask", Some("r1"), root, CliKind::Claude),
        InputAction::SetPermissionMode(PermissionMode::Ask)
    );
    assert_eq!(
        parse_input_action("/mode read-only", Some("r1"), root, CliKind::Claude),
        InputAction::SetPermissionMode(PermissionMode::ReadOnly)
    );
    assert_eq!(
        parse_input_action("/rename Valkyrie", Some("r1"), root, CliKind::Claude),
        InputAction::Rename {
            run_id: "r1".to_owned(),
            name: "Valkyrie".to_owned(),
        }
    );
    assert_eq!(
        parse_input_action("/map", Some("r1"), root, CliKind::Claude),
        InputAction::ToggleSubagentPane
    );
    assert_eq!(
        parse_input_action("/sidebar", Some("r1"), root, CliKind::Claude),
        InputAction::ToggleSidebar
    );
    assert_eq!(
        parse_input_action("/workflows", Some("r1"), root, CliKind::Claude),
        InputAction::ListWorkflows
    );
    assert_eq!(
        parse_input_action(
            "/workflow egm build auth",
            Some("r1"),
            root,
            CliKind::Claude
        ),
        InputAction::RunWorkflow {
            workflow_name: Some("egm".to_owned()),
            task: "build auth".to_owned(),
        }
    );
    assert_eq!(
        parse_input_action("/workflow build auth", Some("r1"), root, CliKind::Claude),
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
        parse_input_action("/mcp", Some("r1"), root, CliKind::Claude),
        InputAction::ListMcp
    );
    assert_eq!(
        parse_input_action("/mcp list", Some("r1"), root, CliKind::Claude),
        InputAction::ListMcp
    );
    assert_eq!(
        parse_input_action("/mcp enable docs", Some("r1"), root, CliKind::Claude),
        InputAction::McpEnable {
            name: "docs".to_owned()
        }
    );
    assert_eq!(
        parse_input_action("/mcp disable docs", Some("r1"), root, CliKind::Claude),
        InputAction::McpDisable {
            name: "docs".to_owned()
        }
    );
    assert_eq!(
        parse_input_action("/mcp test docs", Some("r1"), root, CliKind::Claude),
        InputAction::McpTest {
            name: "docs".to_owned()
        }
    );
    assert_eq!(
        parse_input_action("/mcp remove docs", Some("r1"), root, CliKind::Claude),
        InputAction::McpRemove {
            name: "docs".to_owned()
        }
    );
    assert_eq!(
        parse_input_action(
            "/mcp add docs npx -y @modelcontextprotocol/server-filesystem /tmp",
            Some("r1"),
            root,
            CliKind::Claude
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
        match parse_input_action(bad, Some("r1"), root, CliKind::Claude) {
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
    let mut state = AttachState::new(dir.clone(), CliKind::Claude).with_data_dir(data_dir.clone());
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");
    let run = |state: &mut AttachState, writer: &mut LocalStream, line: &str| -> Option<String> {
        let action = parse_input_action(line, None, &dir, CliKind::Claude);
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

fn graph_run(
    id: &str,
    name: &str,
    role: &str,
    parent: Option<&str>,
    status: RunStatus,
) -> RunRecord {
    RunRecord {
        routing: None,
        bot_id: None,
        bot_revision_id: None,
        project_id: None,
        trigger: None,
        id: id.to_owned(),
        project_root: PathBuf::from("/tmp/repo"),
        parent_run_id: parent.map(str::to_owned),
        role_name: role.to_owned(),
        prompt: format!("task for {name}"),
        worker: CliKind::ClaudeOauth,
        reviewer: None,
        status,
        merge_policy: dingo_core::workspace::MergePolicy::ManualApproval,
        input_tokens: 0,
        output_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        session_id: None,
        compacted_context: None,
        context_used: None,
        created_at_ms: 0,
        updated_at_ms: 0,
        summary: None,
        error: None,
        worktree_path: None,
        branch_name: None,
        base_branch: None,
        name: Some(name.to_owned()),
    }
}

fn assert_lines_fit(lines: &[Line<'static>], width: usize) {
    use unicode_width::UnicodeWidthStr;
    for line in lines {
        let text = line.to_string();
        let actual = UnicodeWidthStr::width(text.as_str());
        assert!(
            actual <= width,
            "line width {actual} exceeds {width}: {text:?}"
        );
    }
}

#[test]
fn collects_and_renders_2d_subagent_graph_with_live_activity() {
    let runs = vec![
        graph_run(
            "root-1",
            "Atlas",
            "orchestrator",
            None,
            RunStatus::Completed,
        ),
        graph_run(
            "child-1",
            "Kestrel",
            "planner",
            Some("root-1"),
            RunStatus::Completed,
        ),
        graph_run(
            "child-2",
            "Zephyr",
            "worker",
            Some("root-1"),
            RunStatus::Running,
        ),
    ];
    let (root_idx, desc) = collect_root_and_descendants(&runs, 1).expect("root & desc");
    assert_eq!(root_idx, 0);
    assert_eq!(desc, vec![(1, 1), (2, 1)]);

    let active = HashSet::from(["child-2".to_owned()]);
    let activity = HashMap::from([("child-2".to_owned(), "edit".to_owned())]);
    let rendered = render_subagent_graph(&runs, &active, &activity, root_idx, &desc, 1, 0, 80);
    assert_lines_fit(&rendered, 80);
    let text: Vec<String> = rendered.iter().map(|l| l.to_string()).collect();
    let joined = text.join("\n");
    assert!(joined.contains("Atlas"), "{joined}");
    assert!(joined.contains(" · Alpha"), "{joined}");
    assert!(joined.contains("Kestrel"), "{joined}");
    assert!(joined.contains(" · Scout"), "{joined}");
    assert!(joined.contains("Zephyr"), "{joined}");
    assert!(joined.contains(" · Hunter"), "{joined}");
    assert!(joined.contains("[edit]"), "{joined}");
    assert!(joined.contains("task for Zephyr"), "{joined}");
    assert!(joined.contains("claude-oauth"), "{joined}");
    assert!(joined.contains("▶ "), "{joined}");
    assert!(
        rendered
            .iter()
            .any(|line| line_text(line).contains("Zephyr") && line_text(line).contains('┃')),
        "selected card must use the thick border"
    );
}

#[test]
fn agent_map_respects_narrow_and_wide_width_without_overflow() {
    let mut root = graph_run("root", "Atlas", "orchestrator", None, RunStatus::Running);
    root.branch_name = Some("main/agent-map".to_owned());
    let mut child = graph_run(
        "child",
        "LongSubagentCallsignName",
        "worker",
        Some("root"),
        RunStatus::Running,
    );
    child.prompt =
        "refactor the colored terminal agent map renderer so every card fits narrow panes cleanly"
            .to_owned();
    child.branch_name = Some("feature/agent-map".to_owned());
    child.routing = Some(dingo_core::config::RoleModelConfig {
        worker: Some(CliKind::OpenCode),
        model: Some("deepseek-v4.1".to_owned()),
        effort: None,
    });
    let mut sibling = graph_run(
        "sibling",
        "Kestrel",
        "reviewer",
        Some("root"),
        RunStatus::Completed,
    );
    sibling.branch_name = Some("review/kestrel".to_owned());

    let runs = vec![root, child, sibling];
    let (root_idx, desc) = collect_root_and_descendants(&runs, 0).expect("root & desc");
    let active = HashSet::from(["child".to_owned()]);
    let activity = HashMap::from([("child".to_owned(), "read".to_owned())]);

    for width in [28usize, 36, 40, 80] {
        let rendered =
            render_subagent_graph(&runs, &active, &activity, root_idx, &desc, 0, 0, width);
        assert_lines_fit(&rendered, width);
        assert!(!rendered.is_empty());
    }
    let narrow = render_subagent_graph(&runs, &active, &activity, root_idx, &desc, 0, 0, 28);
    let narrow_text = narrow.iter().map(line_text).collect::<Vec<_>>().join("\n");
    assert!(
        narrow_text.contains('…') || narrow_text.contains("..."),
        "narrow cards must truncate with an ellipsis: {narrow_text}"
    );
    let wide = render_subagent_graph(&runs, &active, &activity, root_idx, &desc, 0, 0, 80);
    let wide_text = wide.iter().map(line_text).collect::<Vec<_>>().join("\n");
    assert!(
        wide_text.contains("feature/agent-map"),
        "wide cards show the branch name: {wide_text}"
    );
    assert!(
        wide_text.contains("opencode/deepseek-v4.1"),
        "wide cards show the worker/model label: {wide_text}"
    );
}

#[test]
fn agent_map_selection_highlights_accent_border_and_marker() {
    let runs = vec![
        graph_run("root", "Atlas", "orchestrator", None, RunStatus::Running),
        graph_run(
            "c1",
            "Kestrel",
            "planner",
            Some("root"),
            RunStatus::Completed,
        ),
        graph_run("c2", "Zephyr", "worker", Some("root"), RunStatus::Running),
    ];
    let (root_idx, desc) = collect_root_and_descendants(&runs, 0).expect("root & desc");
    let active = HashSet::from(["c2".to_owned()]);
    let activity = HashMap::new();

    let first = render_subagent_graph(&runs, &active, &activity, root_idx, &desc, 0, 0, 64);
    let second = render_subagent_graph(&runs, &active, &activity, root_idx, &desc, 1, 0, 64);
    assert_ne!(first, second, "changing selection must redraw the cards");

    let title_idx = |lines: &[Line<'static>], name: &str| -> usize {
        lines
            .iter()
            .position(|line| {
                let text = line_text(line);
                text.contains(name) && (text.contains('│') || text.contains('┃'))
            })
            .unwrap_or_else(|| panic!("missing card row for {name}"))
    };

    let kestrel_first_idx = title_idx(&first, "Kestrel");
    let kestrel_second_idx = title_idx(&second, "Kestrel");
    let kestrel_first_top = &first[kestrel_first_idx - 1];
    let kestrel_second_top = &second[kestrel_second_idx - 1];
    assert!(
        line_text(kestrel_first_top).contains("▶ ")
            && !line_text(kestrel_second_top).contains("▶ "),
        "only the selected card carries the marker"
    );
    let zephyr_second_idx = title_idx(&second, "Zephyr");
    assert!(line_text(&second[zephyr_second_idx - 1]).contains("▶ "));
    assert!(
        line_text(&first[kestrel_first_idx]).contains('┃')
            && line_text(&second[kestrel_second_idx]).contains('│'),
        "selected card switches to the thick border"
    );
    assert!(
        first[kestrel_first_idx].spans.iter().any(|span| {
            span.content.contains('┃')
                && span.style.fg == Some(theme::accent())
                && span.style.add_modifier.contains(Modifier::BOLD)
        }),
        "selected card border must use the accent color and bold"
    );
    let zephyr_first_idx = title_idx(&first, "Zephyr");
    assert!(
        line_text(kestrel_first_top).contains('┏')
            && !line_text(&first[zephyr_first_idx - 1]).contains('┏'),
        "first render highlights only Kestrel"
    );
    assert!(
        line_text(kestrel_second_top).contains('╭')
            && line_text(&second[zephyr_second_idx - 1]).contains('┏'),
        "second render highlights only Zephyr"
    );
}

#[test]
fn agent_map_uses_role_accent_and_status_colors() {
    let mut runs = vec![
        graph_run("root", "Atlas", "orchestrator", None, RunStatus::Running),
        graph_run(
            "c1",
            "Kestrel",
            "planner",
            Some("root"),
            RunStatus::ReadyForMerge,
        ),
        graph_run("c2", "Zephyr", "worker", Some("root"), RunStatus::Failed),
        graph_run("c3", "Watch", "reviewer", Some("root"), RunStatus::Running),
    ];
    runs[1].branch_name = Some("feature/plan".to_owned());
    runs[3].routing = Some(dingo_core::config::RoleModelConfig {
        worker: Some(CliKind::OpenCode),
        model: Some("gpt-5".to_owned()),
        effort: None,
    });
    let (root_idx, desc) = collect_root_and_descendants(&runs, 0).expect("root & desc");
    let active = HashSet::from(["c3".to_owned()]);
    let activity = HashMap::from([("c3".to_owned(), "review".to_owned())]);
    let rendered = render_subagent_graph(&runs, &active, &activity, root_idx, &desc, 0, 0, 80);
    assert_lines_fit(&rendered, 80);

    let all_spans: Vec<&Span<'static>> = rendered.iter().flat_map(|line| &line.spans).collect();
    let has_span = |needle: &str, color: Color, bold: bool| {
        all_spans.iter().any(|span| {
            span.content.contains(needle)
                && span.style.fg == Some(color)
                && span.style.add_modifier.contains(Modifier::BOLD) == bold
        })
    };
    assert!(
        has_span("✓ ", Color::Green, true),
        "merge-ready status glyph"
    );
    assert!(has_span("✗ ", Color::Red, true), "failed status glyph");
    assert!(has_span("● ", Color::Yellow, true), "active status glyph");
    assert!(has_span("[review]", Color::Yellow, true), "activity badge");
    assert!(
        has_span(" · Scout", Color::Cyan, true),
        "planner role display name and color"
    );
    assert!(
        has_span(" · Hunter", Color::LightBlue, true),
        "worker role display name and color"
    );
    assert!(
        has_span(" · Watchdog", Color::Magenta, true),
        "reviewer role display name and color"
    );
    assert!(
        has_span(" · Alpha", role_accent("orchestrator"), true),
        "orchestrator role display name and color"
    );
    assert!(
        has_span("feature/plan", role_accent("planner"), false)
            || all_spans
                .iter()
                .any(|span| span.content.contains("branch:feature/plan")),
        "branch label is rendered"
    );
    let joined = rendered
        .iter()
        .map(line_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined.contains("opencode/gpt-5"), "{joined}");
    assert!(joined.contains("branch:feature/plan"), "{joined}");
}

#[test]
fn agent_map_empty_state_keeps_sleeping_pup_and_fits_narrow_width() {
    let runs = vec![graph_run(
        "root",
        "Atlas",
        "orchestrator",
        None,
        RunStatus::Completed,
    )];
    let (root_idx, desc) = collect_root_and_descendants(&runs, 0).expect("root");
    assert!(desc.is_empty());

    for width in [28usize, 80] {
        let rendered = render_subagent_graph(
            &runs,
            &HashSet::new(),
            &HashMap::new(),
            root_idx,
            &desc,
            0,
            0,
            width,
        );
        assert_lines_fit(&rendered, width);
        let joined = rendered
            .iter()
            .map(line_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("Atlas"), "{joined}");
        assert!(joined.contains("No subagents running"), "{joined}");
        assert!(joined.contains("/spawn"), "{joined}");
        assert!(
            joined.contains("⠤") || joined.contains('⡤'),
            "sleeping pup mascot must be visible: {joined}"
        );
        assert!(!joined.contains('▶'), "no selectable node in empty state");
    }
    assert!(
        render_subagent_graph(&[], &HashSet::new(), &HashMap::new(), 0, &[], 0, 0, 40).is_empty()
    );
}

#[test]
fn agent_map_draws_branch_connectors_for_descendant_depths() {
    let runs = vec![
        graph_run("root", "Atlas", "orchestrator", None, RunStatus::Running),
        graph_run(
            "c1",
            "Kestrel",
            "planner",
            Some("root"),
            RunStatus::Completed,
        ),
        graph_run("gc", "Griffin", "worker", Some("c1"), RunStatus::Running),
        graph_run(
            "c2",
            "Zephyr",
            "reviewer",
            Some("root"),
            RunStatus::Completed,
        ),
    ];
    let (root_idx, desc) = collect_root_and_descendants(&runs, 0).expect("root & desc");
    assert_eq!(desc, vec![(1, 1), (2, 2), (3, 1)]);
    let active = HashSet::from(["gc".to_owned()]);
    let rendered =
        render_subagent_graph(&runs, &active, &HashMap::new(), root_idx, &desc, 0, 0, 64);
    assert_lines_fit(&rendered, 64);
    let joined = rendered
        .iter()
        .map(line_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined.contains("◆ "), "root marker: {joined}");
    let title_idx = |name: &str| -> usize {
        rendered
            .iter()
            .position(|line| {
                let text = line_text(line);
                text.contains(name) && (text.contains('│') || text.contains('┃'))
            })
            .unwrap_or_else(|| panic!("missing title row for {name}"))
    };
    let child_idx = title_idx("Kestrel");
    let grandchild_idx = title_idx("Griffin");
    let sibling_idx = title_idx("Zephyr");
    let child_top = line_text(&rendered[child_idx - 1]);
    let grandchild_top = line_text(&rendered[grandchild_idx - 1]);
    let sibling_top = line_text(&rendered[sibling_idx - 1]);
    assert!(
        child_top.contains("├─ "),
        "first child continues: {child_top}"
    );
    assert!(
        grandchild_top.contains("│  └─ "),
        "grandchild keeps ancestor lane and closes its branch: {grandchild_top}"
    );
    assert!(
        sibling_top.contains("└─ "),
        "last child closes: {sibling_top}"
    );
    assert!(
        line_text(&rendered[grandchild_idx])
            .find("Griffin")
            .unwrap()
            > line_text(&rendered[child_idx]).find("Kestrel").unwrap(),
        "deeper depth is indented further right"
    );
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
        parse_input_action("/help", Some("r1"), root, CliKind::Claude),
        InputAction::ShowHelp
    );
    assert_eq!(
        parse_input_action("/todos", Some("r1"), root, CliKind::Claude),
        InputAction::ListTodos
    );
    assert!(matches!(
        parse_input_action("/goal", Some("r1"), root, CliKind::Claude),
        InputAction::Notice(msg) if msg.contains("usage: /goal")
    ));
    assert_eq!(
        parse_input_action(
            "/goal --max-iter 5 --verify \"cargo test\" finish auth",
            Some("r1"),
            root,
            CliKind::Claude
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
            CliKind::Claude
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
            CliKind::Claude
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
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), CliKind::Claude);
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
        parse_input_action("/memory", Some("r1"), root, CliKind::Claude),
        InputAction::ListMemory { query: None }
    );
    assert_eq!(
        parse_input_action("/memory oauth pkce", Some("r1"), root, CliKind::Claude),
        InputAction::ListMemory {
            query: Some("oauth pkce".to_owned())
        }
    );
    assert_eq!(
        parse_input_action(
            "/remember Never bypass permissions",
            Some("r1"),
            root,
            CliKind::Claude
        ),
        InputAction::Remember {
            note: "Never bypass permissions".to_owned()
        }
    );
    assert_eq!(
        parse_input_action("/handoff", Some("r1"), root, CliKind::Claude),
        InputAction::Handoff
    );
    assert_eq!(
        parse_input_action("/docs check", Some("r1"), root, CliKind::Claude),
        InputAction::DocsCheck
    );
    assert_eq!(
        parse_input_action("/docs resolve", Some("r1"), root, CliKind::Claude),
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
            CliKind::Claude
        ),
        InputAction::SetRoleModel {
            role: "alpha".to_owned(),
            worker: Some(CliKind::Antigravity),
            model: Some("gemini-3.8-flash-tiered".to_owned()),
        }
    );
    assert_eq!(
        parse_input_action("/model gemini", Some("r1"), root, CliKind::Claude),
        InputAction::SetRoleModel {
            role: "alpha".to_owned(),
            worker: Some(CliKind::Antigravity),
            model: None,
        }
    );
    assert_eq!(
        parse_input_action(
            "/model worker gemini gemini-3-pro-high",
            Some("r1"),
            root,
            CliKind::Claude
        ),
        InputAction::SetRoleModel {
            role: "hunter".to_owned(),
            worker: Some(CliKind::Antigravity),
            model: Some("gemini-3-pro-high".to_owned()),
        }
    );
}

#[test]
fn new_session_draft_waits_and_shows_target_model() {
    let root = Path::new("/tmp/repo");
    assert_eq!(
        parse_input_action("/new", Some("r1"), root, CliKind::OpenCode),
        InputAction::NewDraft
    );

    let mut state = AttachState::new(root.to_path_buf(), CliKind::OpenCode);
    state.input_buf.set_text("leftover");
    state.open_new_session_draft();
    assert!(state.new_session_draft);
    assert!(state.input_buf.is_empty());
    assert_eq!(state.focus, FocusPane::Chat);
    assert_eq!(state.new_session_target_label(), "opencode");

    state.role_models.insert(
        "orchestrator".to_owned(),
        (Some(CliKind::Agy), Some("gemini-4-neon-high".to_owned())),
    );
    assert_eq!(state.new_session_target_label(), "agy/gemini-4-neon-high");

    // In a draft the first plain message starts a session, not a follow-up.
    assert!(matches!(
        parse_input_action("hello", None, root, CliKind::Agy),
        InputAction::Start { .. }
    ));
}

#[test]
fn bare_model_and_worker_open_backend_list_and_enter_accepts() {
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

    assert!(root_cmds[0].description.contains("Alpha"));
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

    let role_models = compute_slash_suggestions("/model worker gemini ");
    assert!(role_models
        .iter()
        .any(|s| s.insert_text == "/model worker gemini gemini-3-pro-high"));

    let alpha_match = compute_slash_suggestions("/alpha g");
    assert_eq!(alpha_match.len(), 1);
    assert_eq!(alpha_match[0].insert_text, "/alpha gemini");

    assert!(compute_slash_suggestions("plain prompt").is_empty());
    assert!(compute_slash_suggestions("/new build auth").is_empty());

    let root = Path::new("/tmp");
    assert_eq!(
        parse_input_action("/quota", Some("r1"), root, CliKind::Claude),
        InputAction::ShowQuota { refresh: false }
    );
    assert_eq!(
        parse_input_action("/quota refresh", Some("r1"), root, CliKind::Claude),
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
        parse_input_action("/all", Some("r1"), root, CliKind::Claude),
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
        parse_input_action("/delete", Some("r1"), root, CliKind::Claude),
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
    assert!(ascii.ends_with("..."), "{ascii}");
    assert!(UnicodeWidthStr::width(ascii.as_str()) <= 8, "{ascii}");

    let cjk = truncate("你好世界你好世界", 10);
    assert!(cjk.ends_with("..."), "{cjk}");
    assert!(UnicodeWidthStr::width(cjk.as_str()) <= 10, "{cjk}");

    let turkish = truncate("İstanbulİstanbul", 9);
    assert!(turkish.ends_with("..."), "{turkish}");
    assert!(UnicodeWidthStr::width(turkish.as_str()) <= 9, "{turkish}");

    let narrow = truncate("你好世界", 1);
    assert!(UnicodeWidthStr::width(narrow.as_str()) <= 1, "{narrow}");
}

#[test]
fn compute_wrapped_max_scroll_matches_paragraph_line_count() {
    let lines = vec![Line::from("abcdefghij"), Line::from("klm"), Line::default()];
    let inner_width = 10u16 - PANE_INSET;
    let expected = Paragraph::new(lines.clone())
        .wrap(Wrap { trim: false })
        .line_count(inner_width)
        .saturating_sub(1);
    assert_eq!(compute_wrapped_max_scroll(&lines, 10, 3), expected);

    assert_eq!(compute_wrapped_max_scroll(&lines, 10, 40), 0);
}

#[test]
fn compute_wrapped_max_scroll_exceeds_u16_for_large_transcripts() {
    let lines: Vec<Line<'static>> = (0..70_000)
        .map(|i| Line::from(format!("row number {i}")))
        .collect();
    let max_scroll = compute_wrapped_max_scroll(&lines, 20, 10);
    assert!(max_scroll > u16::MAX as usize, "max_scroll = {max_scroll}");
}

#[test]
fn scroll_offset_beyond_u16_max_slices_then_scrolls() {
    let lines: Vec<Line<'static>> = (0..70_000)
        .map(|i| Line::from(format!("row {i}")))
        .collect();
    let scroll = 65_600usize;
    let (visible, residual) = prepare_scroll(&lines, 80, scroll, 24);

    assert!(visible.len() < lines.len());
    assert!(residual <= u16::MAX - 24);
    assert_eq!(lines.len() - visible.len() + usize::from(residual), scroll);

    let (same, rem) = prepare_scroll(&lines, 80, 10, 24);
    assert_eq!(same.len(), lines.len());
    assert_eq!(rem, 10);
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
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), CliKind::Claude);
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
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), CliKind::Claude);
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
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), CliKind::Claude);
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

#[test]
fn render_cache_reuses_until_version_changes() {
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), CliKind::Claude);
    state.buffers.insert(
        "r1".to_owned(),
        vec![ChatEntry::Status {
            tag: StatusTag::Info,
            text: "hello".to_owned(),
        }],
    );

    state.ensure_chat_cache(Some("r1"));
    let first_len = state
        .render_cache
        .as_ref()
        .expect("cache populated")
        .lines
        .len();

    state.ensure_chat_cache(Some("r1"));
    assert_eq!(
        state
            .render_cache
            .as_ref()
            .expect("cache populated")
            .lines
            .len(),
        first_len
    );

    state
        .buffers
        .get_mut("r1")
        .unwrap()
        .push(ChatEntry::Status {
            tag: StatusTag::Info,
            text: "world".to_owned(),
        });
    state.transcript_version = state.transcript_version.wrapping_add(1);
    state.ensure_chat_cache(Some("r1"));
    assert!(
        state
            .render_cache
            .as_ref()
            .expect("cache populated")
            .lines
            .len()
            > first_len,
        "cache should rebuild after transcript_version bump"
    );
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
        role_name: "worker".to_owned(),
        project_root: PathBuf::from("/tmp/repo"),
        prompt: "do a thing".to_owned(),
        worker: CliKind::Claude,
        reviewer: None,
        status: RunStatus::Running,
        merge_policy: dingo_core::workspace::MergePolicy::default(),
        input_tokens: 0,
        output_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        session_id: None,
        compacted_context: None,
        context_used: None,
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

#[test]
fn ctrl_q_quits_but_plain_q_does_not() {
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), CliKind::Claude);
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");
    state.focus = FocusPane::Sessions;

    let quit = handle_key_event(
        KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
        &mut state,
        &mut writer,
    );
    assert!(!quit, "plain q in the Sessions pane must not quit");

    let quit = handle_key_event(
        KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL),
        &mut state,
        &mut writer,
    );
    assert!(quit, "Ctrl+Q must quit");
}

#[test]
fn ctrl_c_never_quits_and_cancels_or_dismisses_modals() {
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), CliKind::Claude);
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");
    state.focus = FocusPane::Chat;

    // No active run: still never quits.
    let quit = handle_key_event(
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        &mut state,
        &mut writer,
    );
    assert!(!quit, "Ctrl+C must never quit");

    // Active run: cancels instead of quitting.
    state.runs = vec![test_run_record("r1")];
    state.selected_idx = 0;
    state.active_run_ids.insert("r1".to_owned());
    let quit = handle_key_event(
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        &mut state,
        &mut writer,
    );
    assert!(!quit, "Ctrl+C must not quit while cancelling");
    assert!(
        state
            .banner
            .as_deref()
            .unwrap_or_default()
            .contains("Cancelling"),
        "Ctrl+C should cancel the selected active run"
    );

    // Approval modal: dismissed (denied), not trapped.
    state.pending_approvals.push(ApprovalRequest {
        request_id: "req-1".to_owned(),
        run_id: "r1".to_owned(),
        tool_name: "shell".to_owned(),
        summary: "run command".to_owned(),
        input_preview: "ls".to_owned(),
        input_json: String::new(),
    });
    let quit = handle_key_event(
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        &mut state,
        &mut writer,
    );
    assert!(!quit);
    assert!(
        state.pending_approvals.is_empty(),
        "Ctrl+C must dismiss an approval modal"
    );

    // Delete confirmation modal: dismissed.
    state.confirm_delete = Some("r1".to_owned());
    let quit = handle_key_event(
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        &mut state,
        &mut writer,
    );
    assert!(!quit);
    assert!(
        state.confirm_delete.is_none(),
        "Ctrl+C must dismiss a confirm modal"
    );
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
fn approval_modal_title_shows_queue_position_and_front_body() {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let mut state = AttachState::new(PathBuf::from("/tmp/a"), CliKind::Claude);
    state.focus = FocusPane::Chat;
    queue_approvals(
        &mut state,
        &[
            approval_request("req-1", "r1", "first-command"),
            approval_request("req-2", "r2", "second-command"),
            approval_request("req-3", "r3", "third-command"),
        ],
    );

    let mut terminal = Terminal::new(TestBackend::new(200, 40)).expect("terminal");
    terminal
        .draw(|frame| draw_attach_ui(frame, &mut state))
        .expect("draw");
    let screen = screen_text(terminal.backend().buffer());
    assert!(
        screen.contains("Approval (1 of 3)"),
        "title must show the queue position: {screen}"
    );
    assert!(screen.contains("first-command"));
    assert!(
        !screen.contains("second-command"),
        "only the front request is shown in the modal"
    );
    assert!(
        screen.contains("^C:deny front"),
        "footer must mention that Ctrl+C denies only the front request"
    );
}

#[test]
fn approval_queue_keeps_fifo_order_and_dedupes_replayed_ids() {
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), CliKind::Claude);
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
    assert!(
        state
            .banner
            .as_deref()
            .unwrap_or_default()
            .contains("3 queued"),
        "banner should carry the queued count instead of one banner per request"
    );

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
fn failed_send_keeps_the_front_approval_queued() {
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), CliKind::Claude);
    state.focus = FocusPane::Chat;
    queue_approvals(&mut state, &[approval_request("req-1", "r1", "first")]);

    // A writer whose peer is gone makes send_request fail without reaching the daemon.
    let (mut writer, peer) = LocalStream::pair().expect("unix stream pair");
    drop(peer);
    let quit = handle_key_event(
        KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
        &mut state,
        &mut writer,
    );
    assert!(!quit);
    assert_eq!(
        state.pending_approvals.len(),
        1,
        "a failed send must not drop the approval"
    );
    assert_eq!(
        state
            .pending_approvals
            .front()
            .map(|r| r.request_id.as_str()),
        Some("req-1")
    );
    assert!(
        state.banner.as_deref().is_some_and(|b| !b.is_empty()),
        "the send error should be shown"
    );
}

#[test]
fn failed_follow_restores_the_draft_marks_it_and_requests_reconnect() {
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), CliKind::Claude);
    state.runs = vec![test_run_record("r1")];
    state.selected_idx = 0;
    state.focus = FocusPane::Chat;
    let (mut writer, peer) = LocalStream::pair().expect("unix stream pair");
    drop(peer);

    for ch in "retry me".chars() {
        press(&mut state, &mut writer, KeyCode::Char(ch));
    }
    press(&mut state, &mut writer, KeyCode::Enter);

    assert_eq!(
        state.input_buf.as_str(),
        "retry me",
        "a failed follow-up restores the draft"
    );
    assert!(
        state.reconnecting && !state.connected,
        "a broken socket must enter reconnect mode"
    );
    let entries = state.buffers.get("r1").expect("run buffer");
    assert!(
        !entries
            .iter()
            .any(|entry| matches!(entry, ChatEntry::User(text) if text == "retry me")),
        "an undelivered message must not look sent"
    );
    assert!(
        matches!(
            entries.last(),
            Some(ChatEntry::Status {
                tag: StatusTag::Error,
                text
            }) if text.contains("not delivered")
        ),
        "the transcript must mark the failed delivery: {entries:?}"
    );
}

#[test]
fn retrying_a_failed_follow_sends_exactly_one_request() {
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), CliKind::Claude);
    state.runs = vec![test_run_record("r1")];
    state.selected_idx = 0;
    state.focus = FocusPane::Chat;

    // First attempt hits a dead socket and restores the draft.
    let (mut dead, peer) = LocalStream::pair().expect("unix stream pair");
    drop(peer);
    for ch in "retry me".chars() {
        press(&mut state, &mut dead, KeyCode::Char(ch));
    }
    press(&mut state, &mut dead, KeyCode::Enter);
    assert_eq!(state.input_buf.as_str(), "retry me");

    // Retrying sends the restored draft once with a stable message_id and clears it.
    let (mut writer, mut reader) = approval_pair();
    press(&mut state, &mut writer, KeyCode::Enter);
    match read_sent_request(&mut reader) {
        ClientRequest::FollowOnce {
            run_id,
            message_id,
            prompt,
            no_review,
        } => {
            assert_eq!(run_id, "r1");
            assert!(!message_id.is_empty());
            assert_eq!(prompt, "retry me");
            assert!(!no_review);
        }
        other => panic!("expected FollowOnce, got {other:?}"),
    }
    assert!(
        take_sent_request(&mut reader).is_none(),
        "one retry must produce exactly one follow-up task"
    );
    assert!(state.input_buf.as_str().is_empty());
}

#[test]
fn mouse_events_are_ignored_while_modal_is_open() {
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), CliKind::Claude);
    state.runs = vec![test_run_record("r1"), test_run_record("r2")];
    state.selected_idx = 0;
    state.last_sessions_area = Some(ratatui::layout::Rect::new(0, 0, 30, 10));
    state.confirm_delete = Some("r1".to_owned());

    let (mut writer, _reader) = approval_pair();
    let click = crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
        column: 5,
        row: 3,
        modifiers: KeyModifiers::NONE,
    };
    handle_mouse_event(&mut state, click, &mut writer);
    assert_eq!(state.selected_idx, 0, "modal must block background clicks");
}

#[test]
fn completed_run_and_deleted_run_prune_pending_approvals() {
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), CliKind::Claude);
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
        },
        &mut writer,
    );
    assert!(state.pending_approvals.is_empty());
}

#[test]
fn failed_model_change_keeps_routing_and_reports_the_broken_connection() {
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), CliKind::Claude);
    state.runs = vec![test_run_record("r1")];
    state.selected_idx = 0;
    state.focus = FocusPane::Chat;
    state.role_models.insert(
        "orchestrator".to_owned(),
        (Some(CliKind::OpenCode), Some("old-model".to_owned())),
    );
    let (mut writer, peer) = LocalStream::pair().expect("unix stream pair");
    drop(peer);

    for ch in "/model orchestrator claude new-model".chars() {
        press(&mut state, &mut writer, KeyCode::Char(ch));
    }
    press(&mut state, &mut writer, KeyCode::Enter);

    assert_eq!(
        state.role_models.get("orchestrator"),
        Some(&(Some(CliKind::OpenCode), Some("old-model".to_owned()))),
        "a rejected model change must not be applied locally"
    );
    assert!(
        state.reconnecting && !state.connected,
        "model changes share the reconnect path"
    );
    assert!(state.banner.as_deref().is_some_and(|b| !b.is_empty()));
}

#[test]
fn approving_front_sends_only_that_id_then_advances() {
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), CliKind::Claude);
    state.focus = FocusPane::Chat;
    queue_approvals(
        &mut state,
        &[
            approval_request("req-1", "r1", "first"),
            approval_request("req-2", "r2", "second"),
        ],
    );
    let (mut writer, mut reader) = approval_pair();

    let quit = handle_key_event(
        KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
        &mut state,
        &mut writer,
    );
    assert!(!quit);
    assert_eq!(
        read_sent_request(&mut reader),
        ClientRequest::Approve {
            request_id: "req-1".to_owned(),
            approved: true,
        },
        "only the front id may be answered"
    );
    assert_eq!(
        state
            .pending_approvals
            .front()
            .map(|r| r.request_id.as_str()),
        Some("req-2"),
        "approving the front advances to the next request"
    );
    assert_eq!(state.pending_approvals.position(), 2);
    assert_eq!(state.pending_approvals.total(), 2);
    assert_eq!(
        take_sent_request(&mut reader),
        None,
        "queued-but-not-shown requests must not be answered"
    );

    handle_key_event(
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        &mut state,
        &mut writer,
    );
    assert_eq!(
        read_sent_request(&mut reader),
        ClientRequest::Approve {
            request_id: "req-2".to_owned(),
            approved: false,
        }
    );
    assert!(
        state.pending_approvals.is_empty(),
        "resolving the last approval closes the modal"
    );
    assert!(state.pending_approvals.front().is_none());
}

#[test]
fn ctrl_c_denies_front_and_shows_the_next_queued_approval() {
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), CliKind::Claude);
    state.focus = FocusPane::Chat;
    queue_approvals(
        &mut state,
        &[
            approval_request("req-1", "r1", "first"),
            approval_request("req-2", "r2", "second"),
        ],
    );
    let (mut writer, mut reader) = approval_pair();

    let quit = handle_key_event(
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        &mut state,
        &mut writer,
    );
    assert!(!quit);
    assert_eq!(
        read_sent_request(&mut reader),
        ClientRequest::Approve {
            request_id: "req-1".to_owned(),
            approved: false,
        },
        "Ctrl+C denies only the front request"
    );
    assert_eq!(
        state
            .pending_approvals
            .front()
            .map(|r| r.request_id.as_str()),
        Some("req-2"),
        "the next queued approval must stay visible"
    );
    assert_eq!(
        take_sent_request(&mut reader),
        None,
        "the queued request must not be denied as well"
    );
    assert!(
        state
            .banner
            .as_deref()
            .unwrap_or_default()
            .contains("1 queued"),
        "banner should mention the remaining queue"
    );
}

#[test]
fn approval_resolved_and_cancelled_events_prune_the_queue_by_id() {
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), CliKind::Claude);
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

fn line_text(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect::<String>()
}

#[test]
fn renders_markdown_headings_bold_inline_code_and_fences() {
    let text = "# Başlık\n**kalın** ve `kod`\n```rust\nlet x = 1;\n```";
    let lines = render_markdown(text);
    let joined = lines.iter().map(line_text).collect::<Vec<_>>().join("\n");

    assert!(joined.contains("Başlık"));
    assert!(!joined.contains("# "), "heading marker should be stripped");
    assert!(joined.contains("kalın"));
    assert!(!joined.contains("**"), "bold markers should be stripped");
    assert!(joined.contains("kod"));
    assert!(!joined.contains('`'), "code markers should be stripped");
    assert!(joined.contains("let x = 1;"));
    assert!(!joined.contains("```"), "fence markers should be stripped");

    let has_bold = lines
        .iter()
        .flat_map(|l| l.spans.iter())
        .any(|s| s.content.contains("kalın") && s.style.add_modifier.contains(Modifier::BOLD));
    assert!(has_bold, "**bold** must render with Modifier::BOLD");

    let has_code = lines
        .iter()
        .flat_map(|l| l.spans.iter())
        .any(|s| s.content.contains("kod") && s.style.fg == Some(Color::Yellow));
    assert!(has_code, "`code` must render with a distinct color");
}

#[test]
fn markdown_unclosed_markers_fall_back_literal_and_utf8_safe() {
    let lines = render_markdown("**kapanmamış ve `açık ğüş öç");
    let joined = lines.iter().map(line_text).collect::<Vec<_>>().join("\n");
    assert!(
        joined.contains("**kapanmamış"),
        "unclosed bold stays literal"
    );
    assert!(
        joined.contains("`açık ğüş öç"),
        "unclosed code stays literal"
    );
}

#[test]
fn splits_chained_slash_commands_only() {
    assert_eq!(
        split_chained_commands("/model agy gemini-4-neon-high; /worker claude"),
        vec![
            "/model agy gemini-4-neon-high".to_owned(),
            "/worker claude".to_owned()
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
        split_chained_commands("/worker claude; fix the bug"),
        vec!["/worker claude".to_owned(), "fix the bug".to_owned()]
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
        parse_input_action("/copy", Some("r1"), root, CliKind::Claude),
        InputAction::Copy { all: false }
    );
    assert_eq!(
        parse_input_action("/copy all", Some("r1"), root, CliKind::Claude),
        InputAction::Copy { all: true }
    );

    let entries = vec![
        ChatEntry::User("merhaba".to_owned()),
        ChatEntry::AgentText {
            role: "worker".to_owned(),
            text: "ilk yanıt".to_owned(),
        },
        ChatEntry::AgentText {
            role: "worker".to_owned(),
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
fn transcript_renders_role_display_names_with_custom_passthrough() {
    let entries = vec![
        ChatEntry::AgentText {
            role: "orchestrator".to_owned(),
            text: "plan".to_owned(),
        },
        ChatEntry::AgentText {
            role: "planner".to_owned(),
            text: "scope".to_owned(),
        },
        ChatEntry::AgentText {
            role: "worker".to_owned(),
            text: "build".to_owned(),
        },
        ChatEntry::AgentText {
            role: "reviewer".to_owned(),
            text: "audit".to_owned(),
        },
        ChatEntry::AgentText {
            role: "designer".to_owned(),
            text: "polish".to_owned(),
        },
    ];
    let rendered = render_chat_entries(&entries, RoleFilter::All);
    let text: Vec<String> = rendered.iter().map(line_text).collect();
    let joined = text.join("\n");
    for label in ["Alpha", "Scout", "Hunter", "Watchdog", "designer"] {
        assert!(joined.contains(label), "missing {label}: {joined}");
    }
    for raw in ["orchestrator", "planner", "reviewer"] {
        assert!(!joined.contains(raw), "raw role leaked {raw}: {joined}");
    }
}

#[test]
fn session_search_matches_display_role_names() {
    let run = graph_run("r1", "Atlas", "worker", None, RunStatus::Running);
    assert!(run_matches_query(&run, "worker"));
    assert!(run_matches_query(&run, "Hunter"));
    assert!(run_matches_query(&run, "hunter"));
}

#[test]
fn role_change_banners_use_display_names() {
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), CliKind::Claude);
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");
    state.apply_server_message(
        ServerMessage::RoleModelChanged {
            role: "orchestrator".to_owned(),
            worker: Some(CliKind::Codex),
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
            role: Some("reviewer".to_owned()),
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
        parse_input_action("/compact", Some("r1"), root, CliKind::Claude),
        InputAction::Compact {
            run_id: "r1".to_owned()
        }
    );
    assert_eq!(
        parse_input_action("/compact-threshold 75", Some("r1"), root, CliKind::Claude),
        InputAction::SetCompactThreshold(75)
    );
    assert_eq!(
        parse_input_action("/compact-threshold 75%", Some("r1"), root, CliKind::Claude),
        InputAction::SetCompactThreshold(75)
    );
    assert_eq!(
        parse_input_action("/compact 80%", Some("r1"), root, CliKind::Claude),
        InputAction::SetCompactThreshold(80)
    );
    assert!(
        matches!(
            parse_input_action("/compact-threshold 5", Some("r1"), root, CliKind::Claude),
            InputAction::Notice(_)
        ),
        "out-of-range threshold should be rejected"
    );
}

#[test]
fn parses_skill_inspect_and_run_actions() {
    let root = Path::new("/tmp/repo");
    assert_eq!(
        parse_input_action("/skill apple-design", None, root, CliKind::Claude),
        InputAction::ShowSkill {
            name: "apple-design".to_owned(),
        }
    );
    assert_eq!(
        parse_input_action(
            "/skill apple-design review the settings view",
            None,
            root,
            CliKind::Claude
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
    match parse_input_action("/learn", Some("r1"), root, CliKind::Claude) {
        InputAction::Follow {
            run_id,
            prompt,
            draft,
        } => {
            assert_eq!(run_id, "r1");
            assert_eq!(draft, FollowDraft::Chat);
            assert!(prompt.contains("Extract a reusable skill"), "{prompt}");
            assert!(prompt.contains("`learn_skill`"), "{prompt}");
            assert!(prompt.contains("overwrite=false"), "{prompt}");
        }
        other => panic!("expected Follow, got {other:?}"),
    }
    match parse_input_action("/learn explore", Some("r1"), root, CliKind::Claude) {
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
        CliKind::Claude,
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
        CliKind::Claude,
    ) {
        InputAction::Follow { prompt, .. } => {
            assert!(prompt.contains("Focus: `release checklist`."), "{prompt}");
            assert!(prompt.contains("`learn_skill`"), "{prompt}");
            assert!(!prompt.contains("Do not call `learn_skill`"), "{prompt}");
        }
        other => panic!("expected Follow for focus, got {other:?}"),
    }
    assert!(matches!(
        parse_input_action("/learn", None, root, CliKind::Claude),
        InputAction::Notice(_)
    ));
    assert!(matches!(
        parse_input_action("/learn explore", None, root, CliKind::Claude),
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
    let mut state = AttachState::new(dir.clone(), CliKind::Claude);
    state.runs = vec![test_run_record("r1")];
    state.selected_idx = 0;
    let (mut writer, mut reader) = approval_pair();

    let explore = parse_input_action(
        "/learn explore auth flow",
        Some("r1"),
        &dir,
        CliKind::Claude,
    );
    execute_input_action(explore, &mut state, &mut writer);
    match read_sent_request(&mut reader) {
        ClientRequest::FollowOnce { run_id, prompt, .. } => {
            assert_eq!(run_id, "r1");
            assert!(prompt.contains("Do not call `learn_skill`"), "{prompt}");
            assert!(prompt.contains("auth flow"), "{prompt}");
        }
        other => panic!("expected FollowOnce, got {other:?}"),
    }

    let write = parse_input_action("/learn deploy checks", Some("r1"), &dir, CliKind::Claude);
    execute_input_action(write, &mut state, &mut writer);
    match read_sent_request(&mut reader) {
        ClientRequest::FollowOnce { run_id, prompt, .. } => {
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
            description: "Apple HIG design reviewer".to_owned(),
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
        parse_input_action("/hunt", Some("r1"), root, CliKind::Claude),
        InputAction::Start {
            project_root: root.to_path_buf(),
            prompt: hunt_prompt(None),
            worker: CliKind::Claude,
            parent_run_id: None,
            role_name: "scout".to_owned(),
            no_review: true,
        }
    );
    assert_eq!(
        parse_input_action("/hunt src/lib.rs", Some("r1"), root, CliKind::Claude),
        InputAction::Start {
            project_root: root.to_path_buf(),
            prompt: hunt_prompt(Some("src/lib.rs")),
            worker: CliKind::Claude,
            parent_run_id: None,
            role_name: "scout".to_owned(),
            no_review: true,
        }
    );
    assert_eq!(
        parse_input_action("/hunt   ", Some("r1"), root, CliKind::Claude),
        InputAction::Start {
            project_root: root.to_path_buf(),
            prompt: hunt_prompt(None),
            worker: CliKind::Claude,
            parent_run_id: None,
            role_name: "scout".to_owned(),
            no_review: true,
        }
    );

    assert_eq!(
        parse_input_action("/sniff", Some("r1"), root, CliKind::Claude),
        InputAction::Start {
            project_root: root.to_path_buf(),
            prompt: sniff_prompt(),
            worker: CliKind::Claude,
            parent_run_id: None,
            role_name: "scout".to_owned(),
            no_review: true,
        }
    );

    assert!(matches!(
        parse_input_action("/track", Some("r1"), root, CliKind::Claude),
        InputAction::Notice(msg) if msg == TRACK_USAGE
    ));
    assert!(matches!(
        parse_input_action("/track   ", Some("r1"), root, CliKind::Claude),
        InputAction::Notice(msg) if msg == TRACK_USAGE
    ));
    assert_eq!(
        parse_input_action("/track spawn_reader", Some("r1"), root, CliKind::Claude),
        InputAction::Start {
            project_root: root.to_path_buf(),
            prompt: track_prompt("spawn_reader"),
            worker: CliKind::Claude,
            parent_run_id: None,
            role_name: "scout".to_owned(),
            no_review: true,
        }
    );

    assert!(matches!(
        parse_input_action("/pack", Some("r1"), root, CliKind::Claude),
        InputAction::Notice(msg) if msg == PACK_USAGE
    ));
    assert!(matches!(
        parse_input_action("/pack   ", Some("r1"), root, CliKind::Claude),
        InputAction::Notice(msg) if msg == PACK_USAGE
    ));
    assert_eq!(
        parse_input_action("/pack implement auth", Some("r1"), root, CliKind::Claude),
        InputAction::Start {
            project_root: root.to_path_buf(),
            prompt: pack_prompt("implement auth"),
            worker: CliKind::Claude,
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
        parse_input_action("/advise", Some("r1"), root, CliKind::Claude),
        InputAction::Notice(msg) if msg == ADVISE_USAGE
    ));
    assert!(matches!(
        parse_input_action("/get-advise", Some("r1"), root, CliKind::Claude),
        InputAction::Notice(msg) if msg == ADVISE_USAGE
    ));
    assert!(matches!(
        parse_input_action("/advise   ", Some("r1"), root, CliKind::Claude),
        InputAction::Notice(msg) if msg == ADVISE_USAGE
    ));
    assert!(matches!(
        parse_input_action("/advise claude", Some("r1"), root, CliKind::Claude),
        InputAction::Notice(msg) if msg == ADVISE_USAGE
    ));

    assert_eq!(
        parse_input_action(
            "/advise claude how do I fix this?",
            Some("r1"),
            root,
            CliKind::Claude
        ),
        InputAction::Advise {
            project_root: root.to_path_buf(),
            prompt: advise_prompt("how do I fix this?"),
            worker: CliKind::Claude,
        }
    );
    // "gemini" is an alias for CliKind::Antigravity.
    assert_eq!(
        parse_input_action(
            "/advise gemini review this design",
            Some("r1"),
            root,
            CliKind::Claude
        ),
        InputAction::Advise {
            project_root: root.to_path_buf(),
            prompt: advise_prompt("review this design"),
            worker: CliKind::Antigravity,
        }
    );
    // No explicit backend: a deterministic non-default backend is chosen.
    assert_eq!(
        parse_input_action(
            "/advise is this correct?",
            Some("r1"),
            root,
            CliKind::Claude
        ),
        InputAction::Advise {
            project_root: root.to_path_buf(),
            prompt: advise_prompt("is this correct?"),
            worker: pick_adviser_backend(CliKind::Claude),
        }
    );
    // The /get-advise alias routes identically.
    assert_eq!(
        parse_input_action(
            "/get-advise opencode why so slow?",
            Some("r1"),
            root,
            CliKind::Claude
        ),
        InputAction::Advise {
            project_root: root.to_path_buf(),
            prompt: advise_prompt("why so slow?"),
            worker: CliKind::OpenCode,
        }
    );
}

#[test]
fn pick_adviser_backend_is_deterministic_and_never_default() {
    for default in [
        CliKind::Claude,
        CliKind::OpenCode,
        CliKind::ClaudeOauth,
        CliKind::Antigravity,
        CliKind::Agy,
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
        "worker",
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
        "worker",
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

#[test]
fn column_boxes_keep_blank_padding_next_to_vertical_borders() {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), CliKind::Claude);
    state.show_sidebar = true;
    state.new_session_draft = false;
    state.runs = vec![test_run_record("run-1")];
    state.all_runs = state.runs.clone();
    state.buffers.insert(
        "run-1".to_owned(),
        vec![ChatEntry::User("hello from the chat column".to_owned())],
    );

    let backend = TestBackend::new(200, 40);
    let mut terminal = Terminal::new(backend).expect("terminal");
    terminal
        .draw(|frame| draw_attach_ui(frame, &mut state))
        .expect("draw");

    let buf = terminal.backend().buffer().clone();
    let (w, h) = (buf.area.width, buf.area.height);
    let first_char = |x: u16, y: u16| buf[(x, y)].symbol().chars().next().unwrap_or(' ');
    let mut borders = 0;
    let mut saw_chat_text = false;
    let mut saw_session_text = false;
    // Body rows only: skip the 3-row header and the input/status rows at the bottom.
    for y in 4..h.saturating_sub(6) {
        let row: String = (0..w).map(|x| buf[(x, y)].symbol().to_owned()).collect();
        saw_chat_text |= row.contains("hello from the chat column");
        saw_session_text |= row.contains("do a thing");
        for x in 0..w {
            if !matches!(first_char(x, y), '│' | '┃') {
                continue;
            }
            borders += 1;
            if x + 1 < w {
                assert!(
                    !first_char(x + 1, y).is_alphanumeric(),
                    "row {y} col {x}: text touches the border on its right: {row}"
                );
            }
            if x > 0 {
                assert!(
                    !first_char(x - 1, y).is_alphanumeric(),
                    "row {y} col {x}: text touches the border on its left: {row}"
                );
            }
        }
    }
    assert!(borders > 0, "expected to find column borders");
    assert!(
        saw_chat_text,
        "chat text must be rendered for this test to mean anything"
    );
    assert!(
        saw_session_text,
        "session row must be rendered for this test to mean anything"
    );
}

fn sess_run(id: &str, parent: Option<&str>, root: &str) -> RunRecord {
    let mut run = test_run_record(id);
    run.parent_run_id = parent.map(str::to_owned);
    run.project_root = PathBuf::from(root);
    run
}

fn run_ids(runs: &[RunRecord], rows: &[SessionRow]) -> Vec<String> {
    rows.iter()
        .map(|row| match row {
            SessionRow::Header { label, runs, .. } => format!("#{label}({runs})"),
            SessionRow::Run(r) => runs[r.run_idx].id.clone(),
        })
        .collect()
}

#[test]
fn session_rows_collapse_children_by_default_and_expand_on_demand() {
    let runs = vec![
        sess_run("p", None, "/tmp/a"),
        sess_run("c1", Some("p"), "/tmp/a"),
        sess_run("c2", Some("p"), "/tmp/a"),
        sess_run("gc", Some("c1"), "/tmp/a"),
        sess_run("solo", None, "/tmp/a"),
    ];
    let root = Path::new("/tmp/a");
    let mut expanded = HashSet::new();

    let rows = build_session_rows(&runs, &expanded, 4, root);
    assert_eq!(run_ids(&runs, &rows), ["p", "solo"]);
    let SessionRow::Run(p) = &rows[0] else {
        panic!()
    };
    assert!(p.collapsed && p.has_children);
    assert_eq!(
        p.hidden.len(),
        3,
        "hides every descendant, not just children"
    );

    expanded.insert("p".to_owned());
    let rows = build_session_rows(&runs, &expanded, 4, root);
    // c1 has a child of its own and stays collapsed until opened itself.
    assert_eq!(run_ids(&runs, &rows), ["p", "c1", "c2", "solo"]);
    let SessionRow::Run(c1) = &rows[1] else {
        panic!()
    };
    assert!(c1.collapsed && c1.hidden == vec![3]);

    expanded.insert("c1".to_owned());
    let rows = build_session_rows(&runs, &expanded, 4, root);
    assert_eq!(run_ids(&runs, &rows), ["p", "c1", "gc", "c2", "solo"]);
}

#[test]
fn session_rows_never_hide_the_selected_run() {
    let runs = vec![
        sess_run("p", None, "/tmp/a"),
        sess_run("c1", Some("p"), "/tmp/a"),
        sess_run("gc", Some("c1"), "/tmp/a"),
    ];
    // Selecting the grandchild forces its ancestors open even though nothing is expanded.
    let rows = build_session_rows(&runs, &HashSet::new(), 2, Path::new("/tmp/a"));
    assert_eq!(run_ids(&runs, &rows), ["p", "c1", "gc"]);
}

#[test]
fn session_rows_group_by_project_with_current_project_first() {
    let runs = vec![
        sess_run("b1", None, "/tmp/beta"),
        sess_run("a1", None, "/tmp/alpha"),
        sess_run("b2", None, "/tmp/beta"),
        sess_run("a1c", Some("a1"), "/tmp/alpha"),
    ];
    let rows = build_session_rows(&runs, &HashSet::new(), 0, Path::new("/tmp/alpha"));
    assert_eq!(
        run_ids(&runs, &rows),
        ["#/tmp/alpha(2)", "a1", "#/tmp/beta(2)", "b1", "b2"],
        "current project first; collapsed child still counts toward its group"
    );
    assert_eq!(selectable_run_order(&rows), vec![1, 0, 2]);

    // A single project shows no heading at all.
    let single = vec![
        sess_run("x", None, "/tmp/alpha"),
        sess_run("y", None, "/tmp/alpha"),
    ];
    let rows = build_session_rows(&single, &HashSet::new(), 0, Path::new("/tmp/alpha"));
    assert_eq!(run_ids(&single, &rows), ["x", "y"]);
}

#[test]
fn project_group_collapse_hides_runs_but_keeps_a_marked_header() {
    let runs = vec![
        sess_run("a1", None, "/tmp/alpha"),
        sess_run("a2", None, "/tmp/alpha"),
        sess_run("b1", None, "/tmp/beta"),
    ];
    let collapsed = HashSet::from([PathBuf::from("/tmp/beta")]);
    let rows = build_session_rows_filtered(
        &runs,
        &HashSet::new(),
        0,
        Path::new("/tmp/alpha"),
        &collapsed,
        "",
        &HashSet::new(),
    );
    assert_eq!(
        run_ids(&runs, &rows),
        ["#/tmp/alpha(2)", "a1", "a2", "#/tmp/beta(1)"],
        "a collapsed group keeps its heading and run count but hides its runs"
    );
    let Some(SessionRow::Header {
        runs: count,
        collapsed: is_collapsed,
        ..
    }) = rows.last()
    else {
        panic!("expected a beta heading");
    };
    assert!(*is_collapsed && *count == 1);
    assert!(
        rows.iter().take(rows.len() - 1).all(|row| !matches!(
            row,
            SessionRow::Header {
                collapsed: true,
                ..
            }
        )),
        "the expanded group keeps a plain heading"
    );

    // A single project renders no headings, so collapse has nothing to act on.
    let single = vec![
        sess_run("x", None, "/tmp/alpha"),
        sess_run("y", None, "/tmp/alpha"),
    ];
    let rows = build_session_rows_filtered(
        &single,
        &HashSet::new(),
        0,
        Path::new("/tmp/alpha"),
        &HashSet::from([PathBuf::from("/tmp/alpha")]),
        "",
        &HashSet::new(),
    );
    assert_eq!(run_ids(&single, &rows), ["x", "y"]);
}

#[test]
fn session_filter_shows_matches_inside_a_collapsed_project() {
    let mut a1 = sess_run("a1", None, "/tmp/alpha");
    a1.prompt = "needle alpha".to_owned();
    let mut b1 = sess_run("b1", None, "/tmp/beta");
    b1.prompt = "needle beta".to_owned();
    let runs = vec![a1, b1];
    let rows = build_session_rows_filtered(
        &runs,
        &HashSet::new(),
        0,
        Path::new("/tmp/alpha"),
        &HashSet::from([PathBuf::from("/tmp/beta")]),
        "needle",
        &HashSet::new(),
    );
    assert_eq!(
        run_ids(&runs, &rows),
        ["#/tmp/alpha(1)", "a1", "#/tmp/beta(1)", "b1"],
        "an active filter overrides project collapse so matches stay visible"
    );
    assert!(rows.iter().all(|row| !matches!(
        row,
        SessionRow::Header {
            collapsed: true,
            ..
        }
    )));
}

fn visible_run_ids(state: &AttachState) -> Vec<String> {
    visible_session_rows(state)
        .iter()
        .filter_map(|row| match row {
            SessionRow::Run(run) => Some(state.runs[run.run_idx].id.clone()),
            SessionRow::Header { .. } => None,
        })
        .collect()
}

#[test]
fn p_toggles_the_selected_project_group_and_snaps_the_selection() {
    let dir = unique_temp_dir("collapsed-projects");
    let alpha = std::env::temp_dir().join("dingo-alpha");
    let beta = std::env::temp_dir().join("dingo-beta");
    let alpha_str = alpha.to_string_lossy().into_owned();
    let beta_str = beta.to_string_lossy().into_owned();
    let mut state = AttachState::new(alpha.clone(), CliKind::Claude).with_data_dir(dir.clone());
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");
    state.show_all_projects = true;
    state.runs = vec![
        sess_run("a1", None, &alpha_str),
        sess_run("b1", None, &beta_str),
        sess_run("b2", None, &beta_str),
    ];
    state.all_runs = state.runs.clone();
    state.selected_idx = 0;

    press(&mut state, &mut writer, KeyCode::Char('p'));
    assert!(state.collapsed_projects.contains(&alpha));
    assert_eq!(
        state.selected_run_id().as_deref(),
        Some("b1"),
        "the selection snaps to the nearest visible row instead of a hidden run"
    );
    assert_eq!(visible_run_ids(&state), ["b1", "b2"]);
    assert!(
        state
            .banner
            .as_deref()
            .is_some_and(|b| b.starts_with("collapsed project")),
        "banner confirms the collapse: {:?}",
        state.banner
    );

    let raw = fs::read_to_string(dir.join("ui-state.json")).expect("ui-state written");
    let map: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(&raw).expect("valid json");
    let saved = map
        .get("collapsed_projects")
        .and_then(|v| v.as_array())
        .expect("collapsed_projects key");
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].as_str(), Some(alpha_str.as_str()));

    // Collapsing the only remaining open group is refused so the list is never run-less.
    press(&mut state, &mut writer, KeyCode::Char('p'));
    assert_eq!(state.collapsed_projects, HashSet::from([alpha]));
    assert!(state
        .banner
        .as_deref()
        .is_some_and(|b| b.contains("last open project group")));

    press(&mut state, &mut writer, KeyCode::Char('P'));
    assert!(state.collapsed_projects.is_empty());
    assert_eq!(visible_run_ids(&state), ["a1", "b1", "b2"]);
    assert_eq!(
        theme_load_collapsed(&dir),
        Vec::<String>::new(),
        "the cleared set is persisted too"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn shift_o_reopens_collapsed_groups_one_at_a_time() {
    let mut state = AttachState::new(PathBuf::from("/tmp/alpha"), CliKind::Claude);
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");
    state.show_all_projects = true;
    state.runs = vec![
        sess_run("a1", None, "/tmp/alpha"),
        sess_run("b1", None, "/tmp/beta"),
        sess_run("c1", None, "/tmp/gamma"),
    ];
    state.all_runs = state.runs.clone();
    state.selected_idx = 0;
    state.collapsed_projects =
        HashSet::from([PathBuf::from("/tmp/beta"), PathBuf::from("/tmp/gamma")]);

    press(&mut state, &mut writer, KeyCode::Char('O'));
    assert_eq!(
        state.collapsed_projects,
        HashSet::from([PathBuf::from("/tmp/gamma")]),
        "the first group in sorted order reopens"
    );
    assert!(
        state
            .banner
            .as_deref()
            .is_some_and(|b| b.contains("O for next")),
        "banner points at the next group: {:?}",
        state.banner
    );

    press(&mut state, &mut writer, KeyCode::Char('O'));
    assert!(state.collapsed_projects.is_empty());
    assert_eq!(visible_run_ids(&state), ["a1", "b1", "c1"]);

    press(&mut state, &mut writer, KeyCode::Char('O'));
    assert!(state
        .banner
        .as_deref()
        .is_some_and(|b| b.contains("no collapsed project groups")));
}

#[test]
fn p_is_paused_while_a_sessions_filter_is_active() {
    let mut state = AttachState::new(PathBuf::from("/tmp/alpha"), CliKind::Claude);
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");
    state.show_all_projects = true;
    state.runs = vec![
        sess_run("a1", None, "/tmp/alpha"),
        sess_run("b1", None, "/tmp/beta"),
    ];
    state.all_runs = state.runs.clone();
    state.selected_idx = 0;
    state.session_query.set_text("a1".to_owned());

    press(&mut state, &mut writer, KeyCode::Char('p'));
    assert!(state.collapsed_projects.is_empty());
    assert!(state
        .banner
        .as_deref()
        .is_some_and(|b| b.contains("clear the Sessions filter")));
}

#[test]
fn clearing_the_filter_reopens_a_collapsed_group_around_the_selection() {
    let mut state = AttachState::new(PathBuf::from("/tmp/alpha"), CliKind::Claude);
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");
    state.show_all_projects = true;
    let mut b1 = sess_run("b1", None, "/tmp/beta");
    b1.prompt = "needle".to_owned();
    state.runs = vec![sess_run("a1", None, "/tmp/alpha"), b1];
    state.all_runs = state.runs.clone();
    state.selected_idx = 1;
    state.session_query.set_text("needle".to_owned());
    state.collapsed_projects.insert(PathBuf::from("/tmp/beta"));

    // The filter overrides collapse, so the selected match is visible; clearing it must not
    // hide the selection behind a collapsed project.
    press(&mut state, &mut writer, KeyCode::Esc);
    assert!(state.session_query.is_empty());
    assert!(
        state.collapsed_projects.is_empty(),
        "the selected run's group is reopened"
    );
    assert_eq!(state.selected_run_id().as_deref(), Some("b1"));
    assert!(visible_run_ids(&state).contains(&"b1".to_owned()));
}

fn theme_load_collapsed(dir: &Path) -> Vec<String> {
    let raw = fs::read_to_string(dir.join("ui-state.json")).unwrap_or_default();
    serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&raw)
        .ok()
        .and_then(|map| {
            map.get("collapsed_projects")
                .and_then(|v| v.as_array())
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                        .collect()
                })
        })
        .unwrap_or_default()
}

#[test]
fn session_rows_keep_children_with_their_parent_across_project_roots() {
    // A subagent spawned from a worktree has a different project_root but must stay under its parent.
    let runs = vec![
        sess_run("p", None, "/tmp/alpha"),
        sess_run("c", Some("p"), "/tmp/alpha-worktree"),
        sess_run("q", None, "/tmp/beta"),
    ];
    let mut expanded = HashSet::new();
    expanded.insert("p".to_owned());
    let rows = build_session_rows(&runs, &expanded, 0, Path::new("/tmp/alpha"));
    assert_eq!(
        run_ids(&runs, &rows),
        ["#/tmp/alpha(2)", "p", "c", "#/tmp/beta(1)", "q"]
    );
}

#[test]
fn left_right_keys_collapse_expand_and_navigate_the_session_tree() {
    let mut state = AttachState::new(PathBuf::from("/tmp/a"), CliKind::Claude);
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");
    state.runs = vec![
        sess_run("p", None, "/tmp/a"),
        sess_run("c", Some("p"), "/tmp/a"),
        sess_run("solo", None, "/tmp/a"),
    ];
    state.all_runs = state.runs.clone();
    state.selected_idx = 0;
    let visible = |s: &AttachState| {
        run_ids(
            &s.runs,
            &build_session_rows(&s.runs, &s.expanded_runs, s.selected_idx, &s.project_root),
        )
    };

    assert_eq!(visible(&state), ["p", "solo"]);
    apply_branch_action(&mut state, BranchAction::Expand, &mut writer);
    assert_eq!(visible(&state), ["p", "c", "solo"]);
    // Right on an open branch steps into the first child.
    apply_branch_action(&mut state, BranchAction::Expand, &mut writer);
    assert_eq!(state.selected_run_id().as_deref(), Some("c"));
    // Left on a leaf goes back to the parent; left on the open parent collapses it.
    apply_branch_action(&mut state, BranchAction::Collapse, &mut writer);
    assert_eq!(state.selected_run_id().as_deref(), Some("p"));
    apply_branch_action(&mut state, BranchAction::Collapse, &mut writer);
    assert_eq!(visible(&state), ["p", "solo"]);
    assert_eq!(state.selected_run_id().as_deref(), Some("p"));
    apply_branch_action(&mut state, BranchAction::Toggle, &mut writer);
    assert_eq!(visible(&state), ["p", "c", "solo"]);

    // Arrow stepping skips hidden rows.
    apply_branch_action(&mut state, BranchAction::Toggle, &mut writer);
    step_tree_selection(&mut state, 1, &mut writer);
    assert_eq!(state.selected_run_id().as_deref(), Some("solo"));
}

#[test]
fn sessions_list_renders_fold_markers_hidden_counts_and_project_headers() {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let mut state = AttachState::new(PathBuf::from("/tmp/alpha"), CliKind::Claude);
    state.show_sidebar = true;
    state.show_all_projects = true;
    state.runs = vec![
        sess_run("par", None, "/tmp/alpha"),
        sess_run("kid1", Some("par"), "/tmp/alpha"),
        sess_run("kid2", Some("par"), "/tmp/alpha"),
        sess_run("other", None, "/tmp/beta"),
    ];
    state.all_runs = state.runs.clone();
    state.selected_idx = 0;

    let mut terminal = Terminal::new(TestBackend::new(200, 40)).expect("terminal");
    terminal
        .draw(|frame| draw_attach_ui(frame, &mut state))
        .expect("draw");
    let buf = terminal.backend().buffer().clone();
    // Only the sidebar columns: the Subagent Map to the right legitimately lists the children.
    let sidebar_width = 36;
    let mut screen = String::new();
    for y in 0..buf.area.height {
        for x in 0..sidebar_width {
            screen.push_str(buf[(x, y)].symbol());
        }
        screen.push('\n');
    }
    assert!(
        screen.contains("alpha (3)"),
        "project heading with run count"
    );
    assert!(screen.contains("beta (1)"), "second project heading");
    assert!(screen.contains("▸ "), "collapsed marker");
    assert!(screen.contains("+2"), "hidden descendant count");
    assert!(
        !screen.contains("kid1"),
        "collapsed children must not be listed"
    );
}

#[test]
fn collapsed_project_group_renders_a_marker_and_hides_its_runs() {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let mut state = AttachState::new(PathBuf::from("/tmp/alpha"), CliKind::Claude);
    state.show_sidebar = true;
    state.show_all_projects = true;
    state.runs = vec![
        sess_run("a1", None, "/tmp/alpha"),
        sess_run("b1", None, "/tmp/beta"),
    ];
    state.all_runs = state.runs.clone();
    state.selected_idx = 0;
    state.collapsed_projects.insert(PathBuf::from("/tmp/beta"));

    let mut terminal = Terminal::new(TestBackend::new(200, 40)).expect("terminal");
    terminal
        .draw(|frame| draw_attach_ui(frame, &mut state))
        .expect("draw");
    let buf = terminal.backend().buffer().clone();
    let sidebar_width = 40;
    let mut screen = String::new();
    for y in 0..buf.area.height {
        for x in 0..sidebar_width {
            screen.push_str(buf[(x, y)].symbol());
        }
        screen.push('\n');
    }
    assert!(
        screen.contains("beta (1)"),
        "collapsed heading keeps its count"
    );
    assert!(screen.contains("▸ /tmp/beta"), "collapsed heading marker");
    assert!(
        !screen.contains("b1"),
        "a collapsed project's runs must not be listed"
    );
    assert!(screen.contains("a1"), "the expanded project stays visible");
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

#[test]
fn session_filter_keeps_matches_with_ancestors_and_opens_their_branches() {
    let mut runs = vec![
        sess_run("par", None, "/tmp/a"),
        sess_run("kid", Some("par"), "/tmp/a"),
        sess_run("sib", Some("par"), "/tmp/a"),
        sess_run("solo", None, "/tmp/a"),
    ];
    runs[1].prompt = "refactor the parser".to_owned();
    let root = Path::new("/tmp/a");
    let rows = |q: &str| {
        run_ids(
            &runs,
            &build_session_rows_filtered(
                &runs,
                &HashSet::new(),
                0,
                root,
                &HashSet::new(),
                q,
                &HashSet::new(),
            ),
        )
    };
    assert_eq!(rows(""), ["par", "solo"], "no filter keeps default folding");
    assert_eq!(
        rows("PARSER"),
        ["par", "kid"],
        "case-insensitive; ancestor kept, branch open"
    );
    assert_eq!(rows("solo"), ["solo"]);
    assert_eq!(
        rows("refactor nomatch"),
        Vec::<String>::new(),
        "all terms must match"
    );
}

#[test]
fn session_filter_keeps_event_text_matches_with_ancestors() {
    let runs = vec![
        sess_run("par", None, "/tmp/a"),
        sess_run("kid", Some("par"), "/tmp/a"),
        sess_run("solo", None, "/tmp/a"),
    ];
    let root = Path::new("/tmp/a");
    let hits = HashSet::from(["kid".to_owned()]);
    let rows = build_session_rows_filtered(
        &runs,
        &HashSet::new(),
        0,
        root,
        &HashSet::new(),
        "hyperdrive",
        &hits,
    );
    assert_eq!(
        run_ids(&runs, &rows),
        ["par", "kid"],
        "an event-text hit survives and keeps its ancestors"
    );

    let rows = build_session_rows_filtered(
        &runs,
        &HashSet::new(),
        0,
        root,
        &HashSet::new(),
        "hyperdrive",
        &HashSet::new(),
    );
    assert!(
        rows.is_empty(),
        "without FTS hits only the run field match applies"
    );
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
    let mut run = sess_run(id, None, "/tmp/a");
    run.prompt = "plain task".to_owned();
    store.insert_run(&run).expect("insert run");
    store
        .append_event(
            &run.id,
            0,
            "worker",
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
        AttachState::new(PathBuf::from("/tmp/a"), CliKind::Claude).with_data_dir(dir.clone());
    state.runs = vec![hit.clone(), miss.clone()];
    state.all_runs = state.runs.clone();
    state.focus = FocusPane::Sessions;
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");

    state.session_query.set_text("hyperdrive");
    sync_session_search(&mut state);
    assert_eq!(state.session_fts_query.as_deref(), Some("hyperdrive"));
    assert_eq!(state.session_event_hits, HashSet::from([hit.id.clone()]));
    assert_eq!(
        run_ids(&state.runs, &visible_session_rows(&state)),
        [hit.id.as_str()],
        "an event-only match stays in the Sessions list"
    );

    // The cache is keyed by the query: a late event must not appear until the text changes.
    store
        .append_event(
            &miss.id,
            1,
            "worker",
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

    state.session_search_editing = true;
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
        AttachState::new(PathBuf::from("/tmp/a"), CliKind::Claude).with_data_dir(dir.clone());
    state.runs = vec![hit.clone()];
    state.all_runs = state.runs.clone();
    state.focus = FocusPane::Sessions;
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
fn sessions_search_keys_filter_snap_selection_and_clear() {
    let mut state = AttachState::new(PathBuf::from("/tmp/a"), CliKind::Claude);
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");
    state.runs = vec![
        sess_run("alpha", None, "/tmp/a"),
        sess_run("beta", None, "/tmp/a"),
    ];
    state.all_runs = state.runs.clone();
    state.selected_idx = 0;
    state.focus = FocusPane::Sessions;

    press(&mut state, &mut writer, KeyCode::Char('/'));
    assert!(state.session_search_editing);
    // Letters that are hotkeys elsewhere (`d`, `a`) must be typed, not executed.
    for ch in "beta".chars() {
        press(&mut state, &mut writer, KeyCode::Char(ch));
    }
    assert_eq!(state.session_query, "beta");
    assert_eq!(state.focus, FocusPane::Sessions);
    assert_eq!(
        state.selected_run_id().as_deref(),
        Some("beta"),
        "selection snaps to the first match"
    );
    press(&mut state, &mut writer, KeyCode::Enter);
    assert!(!state.session_search_editing);
    assert_eq!(state.session_query, "beta", "Enter keeps the filter");
    press(&mut state, &mut writer, KeyCode::Esc);
    assert!(state.session_query.is_empty(), "Esc clears a kept filter");
}

#[test]
fn long_message_wraps_inside_the_focused_column_and_stays_visible() {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let mut state = AttachState::new(PathBuf::from("/tmp/a"), CliKind::Claude);
    state.show_sidebar = true;
    state.runs = vec![sess_run("alpha", None, "/tmp/a")];
    state.all_runs = state.runs.clone();
    state.focus = FocusPane::Chat;
    state
        .input_buf
        .set_text(format!("{} ENDMARK", "word ".repeat(80)));

    let mut terminal = Terminal::new(TestBackend::new(200, 40)).expect("terminal");
    terminal
        .draw(|frame| draw_attach_ui(frame, &mut state))
        .expect("draw");
    let buf = terminal.backend().buffer().clone();
    let screen = screen_text(&buf);
    let row = screen
        .lines()
        .position(|l| l.contains("ENDMARK"))
        .expect("the end of a long message must stay visible");
    let col = screen.lines().nth(row).unwrap().find("ENDMARK").unwrap();
    // The message box is bound to the chat column, which starts right of the sidebar (18%).
    assert!(
        col >= 36,
        "message box must not spill into the sidebar (col {col})"
    );
    let word_rows = screen.lines().filter(|l| l.contains("word word")).count();
    assert!(
        word_rows >= 3,
        "long input must wrap onto several rows, got {word_rows}"
    );
}

#[test]
fn sessions_focus_shows_search_box_and_tooltip_in_the_sidebar() {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let mut state = AttachState::new(PathBuf::from("/tmp/a"), CliKind::Claude);
    state.show_sidebar = true;
    state.runs = vec![sess_run("alpha", None, "/tmp/a")];
    state.all_runs = state.runs.clone();
    state.focus = FocusPane::Sessions;
    state.banner = Some("some banner".to_owned());

    let mut terminal = Terminal::new(TestBackend::new(200, 40)).expect("terminal");
    terminal
        .draw(|frame| draw_attach_ui(frame, &mut state))
        .expect("draw");
    let screen = screen_text(&terminal.backend().buffer().clone());
    assert!(
        screen.contains("to search sessions"),
        "search placeholder in sidebar"
    );
    assert!(screen.contains("Space fold"), "tooltip above the box");
    let last = screen.lines().last().unwrap_or("");
    let help = screen
        .lines()
        .rev()
        .find(|l| l.contains("some banner"))
        .unwrap_or(last);
    assert!(
        help.contains("/:search"),
        "bottom bar keeps focus hints beside a banner: {help}"
    );
    assert!(
        help.contains("Space:fold") || help.contains("←/→/Space:fold"),
        "{help}"
    );
}

#[test]
fn subagent_chat_typing_sends_a_follow_up_to_that_subagent() {
    let mut state = AttachState::new(PathBuf::from("/tmp/a"), CliKind::Claude);
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");
    state.runs = vec![
        sess_run("par", None, "/tmp/a"),
        sess_run("kid", Some("par"), "/tmp/a"),
    ];
    state.all_runs = state.runs.clone();
    state.focus = FocusPane::Subagent;
    state.subagent_view = SubagentViewMode::Chat("kid".to_owned());

    // `g`/`j`/`k` used to be scroll/back hotkeys here; they are plain text now.
    for ch in "go".chars() {
        press(&mut state, &mut writer, KeyCode::Char(ch));
    }
    assert_eq!(state.subagent_input, "go");
    press(&mut state, &mut writer, KeyCode::Enter);
    assert!(state.subagent_input.is_empty());
    let sent = state
        .buffers
        .get("kid")
        .map(|b| {
            b.iter()
                .any(|e| matches!(e, ChatEntry::User(t) if t == "go"))
        })
        .unwrap_or(false);
    assert!(
        sent,
        "follow-up must be recorded in the subagent's own buffer"
    );

    press(&mut state, &mut writer, KeyCode::Char('x'));
    press(&mut state, &mut writer, KeyCode::Esc);
    assert!(
        state.subagent_input.is_empty(),
        "first Esc clears the draft"
    );
    assert!(matches!(state.subagent_view, SubagentViewMode::Chat(_)));
    press(&mut state, &mut writer, KeyCode::Esc);
    assert!(matches!(state.subagent_view, SubagentViewMode::Graph));
}

#[test]
fn fit_hints_drops_middle_items_but_keeps_the_last() {
    let items = ["aaaa", "bbbb", "cccc", "^Q:quit"];
    let full = fit_hints(" ", &items, 80);
    assert!(full.contains("bbbb") && full.ends_with("^Q:quit"));
    let tight = fit_hints(" ", &items, 14);
    assert!(tight.ends_with("^Q:quit"), "{tight}");
    assert!(!tight.contains("cccc"), "{tight}");
}

fn draw_sessions_at(state: &mut AttachState, width: u16, height: u16) -> String {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    terminal
        .draw(|frame| draw_attach_ui(frame, state))
        .expect("draw");
    screen_text(terminal.backend().buffer())
}

fn sessions_state_for_width() -> AttachState {
    let mut state = AttachState::new(PathBuf::from("/tmp/a"), CliKind::Claude);
    state.show_sidebar = true;
    state.runs = vec![sess_run("alpha", None, "/tmp/a")];
    state.all_runs = state.runs.clone();
    state.focus = FocusPane::Sessions;
    state
}

#[test]
fn narrow_sessions_tooltip_and_footer_keep_critical_hints_without_clipping() {
    let mut state = sessions_state_for_width();
    let screen = draw_sessions_at(&mut state, 40, 24);
    let lines: Vec<&str> = screen.lines().collect();
    let footer = lines
        .iter()
        .rev()
        .find(|line| line.contains("^Q:quit"))
        .unwrap_or_else(|| panic!("footer must keep ^Q:quit at width 40: {screen}"));
    assert!(
        footer.trim_end().ends_with("^Q:quit"),
        "footer must not clip the quit hint: {footer:?}"
    );
    assert!(
        !footer.contains("..."),
        "footer must drop hints rather than clip them: {footer:?}"
    );

    let tooltip_allowed = [
        "←/→/Space fold",
        "fold",
        "p: project",
        "p",
        "P/O: expand",
        "P/O",
        "/ search",
        "/",
        "wheel: scroll",
        "wheel",
        "click: select",
        "click",
    ];
    let tooltip = lines
        .iter()
        .find(|line| line.contains("fold"))
        .unwrap_or_else(|| panic!("tooltip must keep fold hint at width 40: {screen}"));
    assert!(
        !tooltip.contains("...") && !tooltip.contains("wheel: scr"),
        "tooltip must not clip a hint mid-word: {tooltip:?}"
    );
    let tooltip_text = tooltip.trim_matches(|c: char| c == ' ' || c == '│');
    for token in tooltip_text.split(" · ") {
        assert!(
            tooltip_allowed.contains(&token),
            "tooltip only renders complete labels or short labels: {tooltip:?}"
        );
    }
}

#[test]
fn moderate_sessions_footer_prioritizes_map_and_keeps_quit() {
    let mut state = sessions_state_for_width();
    let screen = draw_sessions_at(&mut state, 60, 24);
    let footer = screen
        .lines()
        .rev()
        .find(|line| line.contains("^Q:quit"))
        .unwrap_or_else(|| panic!("footer must keep ^Q:quit at width 60: {screen}"));
    assert!(
        footer.contains("g:map"),
        "important map hint survives before lower-priority hints: {footer:?}"
    );
    assert!(
        footer.trim_end().ends_with("^Q:quit"),
        "quit hint stays intact: {footer:?}"
    );
    assert!(
        !footer.contains("..."),
        "footer has no clipped label: {footer:?}"
    );
}

#[test]
fn narrow_footer_keeps_quit_hint_beside_a_long_banner() {
    let mut state = sessions_state_for_width();
    state.banner =
        Some("a long status message that would otherwise crowd the shortcuts".to_owned());
    let screen = draw_sessions_at(&mut state, 24, 24);
    let footer = screen
        .lines()
        .rev()
        .find(|line| line.contains("^Q:quit") || line.contains("a long"))
        .unwrap_or_else(|| panic!("footer must keep quit hint at width 24: {screen}"));
    assert!(
        footer.trim_end().ends_with("^Q:quit"),
        "critical quit shortcut survives the banner in a 24-column terminal: {footer:?}"
    );
}

#[test]
fn wide_sessions_hints_show_all_important_controls() {
    let mut state = sessions_state_for_width();
    let footer_screen = draw_sessions_at(&mut state, 240, 40);
    let footer = footer_screen.lines().last().unwrap_or("");
    for label in [
        "↑/↓:select",
        "←/→/Space:fold",
        "/:search",
        "m:merge",
        "g:map",
        "Tab:chat",
        "^N:new",
        "wheel:scroll",
        "click:select",
        "^Q:quit",
    ] {
        assert!(
            footer.contains(label),
            "wide footer shows {label}: {footer:?}"
        );
    }

    let tooltip_screen = draw_sessions_at(&mut state, 400, 40);
    let tooltip = tooltip_screen
        .lines()
        .find(|line| line.contains("Space fold"))
        .unwrap_or_else(|| panic!("sessions tooltip missing: {tooltip_screen}"));
    for label in [
        "←/→/Space fold",
        "p: project",
        "P/O: expand",
        "/ search",
        "wheel: scroll",
        "click: select",
    ] {
        assert!(
            tooltip.contains(label),
            "wide tooltip shows {label}: {tooltip:?}"
        );
    }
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
    let mut state = AttachState::new(PathBuf::from("/tmp/a"), CliKind::Claude);
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");
    state.focus = FocusPane::Chat;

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
    let mut state = AttachState::new(PathBuf::from("/tmp/a"), CliKind::Claude);
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");
    state.focus = FocusPane::Chat;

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
    let mut state = AttachState::new(PathBuf::from("/tmp/a"), CliKind::Claude);
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");
    state.focus = FocusPane::Chat;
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
fn sessions_search_and_subagent_inputs_share_the_editing_keys() {
    let mut state = AttachState::new(PathBuf::from("/tmp/a"), CliKind::Claude);
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");
    state.runs = vec![sess_run("alpha", None, "/tmp/a")];
    state.all_runs = state.runs.clone();
    state.focus = FocusPane::Sessions;
    press(&mut state, &mut writer, KeyCode::Char('/'));
    for ch in "beta".chars() {
        press(&mut state, &mut writer, KeyCode::Char(ch));
    }
    press(&mut state, &mut writer, KeyCode::Left);
    press_with(
        &mut state,
        &mut writer,
        KeyCode::Char('w'),
        KeyModifiers::CONTROL,
    );
    assert_eq!(state.session_query.as_str(), "a");

    state.focus = FocusPane::Subagent;
    state.subagent_view = SubagentViewMode::Chat("alpha".to_owned());
    for ch in "go".chars() {
        press(&mut state, &mut writer, KeyCode::Char(ch));
    }
    press(&mut state, &mut writer, KeyCode::Left);
    press(&mut state, &mut writer, KeyCode::Char('o'));
    assert_eq!(state.subagent_input.as_str(), "goo");
    press(&mut state, &mut writer, KeyCode::Home);
    press(&mut state, &mut writer, KeyCode::Delete);
    assert_eq!(state.subagent_input.as_str(), "oo");
}

#[test]
fn message_box_reports_the_real_cursor_position() {
    use ratatui::backend::{Backend, TestBackend};
    use ratatui::Terminal;

    let mut state = AttachState::new(PathBuf::from("/tmp/a"), CliKind::Claude);
    state.show_sidebar = false;
    state.runs = vec![sess_run("alpha", None, "/tmp/a")];
    state.all_runs = state.runs.clone();
    state.focus = FocusPane::Chat;
    state.input_buf.set_text("ab");
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");
    press(&mut state, &mut writer, KeyCode::Left);

    let mut terminal = Terminal::new(TestBackend::new(120, 30)).expect("terminal");
    terminal
        .draw(|frame| draw_attach_ui(frame, &mut state))
        .expect("draw");
    let cursor = terminal
        .backend_mut()
        .get_cursor_position()
        .expect("cursor position");
    let screen = screen_text(&terminal.backend().buffer().clone());
    let line = screen.lines().nth(cursor.y as usize).unwrap_or("");
    assert_eq!(
        line.chars().nth(cursor.x as usize),
        Some('b'),
        "cursor sits before 'b', not after a fake '_': {line}"
    );
    assert!(
        !line.contains("ab_"),
        "the fake trailing underscore is gone: {line}"
    );
}

#[test]
fn parses_and_suggests_key_slash_command() {
    let root = Path::new("/tmp/repo");
    assert_eq!(
        parse_input_action("/key", None, root, CliKind::Claude),
        InputAction::ShowApiKeys
    );
    assert_eq!(
        parse_input_action("/key refuseless sk-test-123", None, root, CliKind::Claude),
        InputAction::SetApiKey {
            provider: "refuseless".to_owned(),
            api_key: "sk-test-123".to_owned(),
        }
    );
    assert_eq!(
        parse_input_action("/key refuseless clear", None, root, CliKind::Claude),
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
fn passive_updates_keep_reading_position_and_flag_unseen_output() {
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), CliKind::Claude);
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");
    state.runs = vec![test_run_record("r1")];
    state.selected_idx = 0;
    state.new_session_draft = false;
    assert_eq!(state.selected_run_id().as_deref(), Some("r1"));

    // User scrolls up to read history.
    state.auto_scroll = false;
    state.scroll = 5;
    state.last_max_scroll = 20;

    state.apply_server_message(
        ServerMessage::Compacted {
            run_id: "r1".to_owned(),
            summary: "older turns".to_owned(),
        },
        &mut writer,
    );
    assert!(
        !state.auto_scroll,
        "a passive update must not re-lock to the bottom"
    );
    assert_eq!(state.scroll, 5, "reading position is kept");
    assert!(state.unseen_below, "new output below is flagged");
    assert!(crate::attach::view::chat_title(&state).contains("new messages"));

    // End on an empty input returns to live output.
    state.focus = FocusPane::Chat;
    let key = KeyEvent::new(KeyCode::End, KeyModifiers::NONE);
    let _ = handle_key_event(key, &mut state, &mut writer);
    assert!(state.auto_scroll);
    assert!(!state.unseen_below);
}

#[test]
fn live_update_does_not_move_a_scrolled_up_viewport() {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), CliKind::Claude);
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");
    state.new_session_draft = false;
    state.runs = vec![sess_run("r1", None, "/tmp/repo")];
    state.all_runs = state.runs.clone();
    state.buffers.insert(
        "r1".to_owned(),
        (0..300)
            .map(|i| ChatEntry::Status {
                tag: StatusTag::Info,
                text: format!("history line {i}"),
            })
            .collect(),
    );
    state.auto_scroll = false;
    state.scroll = 40;

    let draw = |state: &mut AttachState| {
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).expect("terminal");
        terminal
            .draw(|frame| draw_attach_ui(frame, state))
            .expect("draw");
        screen_text(&terminal.backend().buffer().clone())
    };
    let first_history_row = |screen: &str| {
        screen
            .lines()
            .find(|line| line.contains("history line"))
            .map(str::trim_end)
            .map(str::to_owned)
    };

    let before = draw(&mut state);
    let top_before = first_history_row(&before).expect("history is visible");
    assert!(
        top_before.contains("history line 40"),
        "scroll offset selects the first visible row: {top_before}"
    );

    // A live Progress event arrives while the user reads history.
    state.apply_server_message(
        ServerMessage::Progress {
            run_id: "r1".to_owned(),
            progress: RunProgress::Agent {
                role: "worker".to_owned(),
                event: AgentEvent::TextDelta {
                    text: "LIVE UPDATE".to_owned(),
                },
            },
        },
        &mut writer,
    );
    assert!(
        !state.auto_scroll,
        "a live update must not re-lock to the bottom"
    );
    assert_eq!(state.scroll, 40, "reading position is kept");

    let after = draw(&mut state);
    assert_eq!(
        first_history_row(&after).as_deref(),
        Some(top_before.as_str()),
        "the viewport must not jump when new output arrives"
    );
    assert!(
        after.contains("new messages"),
        "title flags output that arrived below the viewport"
    );
    assert!(
        !after.contains("LIVE UPDATE"),
        "new output stays below the viewport"
    );

    // End on an empty input returns to live output, where the new text is visible.
    state.focus = FocusPane::Chat;
    let end = KeyEvent::new(KeyCode::End, KeyModifiers::NONE);
    let _ = handle_key_event(end, &mut state, &mut writer);
    assert!(state.auto_scroll, "End re-enables live follow");
    assert!(!state.unseen_below);
    let live = draw(&mut state);
    assert!(live.contains("LIVE UPDATE"), "End shows the newest output");
}

#[test]
fn passive_update_while_following_does_not_flag_unseen() {
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), CliKind::Claude);
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");
    state.runs = vec![test_run_record("r1")];
    state.selected_idx = 0;
    state.apply_server_message(
        ServerMessage::Compacted {
            run_id: "r1".to_owned(),
            summary: "older turns".to_owned(),
        },
        &mut writer,
    );
    assert!(state.auto_scroll);
    assert!(!state.unseen_below);
}

#[test]
fn paused_title_needs_content_below_the_viewport() {
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), CliKind::Claude);
    state.last_max_scroll = 0;
    state.scroll = 0;
    state.auto_scroll = false;

    let title = crate::attach::view::chat_title(&state);
    assert!(!title.contains("paused"), "short transcript is not paused");

    state.last_max_scroll = 20;
    assert!(crate::attach::view::chat_title(&state).contains("paused (End: live)"));
}

#[test]
fn end_tip_depends_on_input_and_keeps_the_draft() {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), CliKind::Claude);
    state.runs = vec![test_run_record("r1")];
    state.selected_idx = 0;
    state.focus = FocusPane::Chat;
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");

    let draw = |state: &mut AttachState| {
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).expect("terminal");
        terminal
            .draw(|frame| draw_attach_ui(frame, state))
            .expect("draw");
        screen_text(&terminal.backend().buffer().clone())
    };

    let empty = draw(&mut state);
    assert!(
        empty.contains("End: live"),
        "empty input offers live follow: {empty}"
    );

    for ch in "draft".chars() {
        press(&mut state, &mut writer, KeyCode::Char(ch));
    }
    state.auto_scroll = false;
    let typed = draw(&mut state);
    assert!(
        typed.contains("End: line end"),
        "typing switches the tip to line-end editing: {typed}"
    );

    press(&mut state, &mut writer, KeyCode::End);
    assert_eq!(state.input_buf.as_str(), "draft", "End keeps the draft");
    assert!(
        !state.auto_scroll,
        "End with text edits the line; it does not resume live follow"
    );

    state.input_buf.clear();
    state.auto_scroll = false;
    press(&mut state, &mut writer, KeyCode::End);
    assert!(state.auto_scroll, "End on an empty input goes live");
    assert_eq!(state.input_buf.as_str(), "");
}

#[test]
fn passive_subagent_updates_keep_reading_position_and_flag_unseen_output() {
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), CliKind::Claude);
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");
    state.runs = vec![test_run_record("r1")];
    state.selected_idx = 0;
    state.new_session_draft = false;
    state.subagent_view = SubagentViewMode::Chat("r1".to_owned());

    // User scrolls the subagent chat up to read history.
    state.subagent_auto_scroll = false;
    state.subagent_scroll = 4;
    state.subagent_last_max_scroll = 30;

    state.apply_server_message(
        ServerMessage::Progress {
            run_id: "r1".to_owned(),
            progress: RunProgress::Agent {
                role: "worker".to_owned(),
                event: AgentEvent::TextDelta {
                    text: "still working".to_owned(),
                },
            },
        },
        &mut writer,
    );
    assert!(
        !state.subagent_auto_scroll,
        "a passive update must not re-lock the subagent chat"
    );
    assert_eq!(state.subagent_scroll, 4, "reading position is kept");
    assert!(state.subagent_unseen_below, "new output below is flagged");

    // End on an empty input returns the subagent pane to live output.
    state.focus = FocusPane::Subagent;
    let key = KeyEvent::new(KeyCode::End, KeyModifiers::NONE);
    let _ = handle_key_event(key, &mut state, &mut writer);
    assert!(state.subagent_auto_scroll);
    assert!(!state.subagent_unseen_below);
}

#[test]
fn parse_web_commands_route_start_open_and_stop() {
    let root = Path::new("/tmp/repo");
    assert_eq!(
        parse_input_action("/web stop", None, root, CliKind::Claude),
        InputAction::StopWeb
    );
    assert_eq!(
        parse_input_action("/web open", None, root, CliKind::Claude),
        InputAction::OpenWeb {
            port: None,
            open_browser: true
        }
    );
    assert_eq!(
        parse_input_action("/web 8080 stop", None, root, CliKind::Claude),
        InputAction::Notice("usage: /web [port] [--no-open|open] | /web stop".to_owned()),
        "stop mixed with a port is ambiguous"
    );
    assert_eq!(
        parse_input_action("/web stop --no-open", None, root, CliKind::Claude),
        InputAction::Notice("usage: /web [port] [--no-open|open] | /web stop".to_owned()),
    );
    assert_eq!(
        parse_input_action("/web  stop ", None, root, CliKind::Claude),
        InputAction::StopWeb
    );
    assert_eq!(
        parse_input_action("/web 8080 --no-open", None, root, CliKind::Claude),
        InputAction::OpenWeb {
            port: Some(8080),
            open_browser: false
        }
    );
}

#[test]
fn model_and_effort_target_only_the_open_session() {
    use std::io::{BufRead, BufReader};
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), CliKind::OpenCode);
    let mut run = test_run_record("pinned");
    run.role_name = "orchestrator".to_owned();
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
            CliKind::OpenCode,
        );
        execute_input_action(action, &mut state, &mut writer);
        let v: serde_json::Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
        assert_eq!(v["cmd"], cmd);
        assert_eq!(v["run_id"], "pinned");
    }
    assert!(state.role_models.is_empty());
    assert_eq!(state.default_worker, CliKind::OpenCode);
}

fn mouse_event(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
    MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

#[test]
fn sessions_click_maps_rows_through_scroll_offsets_and_header_heights() {
    let runs = vec![
        sess_run("a1", None, "/tmp/alpha"),
        sess_run("b1", None, "/tmp/beta"),
        sess_run("b2", None, "/tmp/beta"),
    ];
    let rows = build_session_rows_filtered(
        &runs,
        &HashSet::new(),
        0,
        Path::new("/tmp/alpha"),
        &HashSet::new(),
        "",
        &HashSet::new(),
    );
    assert_eq!(
        run_ids(&runs, &rows),
        ["#/tmp/alpha(1)", "a1", "#/tmp/beta(2)", "b1", "b2"]
    );

    // Unscrolled: the heading takes one line, every run row takes two.
    assert_eq!(session_row_at_y(&rows, 0, 0), Some(SessionsHit::Header(0)));
    assert_eq!(session_row_at_y(&rows, 0, 1), Some(SessionsHit::Run(1)));
    assert_eq!(session_row_at_y(&rows, 0, 2), Some(SessionsHit::Run(1)));
    assert_eq!(session_row_at_y(&rows, 0, 3), Some(SessionsHit::Header(2)));
    assert_eq!(session_row_at_y(&rows, 0, 4), Some(SessionsHit::Run(3)));
    assert_eq!(session_row_at_y(&rows, 0, 5), Some(SessionsHit::Run(3)));
    assert_eq!(session_row_at_y(&rows, 0, 6), Some(SessionsHit::Run(4)));
    assert_eq!(session_row_at_y(&rows, 0, 7), Some(SessionsHit::Run(4)));
    assert_eq!(session_row_at_y(&rows, 0, 8), None, "below the last row");

    // Scrolled: line 0 is the first *visible* row, not row 0 of the full list.
    assert_eq!(session_row_at_y(&rows, 2, 0), Some(SessionsHit::Header(2)));
    assert_eq!(session_row_at_y(&rows, 2, 1), Some(SessionsHit::Run(3)));
    assert_eq!(session_row_at_y(&rows, 3, 0), Some(SessionsHit::Run(3)));
    assert_eq!(session_row_at_y(&rows, 3, 2), Some(SessionsHit::Run(4)));
    assert_eq!(session_row_at_y(&rows, 3, 3), Some(SessionsHit::Run(4)));
    assert_eq!(session_row_at_y(&rows, 3, 4), None);

    // Empty lists and out-of-range offsets stay resilient.
    assert_eq!(session_row_at_y(&[], 0, 0), None);
    assert_eq!(session_row_at_y(&rows, 99, 0), None);
}

#[test]
fn wheel_selection_steps_clamp_without_wrapping() {
    assert_eq!(stepped_index(0, -3, 5), Some(0));
    assert_eq!(stepped_index(1, -3, 5), Some(0));
    assert_eq!(stepped_index(3, -3, 5), Some(0));
    assert_eq!(stepped_index(2, 3, 5), Some(4));
    assert_eq!(stepped_index(4, 3, 5), Some(4));
    assert_eq!(stepped_index(0, 0, 5), Some(0));
    assert_eq!(stepped_index(9, 3, 5), Some(4), "stale index clamps");
    assert_eq!(stepped_index(0, 3, 0), None, "empty list has no selection");
}

#[test]
fn wheel_scroll_clamps_and_pauses_or_resumes_live_follow() {
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), CliKind::Claude);
    state.last_max_scroll = 20;
    state.scroll = 20;
    state.auto_scroll = true;

    state.scroll_chat_by(-WHEEL_STEP);
    assert_eq!(state.scroll, 17);
    assert!(!state.auto_scroll, "wheel up pauses live follow");

    state.scroll_chat_by(-WHEEL_STEP * 6);
    assert_eq!(state.scroll, 0, "wheel up stops at the top");
    assert!(!state.auto_scroll);

    state.scroll_chat_by(WHEEL_STEP);
    assert_eq!(state.scroll, 3);
    assert!(!state.auto_scroll, "still paused above the bottom");

    state.scroll_chat_by(WHEEL_STEP * 10);
    assert_eq!(state.scroll, 20, "wheel down stops at the bottom");
    assert!(state.auto_scroll, "reaching the bottom resumes live follow");

    // Subagent transcript follows the same rules.
    state.subagent_last_max_scroll = 9;
    state.subagent_scroll = 9;
    state.subagent_auto_scroll = true;
    state.subagent_unseen_below = true;
    state.scroll_subagent_by(-WHEEL_STEP);
    assert_eq!(state.subagent_scroll, 6);
    assert!(!state.subagent_auto_scroll);
    state.scroll_subagent_by(WHEEL_STEP);
    assert_eq!(state.subagent_scroll, 9);
    assert!(state.subagent_auto_scroll);
    assert!(!state.subagent_unseen_below);

    // Pure helper: hidden/undersized panes clamp to the given maximum.
    assert_eq!(wheel_scroll(0, 0, -3), 0);
    assert_eq!(wheel_scroll(4, 10, 3), 7);
    assert_eq!(wheel_scroll(9, 10, 3), 10);
}

#[test]
fn click_selects_a_session_row_and_folds_a_project_header() {
    let dir = unique_temp_dir("mouse-click-sessions");
    let mut state =
        AttachState::new(PathBuf::from("/tmp/alpha"), CliKind::Claude).with_data_dir(dir);
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");
    state.show_all_projects = true;
    state.runs = vec![
        sess_run("a1", None, "/tmp/alpha"),
        sess_run("b1", None, "/tmp/beta"),
        sess_run("b2", None, "/tmp/beta"),
    ];
    state.all_runs = state.runs.clone();
    state.selected_idx = 0;
    state.last_sessions_area = Some(Rect::new(0, 0, 40, 20));
    state.last_sessions_offset = 0;

    // Content line 4 is the first line of the "b1" row (heading 0, a1 lines 1-2, beta heading 3).
    handle_mouse_event(
        &mut state,
        mouse_event(MouseEventKind::Down(MouseButton::Left), 3, 5),
        &mut writer,
    );
    assert_eq!(state.focus, FocusPane::Sessions);
    assert_eq!(state.selected_run_id().as_deref(), Some("b1"));

    // Content line 3 is the beta heading: clicking folds that group like `p`.
    handle_mouse_event(
        &mut state,
        mouse_event(MouseEventKind::Down(MouseButton::Left), 3, 4),
        &mut writer,
    );
    assert!(state
        .collapsed_projects
        .contains(&PathBuf::from("/tmp/beta")));
    assert_eq!(
        state.selected_run_id().as_deref(),
        Some("a1"),
        "a hidden selection snaps to the nearest visible row"
    );
    assert_eq!(visible_run_ids(&state), ["a1"]);

    // Clicking the same heading again expands it.
    handle_mouse_event(
        &mut state,
        mouse_event(MouseEventKind::Down(MouseButton::Left), 3, 4),
        &mut writer,
    );
    assert!(state.collapsed_projects.is_empty());
    assert_eq!(visible_run_ids(&state), ["a1", "b1", "b2"]);

    // Clicks below the last row or without geometry are ignored without panicking.
    let before = state.selected_idx;
    handle_mouse_event(
        &mut state,
        mouse_event(MouseEventKind::Down(MouseButton::Left), 3, 19),
        &mut writer,
    );
    assert_eq!(state.selected_idx, before);
    state.last_sessions_area = None;
    handle_mouse_event(
        &mut state,
        mouse_event(MouseEventKind::Down(MouseButton::Left), 3, 5),
        &mut writer,
    );
    assert_eq!(state.selected_idx, before);
}

#[test]
fn wheel_over_panes_scrolls_the_pane_under_the_cursor() {
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), CliKind::Claude);
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");
    state.runs = vec![sess_run("a1", None, "/tmp/repo")];
    state.selected_idx = 0;
    state.last_max_scroll = 10;
    state.scroll = 10;
    state.auto_scroll = true;
    state.subagent_last_max_scroll = 8;
    state.subagent_scroll = 8;
    state.subagent_auto_scroll = true;
    state.subagent_view = SubagentViewMode::Chat("a1".to_owned());
    state.last_sessions_area = Some(Rect::new(0, 0, 20, 10));
    state.last_chat_area = Some(Rect::new(20, 0, 60, 10));
    state.last_subagent_area = Some(Rect::new(80, 0, 40, 10));

    // Wheel over the chat column pauses live follow.
    handle_mouse_event(
        &mut state,
        mouse_event(MouseEventKind::ScrollUp, 40, 5),
        &mut writer,
    );
    assert_eq!(state.scroll, 7);
    assert!(!state.auto_scroll);
    assert_eq!(state.subagent_scroll, 8, "the subagent pane is untouched");

    // Wheel over the subagent column only scrolls that transcript.
    handle_mouse_event(
        &mut state,
        mouse_event(MouseEventKind::ScrollUp, 90, 5),
        &mut writer,
    );
    assert_eq!(state.subagent_scroll, 5);
    assert!(!state.subagent_auto_scroll);
    assert_eq!(state.scroll, 7);

    // Wheel over the Sessions list is left to the tree selection; the transcript is untouched.
    handle_mouse_event(
        &mut state,
        mouse_event(MouseEventKind::ScrollDown, 5, 5),
        &mut writer,
    );
    assert_eq!(state.scroll, 7);
    assert_eq!(state.subagent_scroll, 5);
}

#[test]
fn wheel_in_graph_view_steps_node_selection_and_clamps() {
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), CliKind::Claude);
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");
    state.runs = vec![
        sess_run("p", None, "/tmp/repo"),
        sess_run("c1", Some("p"), "/tmp/repo"),
        sess_run("c2", Some("p"), "/tmp/repo"),
    ];
    state.selected_idx = 0;
    state.graph_selected_idx = 0;
    state.subagent_view = SubagentViewMode::Graph;
    state.last_subagent_area = Some(Rect::new(80, 0, 40, 10));
    state.subagent_scroll = 0;
    state.subagent_last_max_scroll = 5;

    handle_mouse_event(
        &mut state,
        mouse_event(MouseEventKind::ScrollDown, 90, 5),
        &mut writer,
    );
    assert_eq!(state.graph_selected_idx, 1);
    assert_eq!(
        state.subagent_scroll, 0,
        "the graph moves the node, not the transcript"
    );

    handle_mouse_event(
        &mut state,
        mouse_event(MouseEventKind::ScrollDown, 90, 5),
        &mut writer,
    );
    assert_eq!(state.graph_selected_idx, 1, "clamped to the last node");

    handle_mouse_event(
        &mut state,
        mouse_event(MouseEventKind::ScrollUp, 90, 5),
        &mut writer,
    );
    assert_eq!(state.graph_selected_idx, 0);
}

#[test]
fn login_aliases_and_anthropic_key_parse() {
    let root = Path::new("/tmp/repo");
    for cmd in ["/login", "/auth", "/providers"] {
        assert_eq!(
            parse_input_action(cmd, None, root, CliKind::OpenCode),
            InputAction::OpenLoginModal,
            "{cmd} must open the Connections overlay"
        );
    }
    assert_eq!(
        parse_input_action(
            "/key anthropic sk-ant-secret",
            Some("r1"),
            root,
            CliKind::OpenCode
        ),
        InputAction::SetApiKey {
            provider: "anthropic".to_owned(),
            api_key: "sk-ant-secret".to_owned(),
        }
    );
    assert_eq!(
        parse_input_action("/key anthropic clear", Some("r1"), root, CliKind::OpenCode),
        InputAction::ClearApiKey {
            provider: "anthropic".to_owned(),
        }
    );
    match parse_input_action("/key nope abc", Some("r1"), root, CliKind::OpenCode) {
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
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), CliKind::Claude);
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");

    execute_input_action(InputAction::OpenLoginModal, &mut state, &mut writer);
    let login = state.login.as_ref().expect("modal must open");
    let ids: Vec<&str> = login.providers.iter().map(|p| p.id).collect();
    assert_eq!(
        ids,
        [
            "claude",
            "claude-oauth",
            "codex",
            "opencode",
            "agy",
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

    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), CliKind::Claude);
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
    assert!(screen.contains("Anthropic Messages API"), "adapter row");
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
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), CliKind::Claude);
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
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), CliKind::Claude);
    state.runs = vec![test_run_record("r1"), test_run_record("r2")];
    state.selected_idx = 0;
    state.focus = FocusPane::Chat;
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
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), CliKind::Claude);
    state.focus = FocusPane::Chat;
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
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), CliKind::Claude);
    state.runs = vec![test_run_record("r1")];
    state.selected_idx = 0;
    state.focus = FocusPane::Chat;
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
        Some("Draft saved — press Ctrl+N again to clear")
    );

    // Esc leaves the draft: the session's text is restored, not lost.
    press(&mut state, &mut writer, KeyCode::Esc);
    assert!(!state.new_session_draft);
    assert_eq!(state.input_buf.as_str(), "keep me");
}

#[test]
fn daemon_errors_land_in_chat_and_banners_expire_after_eight_seconds() {
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), CliKind::Claude);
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
fn header_ctx_percentage_matches_the_context_command() {
    let mut state = AttachState::new(PathBuf::from("/tmp/repo"), CliKind::Claude);
    let mut run = test_run_record("r1");
    // Cumulative billing counters must not drive the window estimate any more.
    run.cache_read_tokens = 9_999_999;
    run.input_tokens = 9_999_999;
    state.runs = vec![run.clone()];
    state.selected_idx = 0;
    state.buffers.insert(
        "r1".to_owned(),
        vec![
            ChatEntry::User("hello world".to_owned()),
            ChatEntry::Tool {
                role: "worker".to_owned(),
                summary: "read: server.rs".to_owned(),
                is_error: false,
            },
        ],
    );

    let (used, window) = context_usage(&state, &run);
    let expected = context_pct(used, window);
    assert_ne!(expected, "100%", "cache reads must not saturate the bar");

    let header = context_pct_label(&mut state, &run);
    assert_eq!(header, expected, "the header uses the shared estimate");

    let lines = format_context_lines(&context_inputs(&state, &run));
    assert!(
        lines.get(1).is_some_and(|line| line.contains(&expected)),
        "/context reports the same percentage: {lines:?}"
    );

    // The memoized value must stay stable across redraws.
    assert_eq!(context_pct_label(&mut state, &run), expected);
    assert_eq!(context_usage(&state, &run), (used, window));
}

#[test]
fn parses_reload_command_and_rejects_extra_args() {
    let root = Path::new("/tmp/repo");
    assert_eq!(
        parse_input_action("/reload", Some("r1"), root, CliKind::Claude),
        InputAction::Reload
    );
    assert_eq!(
        parse_input_action("  /reload  ", None, root, CliKind::Claude),
        InputAction::Reload
    );
    match parse_input_action("/reload now", Some("r1"), root, CliKind::Claude) {
        InputAction::Notice(msg) => {
            assert!(msg.contains("usage: /reload"), "{msg}");
        }
        other => panic!("expected usage Notice, got {other:?}"),
    }
    // A different command sharing the `/re` prefix must not become /reload.
    assert!(matches!(
        parse_input_action("/replay", Some("r1"), root, CliKind::Claude),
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
        "[defaults]\nworker = \"opencode\"\n",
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

    let mut state = AttachState::new(dir.clone(), CliKind::Claude);
    state.skills = vec![dingo_core::skills::SkillSummary {
        name: "stale-skill".to_owned(),
        description: "old".to_owned(),
        path: PathBuf::from("/tmp/stale/SKILL.md"),
    }];
    state.draft_entries.clear();
    let (mut writer, _peer) = LocalStream::pair().expect("unix stream pair");
    let action = parse_input_action("/reload", None, &dir, CliKind::Claude);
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
    let action = parse_input_action("/reload", None, &dir, CliKind::Claude);
    execute_input_action(action, &mut state, &mut writer);
    let banner = state.banner.clone().unwrap_or_default();
    assert!(banner.starts_with("Reload failed:"), "{banner}");
}
