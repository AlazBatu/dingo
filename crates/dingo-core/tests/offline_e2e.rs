//! Offline end-to-end tests for `execute_run`: real temp git repo, real verify
//! commands, scripted adapters. No network, no env mutation, no sleeps.

use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use dingo_core::adapter::{AdapterError, AdapterRequest, AgentEvent, CliAdapter, ProviderId};
use dingo_core::engine::{
    continue_run, execute_run, switch_run_backend, ContinueOptions, RunOptions, RunProgress,
    RunStatus,
};
use dingo_core::permissions::PermissionPolicy;
use dingo_core::store::SqliteStore;
use dingo_core::workspace::MergePolicy;

#[path = "common/isolated_home.rs"]
mod isolated_home;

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

fn init_repo() -> TempDir {
    let repo = TempDir::new("dingo-e2e-repo");
    git(&repo.0, &["init", "-b", "main"]);
    fs::write(repo.0.join("README.md"), "# repo\n").expect("write readme");
    git(&repo.0, &["add", "."]);
    git(
        &repo.0,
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
    repo
}

/// Scripted adapter: optionally writes a file into the working dir and/or
/// raises a cancel flag, then emits a fixed event batch.
struct Scripted {
    write: Option<(&'static str, &'static str)>,
    cancel: Option<Arc<AtomicBool>>,
    calls: RefCell<u32>,
}

impl Scripted {
    fn new(write: Option<(&'static str, &'static str)>) -> Self {
        Self {
            write,
            cancel: None,
            calls: RefCell::new(0),
        }
    }
}

impl CliAdapter for Scripted {
    fn kind(&self) -> ProviderId {
        ProviderId::OPENCODE
    }

    fn run(
        &self,
        request: &AdapterRequest,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<(), AdapterError> {
        *self.calls.borrow_mut() += 1;
        if let Some((name, content)) = self.write {
            fs::write(request.working_dir.join(name), content)?;
        }
        if let Some(flag) = &self.cancel {
            flag.store(true, Ordering::SeqCst);
        }
        on_event(AgentEvent::Started {
            cli: ProviderId::OPENCODE,
            model: Some("scripted".to_owned()),
            session_id: None,
        });
        on_event(AgentEvent::TextDelta {
            text: "scripted done".to_owned(),
        });
        on_event(AgentEvent::Usage {
            input_tokens: 7,
            output_tokens: 3,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            cumulative: false,
        });
        on_event(AgentEvent::Completed { summary: None });
        Ok(())
    }
}

/// Adapter that records the prompt and resume session it was invoked with, so tests can
/// assert what a switched-in backend actually receives. No network, no sleeps.
struct Recording {
    kind: ProviderId,
    prompts: RefCell<Vec<String>>,
    resumed: RefCell<Vec<Option<String>>>,
}

impl Recording {
    fn new(kind: ProviderId) -> Self {
        Self {
            kind,
            prompts: RefCell::new(Vec::new()),
            resumed: RefCell::new(Vec::new()),
        }
    }
}

impl CliAdapter for Recording {
    fn kind(&self) -> ProviderId {
        self.kind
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
        resume_session_id: Option<&str>,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<(), AdapterError> {
        self.prompts.borrow_mut().push(request.prompt.clone());
        self.resumed
            .borrow_mut()
            .push(resume_session_id.map(ToOwned::to_owned));
        on_event(AgentEvent::Started {
            cli: self.kind,
            model: Some("scripted".to_owned()),
            session_id: Some("new-backend-session".to_owned()),
        });
        on_event(AgentEvent::TextDelta {
            text: "follow-up done".to_owned(),
        });
        on_event(AgentEvent::Completed { summary: None });
        Ok(())
    }
}

fn options(
    repo: &TempDir,
    data: &TempDir,
    verify: &[&str],
    isolated: bool,
    cancel: Option<Arc<AtomicBool>>,
) -> RunOptions {
    RunOptions {
        actor: dingo_core::actor::ActorContext::user(),
        project_root: repo.0.clone(),
        data_dir: data.0.clone(),
        parent_run_id: None,
        role_name: "hunter".to_owned(),
        prompt: "do the thing".to_owned(),
        provider: ProviderId::OPENCODE,
        watchdog: None,
        merge_policy: MergePolicy::ManualApproval,
        isolated_worktree: isolated,
        max_retries: 0,
        max_tool_calls: 80,
        verify: verify
            .iter()
            .map(|s| (*s).to_owned())
            .collect::<Vec<_>>()
            .into(),
        role_instructions: None,
        watchdog_instructions: None,
        cancel_flag: cancel,
        permission_policy: PermissionPolicy::default(),
        approval_handler: None,
    }
}

#[test]
fn success_path_reaches_ready_for_merge_with_passing_verification() {
    let repo = init_repo();
    let data = TempDir::new("dingo-e2e-data");
    let store = SqliteStore::open_in_memory().expect("store");
    let provider = Scripted::new(Some(("feature.txt", "hello\n")));

    let record = execute_run(
        &store,
        &provider,
        None,
        // Single cross-platform git commands avoid Unix-only `test`/`true` shell builtins.
        &options(
            &repo,
            &data,
            &["git grep --untracked -q hello -- feature.txt"],
            true,
            None,
        ),
        &mut |_| {},
    )
    .expect("execute run");

    assert_eq!(record.status, RunStatus::ReadyForMerge);
    assert!(record.worktree_path.is_some());
    assert_eq!(record.input_tokens, 7);
    assert_eq!(record.output_tokens, 3);

    let verifications = store.list_verifications(&record.id).expect("verifications");
    assert_eq!(verifications.len(), 1);
    assert!(verifications[0].passed);

    let events = store.list_events(&record.id).expect("events");
    assert!(events
        .iter()
        .any(|e| matches!(&e.event, AgentEvent::Completed { .. })));
    assert!(events.iter().any(|e| matches!(
        &e.event,
        AgentEvent::TextDelta { text } if text == "scripted done"
    )));
    // The edit stays in the isolated worktree, not the main checkout.
    assert!(!repo.0.join("feature.txt").exists());
}

#[test]
fn success_path_without_isolation_completes() {
    let repo = init_repo();
    let data = TempDir::new("dingo-e2e-data");
    let store = SqliteStore::open_in_memory().expect("store");
    let provider = Scripted::new(None);

    let record = execute_run(
        &store,
        &provider,
        None,
        &options(
            &repo,
            &data,
            &["git grep -q repo -- README.md"],
            false,
            None,
        ),
        &mut |_| {},
    )
    .expect("execute run");

    assert_eq!(record.status, RunStatus::Completed);
    assert_eq!(record.summary.as_deref(), Some("scripted done"));
    let stored = store.get_run(&record.id).expect("get").expect("exists");
    assert_eq!(stored.status, RunStatus::Completed);
}

#[test]
fn failing_verification_marks_run_failed_and_persists_result() {
    let repo = init_repo();
    let data = TempDir::new("dingo-e2e-data");
    let store = SqliteStore::open_in_memory().expect("store");
    let provider = Scripted::new(None);

    let record = execute_run(
        &store,
        &provider,
        None,
        &options(
            &repo,
            &data,
            &["git ls-files --error-unmatch never-created.txt"],
            true,
            None,
        ),
        &mut |_| {},
    )
    .expect("execute run");

    assert_eq!(record.status, RunStatus::Failed);
    assert_eq!(*provider.calls.borrow(), 1);
    let verifications = store.list_verifications(&record.id).expect("verifications");
    assert_eq!(verifications.len(), 1);
    assert!(!verifications[0].passed);
    assert_ne!(verifications[0].exit_code, 0);
    let stored = store.get_run(&record.id).expect("get").expect("exists");
    assert_eq!(stored.status, RunStatus::Failed);
}

#[test]
fn cancelled_run_ends_cancelled_and_skips_verification() {
    let repo = init_repo();
    let data = TempDir::new("dingo-e2e-data");
    let store = SqliteStore::open_in_memory().expect("store");
    let flag = Arc::new(AtomicBool::new(false));
    let mut provider = Scripted::new(None);
    provider.cancel = Some(Arc::clone(&flag));

    let record = execute_run(
        &store,
        &provider,
        None,
        &options(
            &repo,
            &data,
            &["git rev-parse --is-inside-work-tree"],
            true,
            Some(flag),
        ),
        &mut |_| {},
    )
    .expect("execute run");

    assert_eq!(record.status, RunStatus::Cancelled);
    assert_eq!(record.error.as_deref(), Some("cancelled by user"));
    let stored = store.get_run(&record.id).expect("get").expect("exists");
    assert_eq!(stored.status, RunStatus::Cancelled);
    assert!(store
        .list_verifications(&record.id)
        .expect("verifications")
        .is_empty());
    assert!(!store.list_events(&record.id).expect("events").is_empty());
}

#[test]
fn backend_switch_compacts_context_and_clears_session_id() {
    let repo = init_repo();
    let data = TempDir::new("dingo-e2e-switch-data");
    let store = SqliteStore::open_in_memory().expect("store");
    let old_provider = Scripted::new(Some(("feature.txt", "hello\n")));

    let record = execute_run(
        &store,
        &old_provider,
        None,
        &options(&repo, &data, &[], false, None),
        &mut |_| {},
    )
    .expect("initial run");
    assert_eq!(record.provider, ProviderId::OPENCODE);

    // Session id issued by the old backend's CLI: must never reach the new backend.
    store
        .set_session_id(&record.id, "opencode-session-1")
        .expect("seed session id");

    let switched = switch_run_backend(&store, &record.id, ProviderId::CLAUDE_OAUTH, None)
        .expect("switch backend");
    assert!(switched);

    let after_switch = store.get_run(&record.id).expect("get").expect("exists");
    assert_eq!(after_switch.provider, ProviderId::CLAUDE_OAUTH);
    assert_eq!(after_switch.session_id, None);
    let digest = after_switch.compacted_context.expect("compacted context");
    assert!(digest.contains("do the thing"), "digest: {digest}");
    assert!(digest.contains("scripted done"), "digest: {digest}");

    // Continue with the new backend: no stale session, digest prepended to the prompt.
    let new_provider = Recording::new(ProviderId::CLAUDE_OAUTH);
    let continued = continue_run(
        &store,
        &record.id,
        &new_provider,
        None,
        &ContinueOptions {
            data_dir: data.0.clone(),
            follow_up_prompt: "continue please".to_owned(),
            watchdog: None,
            max_retries: 0,
            max_tool_calls: 80,
            context_window_tokens: 200_000,
            auto_compact_threshold_pct: 80,
            verify: Default::default(),
            role_instructions: None,
            watchdog_instructions: None,
            cancel_flag: None,
            permission_policy: PermissionPolicy::default(),
            approval_handler: None,
        },
        &mut |_| {},
    )
    .expect("continue run");

    assert!(!matches!(
        continued.status,
        RunStatus::Failed | RunStatus::Cancelled
    ));
    assert_eq!(continued.provider, ProviderId::CLAUDE_OAUTH);
    assert_eq!(*new_provider.resumed.borrow(), vec![None]);
    let prompt = new_provider.prompts.borrow()[0].clone();
    assert!(
        prompt.contains("Compacted context from earlier turns"),
        "prompt: {prompt}"
    );
    assert!(prompt.contains("do the thing"), "prompt: {prompt}");

    // Switching to the already-active backend is a no-op: the live session id survives.
    store
        .set_session_id(&record.id, "claude-session-1")
        .expect("seed new session id");
    let switched_again = switch_run_backend(&store, &record.id, ProviderId::CLAUDE_OAUTH, None)
        .expect("no-op switch");
    assert!(!switched_again);
    let unchanged = store.get_run(&record.id).expect("get").expect("exists");
    assert_eq!(unchanged.session_id.as_deref(), Some("claude-session-1"));
    assert_eq!(unchanged.provider, ProviderId::CLAUDE_OAUTH);
    assert_eq!(
        unchanged.compacted_context.as_deref(),
        Some(digest.as_str())
    );
}

#[test]
fn run_started_progress_reports_exec_dir_and_worktree_path() {
    let repo = init_repo();
    let data = TempDir::new("dingo-e2e-data");
    let store = SqliteStore::open_in_memory().expect("store");
    let provider = Scripted::new(None);

    let mut events = Vec::new();
    let record = execute_run(
        &store,
        &provider,
        None,
        &options(&repo, &data, &[], true, None),
        &mut |p| events.push(p),
    )
    .expect("execute run");

    match events.first() {
        Some(RunProgress::RunStarted {
            exec_dir,
            worktree_path,
            ..
        }) => {
            assert_eq!(exec_dir.as_ref(), record.worktree_path.as_ref());
            assert_eq!(worktree_path.as_ref(), record.worktree_path.as_ref());
            assert!(worktree_path.is_some());
        }
        other => panic!("expected first progress event to be RunStarted, got {other:?}"),
    }

    // Direct role runs directly in project_root with worktree_path = None.
    let mut direct_opts = options(&repo, &data, &[], false, None);
    direct_opts.role_name = "alpha".to_owned();
    let mut direct_events = Vec::new();
    execute_run(&store, &provider, None, &direct_opts, &mut |p| {
        direct_events.push(p)
    })
    .expect("execute direct run");

    match direct_events.first() {
        Some(RunProgress::RunStarted {
            exec_dir,
            worktree_path,
            ..
        }) => {
            assert_eq!(exec_dir.as_deref(), Some(repo.0.as_path()));
            assert_eq!(worktree_path, &None);
        }
        other => panic!("expected first direct event to be RunStarted, got {other:?}"),
    }
}

#[test]
fn worktree_less_provider_polluting_project_root_fails_instead_of_completing() {
    let repo = init_repo();
    let data = TempDir::new("dingo-e2e-data");
    let store = SqliteStore::open_in_memory().expect("store");
    let initial_provider = Scripted::new(None);

    let record = execute_run(
        &store,
        &initial_provider,
        None,
        &options(&repo, &data, &[], true, None),
        &mut |_| {},
    )
    .expect("initial run");
    let wt_path = record.worktree_path.clone().expect("worktree created");

    // Simulate a deleted worktree so continue_run falls back to project_root without a worktree.
    fs::remove_dir_all(&wt_path).expect("remove worktree");

    // Clean worktree-less continuation still succeeds.
    let clean_provider = Scripted::new(None);
    let clean_res = continue_run(
        &store,
        &record.id,
        &clean_provider,
        None,
        &ContinueOptions {
            data_dir: data.0.clone(),
            follow_up_prompt: "inspect only".to_owned(),
            watchdog: None,
            max_retries: 0,
            max_tool_calls: 80,
            context_window_tokens: 200_000,
            auto_compact_threshold_pct: 80,
            verify: Default::default(),
            role_instructions: None,
            watchdog_instructions: None,
            cancel_flag: None,
            permission_policy: PermissionPolicy::default(),
            approval_handler: None,
        },
        &mut |_| {},
    )
    .expect("clean continue");
    assert_eq!(clean_res.status, RunStatus::Completed);

    // Dirtying project_root without a worktree must fail instead of Completing / ReadyForMerge.
    let polluting_provider = Scripted::new(Some(("stray.txt", "oops\n")));
    let dirty_res = continue_run(
        &store,
        &record.id,
        &polluting_provider,
        None,
        &ContinueOptions {
            data_dir: data.0.clone(),
            follow_up_prompt: "write stray file".to_owned(),
            watchdog: None,
            max_retries: 0,
            max_tool_calls: 80,
            context_window_tokens: 200_000,
            auto_compact_threshold_pct: 80,
            verify: Default::default(),
            role_instructions: None,
            watchdog_instructions: None,
            cancel_flag: None,
            permission_policy: PermissionPolicy::default(),
            approval_handler: None,
        },
        &mut |_| {},
    )
    .expect("polluting continue");

    assert_eq!(dirty_res.status, RunStatus::Failed);
    let err = dirty_res.error.as_deref().unwrap_or("");
    assert!(
        err.contains("worktree-less run modified project_root directly")
            && err.contains("stray.txt"),
        "unexpected error: {err}"
    );
}

/// Runs an agent that writes a file in a folder without a commit, then a follow-up. Returns
/// what the run says about the missing worktree.
fn notices_without_a_worktree(repo: &TempDir) -> Vec<String> {
    let data = TempDir::new("dingo-e2e-data");
    let store = SqliteStore::open_in_memory().expect("store");
    let provider = Scripted::new(Some(("feature.txt", "hello\n")));
    let options = options(repo, &data, &[], false, None);
    let record = execute_run(&store, &provider, None, &options, &mut |_| {}).expect("run");
    assert_eq!(record.status, RunStatus::Completed, "{:?}", record.error);
    assert_eq!(record.worktree_path, None);
    assert!(repo.0.join("feature.txt").exists());

    let follow_up = ContinueOptions {
        data_dir: data.0.clone(),
        follow_up_prompt: "more".to_owned(),
        watchdog: None,
        max_retries: 0,
        max_tool_calls: 80,
        context_window_tokens: 200_000,
        auto_compact_threshold_pct: 80,
        verify: Default::default(),
        role_instructions: None,
        watchdog_instructions: None,
        cancel_flag: None,
        permission_policy: PermissionPolicy::default(),
        approval_handler: None,
    };
    let provider = Scripted::new(Some(("second.txt", "hello\n")));
    let record = continue_run(&store, &record.id, &provider, None, &follow_up, &mut |_| {});
    let record = record.expect("follow-up");
    assert_eq!(record.status, RunStatus::Completed, "{:?}", record.error);

    let events = store.list_events(&record.id).expect("events").into_iter();
    let texts = events.filter_map(|stored| match stored.event {
        AgentEvent::TextDelta { text } if stored.role == "system" => Some(text),
        _ => None,
    });
    texts.filter(|text| text.contains("copy")).collect()
}

#[test]
fn a_run_without_a_repository_says_once_that_it_edits_the_real_files() {
    let folder = TempDir::new("dingo-e2e-plain");
    let notices = notices_without_a_worktree(&folder);
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(notices[0].contains("not a Git repository"), "{notices:?}");
    assert!(notices[0].contains("works directly on the files"));

    git(&folder.0, &["init", "-b", "main"]);
    let notices = notices_without_a_worktree(&folder);
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(notices[0].contains("no commit yet"), "{notices:?}");
}

#[test]
fn a_run_that_asked_for_a_worktree_does_not_start_without_one() {
    let folder = TempDir::new("dingo-e2e-plain");
    let data = TempDir::new("dingo-e2e-data");
    let store = SqliteStore::open_in_memory().expect("store");
    let provider = Scripted::new(Some(("feature.txt", "hello\n")));
    let options = options(&folder, &data, &[], true, None);
    let err = execute_run(&store, &provider, None, &options, &mut |_| {}).expect_err("no worktree");
    assert!(err.to_string().contains("not a Git repository"), "{err}");
    assert_eq!(*provider.calls.borrow(), 0);
    assert!(!folder.0.join("feature.txt").exists());
}
