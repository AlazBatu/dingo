//! All names are invented. `claude` is a script that writes down how it was started and what it
//! hears. In place of `sandbox-exec` another script starts it, so nothing here says that macOS
//! closes a folder: `scripts/ci/probe_private_folders.py` does.

use std::fs;
use std::os::unix::fs::PermissionsExt;

use serde_json::json;

use super::*;
use crate::actor::ActorContext;
use crate::adapter::{AdapterRequest, AgentEvent, CliAdapter, ProgramAgent};
use crate::config::VerifyConfig;
use crate::engine::{
    compact_run, continue_run, execute_run, switch_run_backend, ContinueOptions, RunOptions,
    RunStatus,
};
use crate::permissions::{ApprovalCallback, PermissionPolicy};
use crate::private_workspace::names::{Answer, Answered};
use crate::private_workspace::{KeySource, PrivateWorkspaces};
use crate::sandbox::STAND_IN;
use crate::store::{MemoryKind, RunRecord, SqliteStore};
use crate::tools::{enter_run_context, execute_tool, ToolRunContext};
use crate::workspace::MergePolicy;

pub(crate) const REAL: &str = "Gizem Holding";

/// Whom the user has named as persons.
pub(crate) const PEOPLE: [&str; 2] = ["Ayşe Karaduman", "Kaan Uslutürk"];

/// A real folder with its masked copy, an ordinary project, and the scripts.
pub(crate) struct Desk {
    base: PathBuf,
    pub store: SqliteStore,
}

impl Drop for Desk {
    fn drop(&mut self) {
        STAND_IN.with(|stand_in| stand_in.set(None));
        let _ = fs::remove_dir_all(&self.base);
    }
}

impl Desk {
    pub fn new() -> Self {
        let base = fs::canonicalize(std::env::temp_dir()).unwrap();
        let base = base.join(format!("dingo-pr-{}", uuid::Uuid::new_v4()));
        for folder in ["home/data", "key", REAL, "project"] {
            fs::create_dir_all(base.join(folder)).unwrap();
        }
        let store = SqliteStore::open(&base.join("home/data/state.db")).unwrap();
        let desk = Self { base, store };
        desk.write("key/key", &"0f".repeat(32));
        fs::set_permissions(desk.path("key/key"), fs::Permissions::from_mode(0o600)).unwrap();
        let [ayse, kaan] = PEOPLE;
        let notes = format!("{ayse} aradı.\n{kaan} geldi.\n");
        desk.write(&format!("{REAL}/notlar.md"), &notes);
        desk.write("project/notlar.md", "açık proje\n");
        let ran = desk.path("stand-in.log");
        desk.script(
            "stand-in",
            &format!(
                "printf '%s\\n' \"$2\" >> '{}'\nshift 2\nexec \"$@\"\n",
                ran.display()
            ),
        );
        let log = desk.path("claude.log");
        desk.script(
            "claude",
            &format!(
                "{}\nexport STUB_LOG='{}'\n{{ echo started; printf 'arg %s\\n' \"$@\"; env; }} >> \"$STUB_LOG\"\n\
                 while [ $# -gt 0 ]; do\n[ \"$1\" = --mcp-config ] && cat \"$2\" >> \"$STUB_LOG\"\nshift\ndone\n\
                 converse claude\n",
                include_str!("../../tests/common/live_cli.sh"),
                log.display()
            ),
        );
        let stand_in = desk.path("stand-in").to_str().unwrap().to_owned();
        STAND_IN.with(|it| it.set(Some(Box::leak(stand_in.into_boxed_str()))));
        desk.prepare();
        desk
    }

    fn prepare(&self) {
        let keys = KeySource::File(self.path("key/key"));
        let all = PrivateWorkspaces::with_keys(&self.path("home/data"), keys);
        let answer = |name: &String| Answered {
            name: name.clone(),
            answer: match PEOPLE.contains(&name.as_str()) {
                true => Answer::Person,
                false => Answer::Harmless,
            },
        };
        for _ in 0..4 {
            let made = all.prepare("s1", &self.path(REAL)).unwrap();
            if made.ready {
                let copy = fs::read_to_string(self.work().join("notlar.md")).unwrap();
                assert!(!PEOPLE.iter().any(|name| copy.contains(name)), "{copy}");
                return;
            }
            let names = made.names.open.iter().map(|one| &one.name);
            let answers: Vec<_> = names.map(answer).collect();
            all.answer_names(&made, &answers).unwrap();
        }
        panic!("something stays open");
    }

    pub fn path(&self, path: &str) -> PathBuf {
        self.base.join(path)
    }

    pub fn work(&self) -> PathBuf {
        self.path("home/data/private/s1/work")
    }

    pub fn write(&self, path: &str, text: &str) {
        fs::create_dir_all(self.path(path).parent().unwrap()).unwrap();
        fs::write(self.path(path), text).unwrap();
    }

    pub fn script(&self, name: &str, text: &str) {
        self.write(name, &format!("#!/bin/sh\n{text}"));
        fs::set_permissions(self.path(name), fs::Permissions::from_mode(0o755)).unwrap();
    }

    pub fn claude(&self) -> ProgramAgent {
        ProgramAgent::with_binary(ProviderId::CLAUDE, self.path("claude"))
    }

    /// What `claude` wrote down since the last look.
    pub fn log(&self) -> String {
        let log = self.path("claude.log");
        let text = fs::read_to_string(&log).unwrap_or_default();
        let _ = fs::remove_file(log);
        text
    }

    pub fn options(&self, folder: &Path, role: &str) -> RunOptions {
        RunOptions {
            actor: ActorContext::user(),
            project_root: folder.to_owned(),
            data_dir: self.path("home/data"),
            parent_run_id: None,
            role_name: role.to_owned(),
            prompt: "Listeyi özetle".into(),
            provider: ProviderId::CLAUDE,
            watchdog: None,
            merge_policy: MergePolicy::ManualApproval,
            isolated_worktree: false,
            max_retries: 0,
            max_tool_calls: 80,
            verify: VerifyConfig::default(),
            role_instructions: None,
            watchdog_instructions: None,
            cancel_flag: None,
            permission_policy: PermissionPolicy::default(),
            approval_handler: None,
        }
    }

    pub fn run(&self, options: &RunOptions) -> Result<RunRecord, EngineError> {
        execute_run(&self.store, &self.claude(), None, options, &mut |_| {})
    }

    pub fn go_on(&self, run: &RunRecord) -> Result<RunRecord, EngineError> {
        self.go_on_asking(run, "Devam et", None)
    }

    pub fn go_on_asking(
        &self,
        run: &RunRecord,
        prompt: &str,
        approval_handler: Option<ApprovalCallback>,
    ) -> Result<RunRecord, EngineError> {
        let options = ContinueOptions {
            data_dir: self.path("home/data"),
            follow_up_prompt: prompt.into(),
            watchdog: None,
            max_retries: 0,
            max_tool_calls: 80,
            context_window_tokens: 200_000,
            auto_compact_threshold_pct: 80,
            verify: VerifyConfig::default(),
            role_instructions: None,
            watchdog_instructions: None,
            cancel_flag: None,
            permission_policy: PermissionPolicy::default(),
            approval_handler,
        };
        continue_run(
            &self.store,
            &run.id,
            &self.claude(),
            None,
            &options,
            &mut |_| {},
        )
    }

    /// Fills the context, so that the next turn begins with a summary by the agent.
    fn fill(&self, run: &RunRecord) {
        let seq = self.store.next_event_seq(&run.id).unwrap();
        let usage = AgentEvent::Usage {
            input_tokens: 190_000,
            output_tokens: 1,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            cumulative: false,
        };
        self.store
            .append_event(&run.id, seq, &run.role_name, &usage)
            .unwrap();
    }

    /// What another session of the user gets from one of Dingo's tools.
    fn other_session_asks(&self, tool: &str, input: serde_json::Value) -> String {
        let _run = enter_run_context(ToolRunContext {
            run_id: "other".to_owned(),
            data_dir: self.path("home/data"),
            project_root: self.path("project"),
            read_only: true,
            max_tool_calls: 50,
            cancel_flag: None,
            permission_policy: PermissionPolicy::default(),
            approval_handler: None,
            actor: ActorContext::user(),
        });
        execute_tool(&self.path("project"), tool, &input).output
    }
}

fn starts(log: &str) -> usize {
    log.lines().filter(|line| *line == "started").count()
}

/// Ways in which the folders cannot be closed any more.
type Breaks = fn(&Desk);
const BROKEN: [(&str, Breaks); 6] = [
    ("no record", |desk| {
        fs::remove_file(desk.path("home/data/private-vault/sessions/s1.json")).unwrap();
    }),
    ("a damaged record", |desk| {
        desk.write("home/data/private-vault/sessions/s1.json", "{");
    }),
    ("no vault at all", |desk| {
        fs::remove_dir_all(desk.path("home/data/private-vault")).unwrap();
    }),
    ("questions are open", |desk| {
        let record = desk.path("home/data/private-vault/sessions/s1.json");
        let text = fs::read_to_string(&record).unwrap();
        fs::write(record, text.replace("\"ready\"", "\"asking\"")).unwrap();
    }),
    ("the real folder was moved", |desk| {
        fs::rename(desk.path(REAL), desk.path("moved")).unwrap();
    }),
    ("a file has a second name outside", |desk| {
        fs::hard_link(desk.path(REAL).join("notlar.md"), desk.path("second")).unwrap();
    }),
];

#[test]
fn nothing_starts_when_the_folders_cannot_be_closed() {
    for (how, break_it) in BROKEN {
        let desk = Desk::new();
        let work = desk.work();
        let before = desk.run(&desk.options(&work, "alpha")).unwrap();
        assert_eq!(before.status, RunStatus::Completed, "{how}");
        assert!(desk.log().contains("started"), "{how}: it proves nothing");
        break_it(&desk);

        let marker = desk.path("verified");
        let mut hunter = desk.options(&work, "hunter");
        hunter.verify = vec![format!("touch '{}'", marker.display())].into();
        let mut worktree = hunter.clone();
        worktree.isolated_worktree = true;
        let starts = [
            ("first run", desk.run(&desk.options(&work, "alpha"))),
            ("with checks", desk.run(&hunter)),
            ("with a worktree", desk.run(&worktree)),
            (
                "inside",
                desk.run(&desk.options(&work.join("alt"), "alpha")),
            ),
            ("next turn", desk.go_on(&before)),
            ("next turn after a summary", {
                desk.fill(&before);
                desk.go_on(&before)
            }),
        ];
        // What could not be masked is not stored, not even as a run that has failed.
        let mut at_the_door = 0;
        for (start, ended) in starts {
            let refused = ended.expect_err(&format!("{how}, {start}")).to_string();
            assert!(!refused.contains(REAL), "{how}, {start}: {refused}");
            assert!(!refused.contains("/"), "{how}, {start}: {refused}");
            at_the_door += usize::from(refused.contains(crate::private_chat::NOT_SENT));
        }
        let failed = desk.store.list_runs(10).unwrap();
        let failed = failed.iter().filter(|run| run.id != before.id);
        assert!(failed.clone().all(|run| run.status == RunStatus::Failed));
        assert!(failed.clone().all(|run| run.error.is_some()), "{how}");
        let is_masked = how == "a file has a second name outside";
        assert_eq!(failed.count(), if is_masked { 4 } else { 0 }, "{how}");
        assert_eq!(at_the_door, if is_masked { 0 } else { 4 }, "{how}");

        // What does not come through the engine.
        let request = AdapterRequest {
            prompt: "x".to_owned(),
            working_dir: work.clone(),
            role_instructions: None,
        };
        desk.claude().run(&request, &mut |_| {}).expect_err(how);
        let mut program = Command::new("touch");
        program.arg(&marker).current_dir(&work);
        crate::process::command_output(program).expect_err(how);
        crate::git::command(&work, &["init"]).expect_err(how);

        assert_eq!(desk.log(), "", "{how}");
        assert!(!marker.exists(), "{how}");
        assert!(!work.join(".git").exists(), "{how}");
    }
}

/// The record is fine, but this thread has closed nothing.
#[test]
fn no_way_beside_the_engine_leads_into_a_copy() {
    let desk = Desk::new();
    let work = desk.work();
    let request = AdapterRequest {
        prompt: "x".to_owned(),
        working_dir: work.clone(),
        role_instructions: None,
    };
    desk.claude().run(&request, &mut |_| {}).unwrap_err();
    for provider in [ProviderId::OPENAI, ProviderId::CODEX, ProviderId::OPENCODE] {
        let agent = crate::adapter::adapter_for(provider);
        let refused = agent.run(&request, &mut |_| {}).unwrap_err().to_string();
        assert!(refused.contains("private session"), "{refused}");
    }
    let mut program = Command::new("true");
    program.current_dir(&work);
    crate::process::command_output(program).unwrap_err();
    crate::git::command(&work, &["init"]).unwrap_err();
    assert!(crate::workspace::detect_git_repo(&work).is_none());

    let data = desk.path("home/data");
    let goal = crate::goals::GoalOptions {
        goal: "x".to_owned(),
        allow_no_verify: true,
        ..Default::default()
    };
    let refused = crate::goals::execute_goal_direct(&work, &data, &goal, None).unwrap_err();
    assert!(refused.contains("A goal cannot run"), "{refused}");
    let refused = crate::workflows::execute_workflow_direct(&work, &data, "council", "x", None);
    let refused = refused.unwrap_err().to_string();
    assert!(refused.contains("A workflow cannot run"), "{refused}");
    assert_eq!(desk.log(), "");
}

#[test]
fn only_the_user_starts_a_private_run_and_only_with_claude() {
    let desk = Desk::new();
    let work = desk.work();
    let parent = desk
        .run(&desk.options(&desk.path("project"), "alpha"))
        .unwrap();
    desk.log();
    let mut child = desk.options(&work, "hunter");
    child.parent_run_id = Some(parent.id);
    desk.run(&child).unwrap_err();
    for trigger in ["room", "room_chat", "routine", "routine_chat", "workflow"] {
        let mut options = desk.options(&work, "alpha");
        options.actor.trigger = Some(trigger.to_owned());
        let refused = desk.run(&options).unwrap_err().to_string();
        assert!(
            refused.contains("only you can write"),
            "{trigger}: {refused}"
        );
    }
    let mut other = desk.options(&work, "alpha");
    other.provider = ProviderId::CODEX;
    let codex = ProgramAgent::with_binary(ProviderId::CODEX, desk.path("claude"));
    let refused = execute_run(&desk.store, &codex, None, &other, &mut |_| {}).unwrap_err();
    assert!(
        refused.to_string().contains("only with Claude Code"),
        "{refused}"
    );
    assert_eq!(desk.log(), "");

    // A Watchdog with another agent is left out, and the user hears of it.
    let watchdog = ProgramAgent::with_binary(ProviderId::OPENCODE, desk.path("claude"));
    let hunter = desk.options(&work, "hunter");
    let run = execute_run(
        &desk.store,
        &desk.claude(),
        Some(&watchdog),
        &hunter,
        &mut |_| {},
    );
    let run = run.unwrap();
    assert_eq!(run.status, RunStatus::Completed, "{:?}", run.error);
    let log = desk.log();
    assert_eq!(starts(&log), 1, "{log}");
    let events = desk.store.list_events(&run.id).unwrap();
    let is_told = |event: &AgentEvent| matches!(event, AgentEvent::TextDelta { text } if text.contains("nobody reviewed"));
    assert!(events.iter().any(|stored| is_told(&stored.event)));

    // A change in the middle leaves the conversation as it is.
    let run = desk.run(&desk.options(&work, "alpha")).unwrap();
    desk.store.set_session_id(&run.id, "talk").unwrap();
    switch_run_backend(&desk.store, &run.id, ProviderId::CODEX, None).unwrap_err();
    let kept = desk.store.get_run(&run.id).unwrap().unwrap();
    assert_eq!(kept.provider, ProviderId::CLAUDE);
    assert_eq!(kept.session_id.as_deref(), Some("talk"));
}

/// Every place that instructions, servers and notes come from has a name to look for.
#[test]
fn a_private_run_gets_nothing_from_elsewhere() {
    let name = "private_run::tests::a_private_run_gets_nothing_from_elsewhere";
    let Some(home) = crate::test_home::enter(name) else {
        return;
    };
    let desk = Desk::new();
    let bait = |name: &str| format!("Uydurma{name}4711");
    let put = |path: &str, text: String| {
        fs::create_dir_all(home.join(path).parent().unwrap()).unwrap();
        fs::write(home.join(path), text).unwrap();
    };
    let server = json!({"mcpServers": {bait("Sunucu"): {"command": bait("Komut")}}}).to_string();
    put(".dingo/mcp.json", server.clone());
    desk.write("project/.mcp.json", &server);
    put(
        ".dingo/roles/alpha.md",
        format!("---\nname: alpha\n---\n{}", bait("Rol")),
    );
    put(
        ".dingo/roles/hunter.md",
        format!("---\nname: hunter\n---\n{}", bait("Rol")),
    );
    put(
        ".dingo/roles/ozel.md",
        format!("---\nname: ozel\ndescription: {}\n---\nx", bait("OzelRol")),
    );
    put(
        ".claude/skills/x/SKILL.md",
        format!("---\nname: x\ndescription: {}\n---\nx", bait("Beceri")),
    );
    desk.write("AGENTS.md", &bait("Ustteki"));
    desk.write("home/data/AGENTS.md", &bait("Ustteki"));
    let picture = format!("home/data/attachments/draft/{}.png", bait("Resim"));
    desk.write(&picture, "png");

    let other = desk.path("project");
    let mut told = desk.options(&other, "alpha");
    told.prompt = bait("Baslik").into();
    told.role_instructions = Some(bait("Rol"));
    let mut others = [desk.run(&told).unwrap()];
    others[0].id = "eski".to_owned();
    others[0].name = Some(bait("AdiVar"));
    others[0].summary = Some(bait("Ozet"));
    desk.store.insert_run(&others[0]).unwrap();
    let work = desk.work();
    for (kind, title) in [
        (MemoryKind::Decision, "Bellek"),
        (MemoryKind::Handoff, "Devir"),
    ] {
        // Also under the folder of the copy, should one be there from anywhere.
        let title = bait(title);
        let add = |root: &Path| {
            let added = (desk.store).add_memory(root, None, kind, &title, &title, &[], &[], true);
            added.map(drop)
        };
        add(&other).unwrap();
        add(&work).unwrap_err();
        let columns = "run_id, kind, title, body, pinned, created_at_ms, updated_at_ms, source";
        let copied = format!(
            "INSERT INTO memories(project_root, {columns}) SELECT ?1, {columns} FROM memories WHERE title = ?2"
        );
        let db = rusqlite::Connection::open(desk.path("home/data/state.db")).unwrap();
        let folder = crate::store::canonical_project_key(&work);
        assert_eq!(db.execute(&copied, [&folder, &title]).unwrap(), 1);
    }
    // As the daemon does it, where the user can answer and the tools of Dingo are there.
    let yes: ApprovalCallback = std::sync::Arc::new(|_| true);
    told.approval_handler = Some(yes.clone());
    desk.run(&told).unwrap();
    let ordinary = desk.log();
    assert!(ordinary.contains("dingo_session"), "{ordinary}");
    for name in ["Rol", "OzelRol", "Beceri", "Sunucu", "Bellek", "Ozet"] {
        assert!(
            ordinary.contains(&bait(name)),
            "{name} is no bait: {ordinary}"
        );
    }
    let memories = |root: &Path| desk.store.list_memories(root, None, 50).unwrap().len();
    let (of_copy, of_other) = (memories(&work), memories(&other));

    for (role, trigger) in [("alpha", None), ("alpha", Some("user")), ("hunter", None)] {
        let mut options = desk.options(&work, role);
        options.prompt = format!("Özetle [image: {}]", desk.path(&picture).display()).into();
        options.actor.trigger = trigger.map(str::to_owned);
        options.role_instructions = Some(bait("Rol"));
        options.watchdog_instructions = Some(bait("Rol"));
        options.watchdog = Some(ProviderId::CLAUDE);
        options.approval_handler = trigger.map(|_| yes.clone());
        options.max_retries = 1;
        let watchdog = desk.claude();
        let run = |options: &RunOptions| {
            execute_run(
                &desk.store,
                &desk.claude(),
                Some(&watchdog),
                options,
                &mut |_| {},
            )
        };
        let ended = run(&options);
        // The script gives no verdict, so the review of the hunter ends in a no.
        let run = match ended {
            Ok(run) => run,
            Err(err) => panic!("{role}: {err}"),
        };
        let first = desk.log();
        desk.fill(&run);
        desk.go_on_asking(&run, "Devam et", trigger.map(|_| yes.clone()))
            .unwrap();
        let next = desk.log();
        // The hunter has two tries with a review each. The next turn has a summary before it.
        assert_eq!(
            starts(&first),
            if role == "hunter" { 4 } else { 1 },
            "{role}"
        );
        assert_eq!(starts(&next), 2, "{role}");
        for log in [&first, &next] {
            assert!(!log.contains("Uydurma"), "{role}: {log}");
            assert!(!log.contains(REAL), "{role}: {log}");
            assert!(!log.contains("dingo_session"), "{role}: {log}");
            for said in [
                "arg --strict-mcp-config",
                "{\"mcpServers\":{}}",
                "ENABLE_CLAUDEAI_MCP_SERVERS=false",
                "\"disableClaudeAiConnectors\":true",
                "\"disableAllHooks\":true",
                "CLAUDE_CODE_DISABLE_CLAUDE_MDS=1",
                "CLAUDE_CODE_DISABLE_AUTO_MEMORY=1",
                "Özetle",
            ] {
                let is_said = log
                    .replace([' ', '\n'], "")
                    .contains(&said.replace(' ', ""));
                assert!(is_said || said == "Özetle", "{role}: no {said} in {log}");
            }
            for tool in [
                "Agent",
                "Task,",
                "Skill",
                "RemoteTrigger",
                "Workflow",
                "SendMessage",
            ] {
                let tools = log
                    .lines()
                    .find(|line| line.starts_with("arg Bash,"))
                    .unwrap();
                assert!(!tools.contains(tool), "{tools}");
            }
        }
        assert!(first.contains("Özetle"), "{first}");
        let events = desk.store.list_events(&run.id).unwrap();
        let events = serde_json::to_string(&events.iter().map(|e| &e.event).collect::<Vec<_>>());
        assert!(events.unwrap().contains(NO_PICTURES));
        compact_run(&desk.store, &run.id).unwrap();
        let note = |why| crate::memory::capture_run_handoff(&desk.store, &run.id, why);
        assert!(note("manual").is_err() && note("run_finished").unwrap().is_none());
        // The turn after it gets the digest as it is, with the first message in it.
        desk.go_on_asking(&run, "Devam et", trigger.map(|_| yes.clone()))
            .unwrap();
        let after = desk.log();
        assert!(after.contains("Compacted context"), "{role}: {after}");
        assert!(!after.contains("Uydurma"), "{role}: {after}");
        assert_ne!(run.status, RunStatus::ReadyForMerge);
    }
    assert_eq!((memories(&work), memories(&other)), (of_copy, of_other));
    assert!(!work.join(".remember").exists() && !work.join(".git").exists());
}

/// An ordinary run is there to show that each question finds something.
#[test]
fn other_sessions_do_not_see_a_private_chat() {
    let desk = Desk::new();
    let run = |folder: &Path, prompt: &str| {
        let mut options = desk.options(folder, "alpha");
        options.prompt = format!("Uydurmasoz {prompt}").into();
        desk.run(&options).unwrap()
    };
    let open = run(&desk.path("project"), "AcikSohbet");
    let private = run(&desk.work(), "GizliSohbet");
    let check = |when: &str| {
        for (tool, input) in [
            ("list_runs", json!({})),
            ("session_search", json!({"query": "Uydurmasoz"})),
            ("session_search", json!({"query": "GizliSohbet"})),
            ("memory_search", json!({"query": "GizliSohbet"})),
            ("memory_search", json!({"query": "Uydurmasoz"})),
            ("read_run_logs", json!({"run_id": private.id})),
            ("read_subagent", json!({"run_id": private.id})),
            ("wait_subagent", json!({"run_id": private.id})),
        ] {
            let said = desk.other_session_asks(tool, input.clone());
            // A tool may repeat what it was asked.
            let said = said.replace("\"query\": \"GizliSohbet\"", "");
            assert!(
                !said.contains("GizliSohbet"),
                "{when}, {tool} {input}: {said}"
            );
        }
        let recent = desk.store.recent_bot_runs("alpha", None, 1).unwrap();
        assert_eq!(recent[0].id, open.id, "{when}");
    };
    check("while it is there");
    for (tool, input) in [
        ("list_runs", json!({})),
        ("session_search", json!({"query": "Uydurmasoz"})),
        ("read_run_logs", json!({"run_id": open.id})),
    ] {
        let said = desk.other_session_asks(tool, input);
        assert!(said.contains(&open.id), "{tool}: {said}");
    }
    // The user goes on seeing it.
    let all = desk.store.list_runs(10).unwrap();
    assert!(all.iter().any(|run| run.id == private.id));
    let found = desk.store.search_runs("GizliSohbet", 10).unwrap();
    assert_eq!(found.len(), 1);
    let keys = KeySource::File(desk.path("key/key"));
    let workspaces = PrivateWorkspaces::with_keys(&desk.path("home/data"), keys);
    workspaces.delete("s1").unwrap();
    check("when the copy is deleted");
}

#[test]
fn the_places_with_copies_are_closed_and_what_the_agent_needs_is_open() {
    let name =
        "private_run::tests::the_places_with_copies_are_closed_and_what_the_agent_needs_is_open";
    let Some(home) = crate::test_home::enter(name) else {
        return;
    };
    let desk = Desk::new();
    let start = Start {
        run_id: "r1",
        data_dir: &desk.path("home/data"),
        project_root: &desk.work(),
        provider: ProviderId::CLAUDE,
        parent: None,
        trigger: None,
    };
    let place = Place::enter(&start).unwrap();
    let private = global_sandbox().private;
    for closed in [
        desk.path(REAL),
        desk.path("home/data/private-vault"),
        desk.path("home/data/state.db"),
        desk.path("home/data/state.db-wal"),
        desk.path("home/data/attachments/draft/a.png"),
        desk.path("home/data/backups/new.db"),
        desk.path("home/data/trash"),
        desk.path("home/data/worktrees/x"),
        desk.path("home/data/private"),
        desk.path("home/data/private/s1"),
        desk.path("home/data/private/s2/work/a.md"),
        home.join(".claude/projects"),
        home.join(".claude/projects")
            .join(claude_name(&desk.path(REAL))),
        home.join(".claude/history.jsonl"),
        home.join(".claude/file-history/a/b"),
        home.join("Library/WebKit/com.baturella.dingo/WebsiteData/a"),
        std::env::temp_dir().join("dingo-jobs/other/a.log"),
    ] {
        assert!(private.holds(&closed), "{}", closed.display());
    }
    for open in [
        desk.work(),
        desk.work().join("new.md"),
        desk.path("home/data/shims/nohup"),
        desk.path("project"),
        home.join(".claude.json"),
        home.join(".claude/projects")
            .join(claude_name(&desk.work())),
        std::env::temp_dir().join("dingo-jobs/r1/a.log"),
    ] {
        assert!(!private.holds(&open), "{}", open.display());
    }
    place
        .check_exec_dir(&desk.path("home/data"), &desk.work())
        .unwrap();
    place
        .check_exec_dir(&desk.path("home/data"), &desk.path("project"))
        .unwrap_err();

    // 65 is a profile that does not compile. Inside another sandbox a good one ends with 71.
    STAND_IN.with(|stand_in| stand_in.set(None));
    let tried = crate::sandbox::confined(Command::new("/usr/bin/true"))
        .unwrap()
        .output()
        .unwrap();
    assert!(matches!(tried.status.code(), Some(0 | 71)), "{tried:?}");

    drop(place);
    assert!(!is_private());
}

/// Also when the agent has made one in its copy, whose settings could name programs.
#[test]
fn a_private_run_needs_and_makes_no_repository() {
    let desk = Desk::new();
    let work = desk.work();
    let mut options = desk.options(&work, "hunter");
    options.isolated_worktree = true;
    options.merge_policy = MergePolicy::AutoMerge;
    options.verify = vec!["touch checked".to_owned()].into();
    let run = desk.run(&options).unwrap();
    assert_eq!(run.status, RunStatus::Completed, "{:?}", run.error);
    assert_eq!((&run.worktree_path, &run.branch_name), (&None, &None));
    assert!(work.join("checked").exists());
    assert!(!work.join(".git").exists());

    let git = |args: &[&str]| {
        let mut git = Command::new("git");
        git.current_dir(&work)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"]);
        let out = git.args(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    git(&["init", "-q"]);
    git(&["commit", "-q", "--allow-empty", "-m", "a"]);
    let state = || (git(&["worktree", "list"]), git(&["for-each-ref"]));
    let before = state();
    assert_eq!(desk.go_on(&run).unwrap().status, RunStatus::Completed);
    let second = desk.run(&options).unwrap();
    assert_eq!(second.status, RunStatus::Completed, "{:?}", second.error);
    assert_eq!(state(), before);
    for run in [run, second] {
        assert!(desk.store.list_checkpoints(&run.id).unwrap().is_empty());
    }
}

#[test]
fn an_ordinary_run_starts_claude_as_before() {
    let desk = Desk::new();
    let run = desk
        .run(&desk.options(&desk.path("project"), "alpha"))
        .unwrap();
    let log = desk.log();
    for flag in [
        "--strict-mcp-config",
        "--tools",
        "--disable-slash-commands",
        "--no-chrome",
        "ENABLE_CLAUDEAI_MCP_SERVERS",
        "CLAUDE_CODE_DISABLE_",
        "disableAllHooks",
        "private session",
    ] {
        assert!(!log.contains(flag), "{flag}: {log}");
    }
    assert!(log.contains("You are Dingo's Main Alpha"), "{log}");
    let memories = desk
        .store
        .list_memories(&run.project_root, None, 5)
        .unwrap();
    assert_eq!(memories.len(), 1, "the handoff note");
}

#[test]
fn claude_names_its_folders_like_this() {
    let name = |path: &str| claude_name(Path::new(path));
    assert_eq!(name("/no/Müşteri Verisi_1.b"), "-no-M--teri-Verisi-1-b");
    assert_eq!(name("/no/😀"), "-no---");
}

#[test]
fn marks_for_pictures_are_taken_out() {
    let (text, any) = without_pictures("a [image: /x/b.png] c [image: open");
    assert_eq!((text.as_str(), any), ("a  c [image: open", true));
    assert_eq!(without_pictures("a"), ("a".to_owned(), false));
}
