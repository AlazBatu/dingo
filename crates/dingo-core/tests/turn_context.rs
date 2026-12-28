//! What a session hears again with every message: the time, and otherwise only what has changed.

use std::cell::{Cell, RefCell};
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

use dingo_core::actor::ActorContext;
use dingo_core::adapter::{AdapterError, AdapterRequest, AgentEvent, CliAdapter, ProviderId};
use dingo_core::clock::{with_time_source, FixedClock};
use dingo_core::config::create_role;
use dingo_core::engine::{
    compact_run_with_adapter, continue_run, execute_run, ContinueOptions, RunOptions,
};
use dingo_core::permissions::PermissionPolicy;
use dingo_core::rewind::rewind_run_with_options;
use dingo_core::store::{MemoryKind, SqliteStore};
use dingo_core::workspace::MergePolicy;

#[path = "common/isolated_home.rs"]
mod isolated_home;

/// Counts its sessions, and remembers what it was sent.
struct Agent {
    remembers: bool,
    prompts: RefCell<Vec<String>>,
    sessions: Cell<u32>,
    /// What the next turn does instead of answering.
    next: Cell<Next>,
}

#[derive(Clone, Copy, PartialEq)]
enum Next {
    Answer,
    Fail,
    Shorten,
    StartAnew,
}

impl CliAdapter for Agent {
    fn kind(&self) -> ProviderId {
        ProviderId::CLAUDE
    }

    fn keeps_context(&self, _session_id: &str, _live: bool) -> bool {
        self.remembers
    }

    fn run(
        &self,
        request: &AdapterRequest,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<(), AdapterError> {
        self.run_with_session(request, None, on_event)
    }

    fn run_with_session(
        &self,
        request: &AdapterRequest,
        resume: Option<&str>,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<(), AdapterError> {
        self.prompts.borrow_mut().push(request.prompt.clone());
        let next = self.next.replace(Next::Answer);
        let session = match resume.filter(|_| next != Next::StartAnew) {
            Some(session) => session.to_owned(),
            None => {
                self.sessions.set(self.sessions.get() + 1);
                format!("session-{}", self.sessions.get())
            }
        };
        on_event(AgentEvent::Started {
            cli: ProviderId::CLAUDE,
            model: Some("claude-opus-5-6".to_owned()),
            session_id: Some(session),
        });
        if next == Next::Fail {
            return Err(AdapterError::ExecutionFailed("out of order".to_owned()));
        }
        if next == Next::Shorten {
            on_event(dingo_core::adapter::shortened("Claude"));
        }
        on_event(AgentEvent::TextDelta {
            text: "Done.".to_owned(),
        });
        Ok(())
    }
}

/// A session of Alpha in a project with notes, roles and other sessions.
struct Session {
    folder: PathBuf,
    project: PathBuf,
    data: PathBuf,
    store: SqliteStore,
    agent: Agent,
    run: String,
    now: Cell<i64>,
}

const START: i64 = 1_798_000_000_000;
const ROUTING: &str = "Pack routing (";
const ROLES: &str = "Custom roles (";
const MEMORY: &str = "Project memory index (";
const BOT: &str = "Bot Alpha (revision";
const OTHERS: &str = "Sessions under your bot profile (";

impl Drop for Session {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.folder);
    }
}

impl Session {
    fn begin() -> Self {
        Self::begin_with(true)
    }

    fn begin_with(remembers: bool) -> Self {
        let folder = std::env::temp_dir().join(format!("dingo-turn-{}", uuid::Uuid::new_v4()));
        let (project, data) = (folder.join("project"), folder.join("data"));
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&data).unwrap();
        let git = Command::new("git")
            .args(["init", "-q"])
            .arg(&project)
            .status();
        assert!(git.unwrap().success());
        let store = SqliteStore::open(&data.join("state.db")).unwrap();
        for at in 0..8 {
            let title = format!("Decision {at}: keep the write-ahead log on for every reader");
            let tags = ["storage".to_owned(), "sqlite".to_owned()];
            store
                .add_memory(
                    &project,
                    None,
                    MemoryKind::Decision,
                    &title,
                    "Because.",
                    &tags,
                    &[],
                    true,
                )
                .unwrap();
        }
        let body = "Work with care.";
        create_role(
            &project,
            false,
            "designer",
            "Draws screens",
            body,
            None,
            None,
        )
        .unwrap();
        create_role(
            &project,
            false,
            "tester",
            "Writes regression tests",
            body,
            None,
            None,
        )
        .unwrap();
        let mut session = Self {
            folder,
            project,
            data,
            store,
            agent: Agent {
                remembers,
                prompts: RefCell::default(),
                sessions: Cell::new(0),
                next: Cell::new(Next::Answer),
            },
            run: String::new(),
            now: Cell::new(START),
        };
        for at in 0..6 {
            session.start(&format!("Look into report {at} and say what stands in it"));
        }
        session.agent.prompts.borrow_mut().clear();
        session.run = session.start("First question");
        session
    }

    fn start(&self, prompt: &str) -> String {
        let options = RunOptions {
            actor: ActorContext::user(),
            project_root: self.project.clone(),
            data_dir: self.data.clone(),
            parent_run_id: None,
            role_name: "alpha".to_owned(),
            prompt: prompt.to_owned().into(),
            provider: ProviderId::CLAUDE,
            watchdog: None,
            merge_policy: MergePolicy::ManualApproval,
            isolated_worktree: false,
            max_retries: 0,
            max_tool_calls: 20,
            verify: Default::default(),
            role_instructions: None,
            watchdog_instructions: None,
            cancel_flag: None,
            permission_policy: PermissionPolicy::default(),
            approval_handler: None,
        };
        self.at_a_later_time(|| {
            execute_run(&self.store, &self.agent, None, &options, &mut |_| {})
                .unwrap()
                .id
        })
    }

    /// Time goes on between two messages, so what tells an age would differ.
    fn at_a_later_time<R>(&self, act: impl FnOnce() -> R) -> R {
        self.now.set(self.now.get() + 26 * 60 * 60 * 1000);
        with_time_source(Arc::new(FixedClock::new(self.now.get(), 10_800)), act)
    }

    /// Sends a message, and returns what stood before it.
    fn say(&self, message: &str) -> String {
        let options = ContinueOptions {
            data_dir: self.data.clone(),
            follow_up_prompt: message.to_owned().into(),
            watchdog: None,
            max_retries: 0,
            max_tool_calls: 20,
            context_window_tokens: 200_000,
            auto_compact_threshold_pct: 80,
            verify: Default::default(),
            role_instructions: None,
            watchdog_instructions: None,
            cancel_flag: None,
            permission_policy: PermissionPolicy::default(),
            approval_handler: None,
        };
        self.at_a_later_time(|| {
            continue_run(
                &self.store,
                &self.run,
                &self.agent,
                None,
                &options,
                &mut |_| {},
            )
            .unwrap()
        });
        self.last()
    }

    fn last(&self) -> String {
        let prompts = self.agent.prompts.borrow();
        let prompt = prompts.last().unwrap();
        let end = ["User follow-up (at", "First question", "Compacted context"]
            .iter()
            .filter_map(|start| prompt.find(start))
            .min();
        prompt[..end.unwrap()].to_owned()
    }
}

#[track_caller]
fn is_full(context: &str) {
    for part in [ROUTING, ROLES, MEMORY, BOT, OTHERS, "Current time: "] {
        assert!(context.contains(part), "{part} is missing in:\n{context}");
    }
}

#[track_caller]
fn is_short(context: &str) {
    assert!(context.contains("Current time: "), "{context}");
    for part in [ROUTING, ROLES, MEMORY, BOT, OTHERS] {
        assert!(!context.contains(part), "{part} came again in:\n{context}");
    }
}

#[test]
fn a_message_adds_little_when_nothing_has_changed() {
    let session = Session::begin();
    let mut sizes = vec![session.last().len()];
    is_full(&session.last());
    for at in 2..=10 {
        sizes.push(session.say(&format!("Message {at}")).len());
    }
    println!("context bytes of messages 1 to 10: {sizes:?}");
    assert!(sizes[0] > 2000, "{sizes:?}");
    assert!(sizes[1..].iter().all(|size| *size < 400), "{sizes:?}");
    is_short(&session.last());
}

#[test]
fn what_changed_comes_again_and_the_rest_does_not() {
    let session = Session::begin();
    let body = "Work with care.";
    create_role(
        &session.project,
        false,
        "writer",
        "Writes the manual",
        body,
        None,
        None,
    )
    .unwrap();
    let context = session.say("Second");
    assert!(context.contains("`writer`"), "{context}");
    assert!(
        context.contains("`tester`"),
        "the whole part comes again: {context}"
    );
    for part in [ROUTING, MEMORY, BOT, OTHERS] {
        assert!(!context.contains(part), "{part} came again in:\n{context}");
    }
    is_short(&session.say("Third"));
}

#[test]
fn the_agent_hears_that_a_part_is_gone() {
    let session = Session::begin();
    fs::remove_dir_all(session.project.join(".dingo/roles")).unwrap();
    let context = session.say("Second");
    assert!(context.contains("No longer there"), "{context}");
    assert!(context.contains("Custom roles"), "{context}");
    let context = session.say("Third");
    assert!(
        !context.contains("Custom roles"),
        "once is enough: {context}"
    );
}

#[test]
fn a_new_conversation_hears_everything() {
    let session = Session::begin();
    is_short(&session.say("Second"));
    rewind_run_with_options(&session.store, &session.run, 1, false).unwrap();
    is_full(&session.say("After undo"));
    is_short(&session.say("Third"));
    compact_run_with_adapter(&session.store, &session.run, None).unwrap();
    is_full(&session.say("After compaction"));
}

#[test]
fn everything_comes_again_when_the_agent_may_not_have_it() {
    for next in [Next::Shorten, Next::StartAnew, Next::Fail] {
        let session = Session::begin();
        session.agent.next.set(next);
        is_short(&session.say("Second"));
        is_full(&session.say("Third"));
        is_short(&session.say("Fourth"));
    }
}

#[test]
fn another_model_hears_everything() {
    let session = Session::begin();
    let model = Some("claude-sonnet-5-6".to_owned());
    let set = |routing: &mut dingo_core::config::RoleModelConfig| routing.model = model;
    session.store.update_routing(&session.run, set).unwrap();
    is_full(&session.say("Second"));
    is_short(&session.say("Third"));
}

#[test]
fn an_agent_that_does_not_tell_what_it_forgets_hears_everything() {
    let session = Session::begin_with(false);
    is_full(&session.say("Second"));
    is_full(&session.say("Third"));
}

#[test]
fn a_damaged_or_missing_record_does_no_harm() {
    let session = Session::begin();
    let record = session
        .data
        .join(format!("turn-context/{}.json", session.run));
    fs::write(&record, "{").unwrap();
    is_full(&session.say("Second"));
    fs::remove_file(&record).unwrap();
    is_full(&session.say("Third"));
}
