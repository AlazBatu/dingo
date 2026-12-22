mod common;

use std::fs;
use std::path::PathBuf;

use common::offline_opencode_stub;
use dingo_core::adapter::{AdapterRequest, AgentEvent, CliAdapter, CliKind, OpenCodeAdapter};
use dingo_core::engine::RunStatus;
use dingo_core::store::{RunRecord, SqliteStore};
use dingo_core::workspace::MergePolicy;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn make_run(
    id: &str,
    name: &str,
    role: &str,
    parent: Option<&str>,
    project_root: PathBuf,
) -> RunRecord {
    RunRecord {
        routing: None,
        bot_id: None,
        bot_revision_id: None,
        project_id: None,
        trigger: None,
        id: id.to_owned(),
        parent_run_id: parent.map(str::to_owned),
        role_name: role.to_owned(),
        project_root,
        prompt: "delegate audit to child".to_owned(),
        worker: CliKind::OpenCode,
        reviewer: None,
        status: RunStatus::Running,
        merge_policy: MergePolicy::default(),
        input_tokens: 0,
        output_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        session_id: None,
        compacted_context: None,
        context_used: None,
        created_at_ms: 1_700_000_000_000,
        updated_at_ms: 1_700_000_000_000,
        summary: None,
        error: None,
        worktree_path: None,
        branch_name: None,
        base_branch: None,
        name: Some(name.to_owned()),
    }
}

#[test]
fn opencode_orchestrator_denies_native_subagent_and_tracks_parent_child_run() {
    let tmp = TempDir::new("dingo-oc-subagent");
    let db_path = tmp.0.join("state.db");
    let store = SqliteStore::open(&db_path).expect("open store");

    let parent_id = "parent-opencode-run-001";
    store
        .insert_run(&make_run(
            parent_id,
            "Zephyr-OC",
            "orchestrator",
            None,
            tmp.0.clone(),
        ))
        .expect("insert parent run");

    // Portable fake `opencode` binary that captures OPENCODE_CONFIG_CONTENT and emits JSON lines.
    let cfg_dump = tmp.0.join("opencode_cfg.json");
    let fake_bin = offline_opencode_stub().to_path_buf();
    std::env::set_var("DINGO_STUB_CFG_DUMP", &cfg_dump);
    std::env::set_var("DINGO_STUB_TEXT", "delegating via dingo dispatch --parent");

    let adapter = OpenCodeAdapter::with_binary(fake_bin);
    let req = AdapterRequest {
        prompt: "Audit with a child subagent via dingo dispatch --parent".to_owned(),
        working_dir: tmp.0.clone(),
        role_instructions: None,
    };

    let mut seen_text = String::new();
    let run_result = adapter.run(&req, &mut |ev| {
        if let AgentEvent::TextDelta { text } = ev {
            seen_text.push_str(&text);
        }
    });
    std::env::remove_var("DINGO_STUB_CFG_DUMP");
    std::env::remove_var("DINGO_STUB_TEXT");
    run_result.expect("fake opencode adapter run");
    assert!(seen_text.contains("dingo dispatch --parent"));

    // Verify OpenCode received config denying native `subagent` and `task` tools.
    let raw_cfg = fs::read_to_string(&cfg_dump).expect("read dumped OPENCODE_CONFIG_CONTENT");
    let parsed: serde_json::Value = serde_json::from_str(&raw_cfg).expect("parse config json");
    assert_eq!(parsed["permission"]["subagent"], "deny");
    assert_eq!(parsed["permission"]["task"], "deny");
    if let Some(mcp) = parsed.get("mcp") {
        assert!(mcp.is_object(), "mcp key must be an object when present");
    }

    // Simulate `dingo dispatch --parent <parent_id>` child creation and verify tracking + cancel.
    let child_id = "child-opencode-run-001";
    store
        .insert_run(&make_run(
            child_id,
            "Audit-Child",
            "worker",
            Some(parent_id),
            tmp.0.clone(),
        ))
        .expect("insert child run");

    let child = store.get_run(child_id).expect("get child").expect("exists");
    assert_eq!(child.parent_run_id.as_deref(), Some(parent_id));

    let all_runs = store.list_runs(50).expect("list runs");
    let children: Vec<_> = all_runs
        .into_iter()
        .filter(|r| r.parent_run_id.as_deref() == Some(parent_id))
        .collect();
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].id, child_id);

    store
        .transition_run_status(
            child_id,
            RunStatus::Cancelled,
            Some("cancelled by user"),
            None,
        )
        .expect("cancel child");
    let cancelled = store.get_run(child_id).expect("get child").expect("exists");
    assert_eq!(cancelled.status, RunStatus::Cancelled);
}
