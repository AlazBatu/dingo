//! What stands ready in a new worktree when an agent begins, and what the agent hears about the
//! rest.
#![cfg(unix)]

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use dingo_core::actor::ActorContext;
use dingo_core::adapter::{AdapterError, AdapterRequest, AgentEvent, CliAdapter, ProviderId};
use dingo_core::engine::{execute_run, RunOptions, RunStatus};
use dingo_core::permissions::PermissionPolicy;
use dingo_core::server::{merge_queued_runs, merge_run_git_state, MergeRunGitState};
use dingo_core::store::{RunRecord, SqliteStore};
use dingo_core::trust::{approve_project_file, TrustKind};
use dingo_core::workspace::{
    cleanup_unshared_worktree_checked, diff_worktree_branch, merge_worktree_branch, sweep_decision,
    unsaved_work, MergePolicy, MergeQueueStatus, SweepDecision,
};

#[path = "common/isolated_home.rs"]
mod isolated_home;

type Files = BTreeMap<String, Option<String>>;

/// Notes its prompt and the files it finds, and writes one of its own.
struct Agent {
    looks_for: Vec<&'static str>,
    seen: RefCell<Vec<(String, Files)>>,
}

impl CliAdapter for Agent {
    fn kind(&self) -> ProviderId {
        ProviderId::OPENCODE
    }

    fn run(
        &self,
        request: &AdapterRequest,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<(), AdapterError> {
        let find = |name: &&str| {
            let text = fs::read_to_string(request.working_dir.join(name)).ok();
            ((*name).to_owned(), text)
        };
        let files = self.looks_for.iter().map(find).collect();
        self.seen.borrow_mut().push((request.prompt.clone(), files));
        let work = request.working_dir.join("work.txt");
        let so_far = fs::read_to_string(&work).unwrap_or_default();
        fs::write(work, so_far + "work\n")?;
        on_event(AgentEvent::TextDelta {
            text: "Done.".to_owned(),
        });
        Ok(())
    }
}

struct Project {
    folder: PathBuf,
    repo: PathBuf,
    data: PathBuf,
    store: SqliteStore,
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.folder);
    }
}

impl Project {
    /// A repository whose last commit has `files`.
    fn new(files: &[(&str, &str)]) -> Self {
        let folder = std::env::temp_dir().join(format!("dingo-setup-{}", uuid::Uuid::new_v4()));
        let (repo, data) = (folder.join("repo"), folder.join("data"));
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&data).unwrap();
        let store = SqliteStore::open(&data.join("state.db")).unwrap();
        let project = Self {
            folder,
            repo,
            data,
            store,
        };
        project.git(&["init", "-q", "-b", "main"]);
        project.write("app.txt", "app\n");
        for (name, text) in files {
            project.write(name, text);
        }
        project.git(&["add", "-A"]);
        project.git(&["commit", "-q", "-m", "init"]);
        project
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.repo.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn git(&self, args: &[&str]) -> String {
        git(&self.repo, args)
    }

    fn approve_config(&self) {
        approve_project_file(&self.data, TrustKind::Config, &self.repo, None, 0).unwrap();
    }

    fn run(&self, parent: Option<&RunRecord>, looks_for: &[&'static str]) -> Turn {
        let agent = Agent {
            looks_for: looks_for.to_vec(),
            seen: RefCell::default(),
        };
        let options = RunOptions {
            actor: ActorContext::user(),
            project_root: self.repo.clone(),
            data_dir: self.data.clone(),
            parent_run_id: parent.map(|run| run.id.clone()),
            role_name: "hunter".to_owned(),
            prompt: "The task".to_owned(),
            provider: ProviderId::OPENCODE,
            watchdog: None,
            merge_policy: MergePolicy::ManualApproval,
            isolated_worktree: true,
            max_retries: 0,
            max_tool_calls: 20,
            verify: Default::default(),
            role_instructions: None,
            watchdog_instructions: None,
            cancel_flag: None,
            permission_policy: PermissionPolicy::default(),
            approval_handler: None,
        };
        let run = execute_run(&self.store, &agent, None, &options, &mut |_| {}).unwrap();
        assert_eq!(run.status, RunStatus::ReadyForMerge, "{:?}", run.error);
        let (prompt, files) = agent.seen.into_inner().remove(0);
        Turn { run, prompt, files }
    }

    /// The names of the files that the branch of `run` changes.
    fn committed(&self, run: &RunRecord) -> String {
        let range = format!("main...{}", run.branch_name.as_deref().unwrap());
        self.git(&["diff", "--name-only", &range])
    }
}

struct Turn {
    run: RunRecord,
    prompt: String,
    files: Files,
}

impl Turn {
    fn file(&self, name: &str) -> Option<&str> {
        self.files[name].as_deref()
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@local"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "git {args:?}: {error}");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

#[test]
fn chosen_ignored_files_are_in_the_copy() {
    let project = Project::new(&[
        (".gitignore", ".env\nsecrets/\nother.key\n"),
        (".worktreeinclude", "# keys\n.env\nsecrets/\n"),
    ]);
    project.write(".env", "KEY=1\n");
    project.write("secrets/deep/token", "t\n");
    project.write("other.key", "not chosen\n");
    let private = fs::Permissions::from_mode(0o600);
    fs::set_permissions(project.repo.join(".env"), private).unwrap();

    let turn = project.run(None, &[".env", "secrets/deep/token", "other.key"]);
    assert_eq!(turn.file(".env"), Some("KEY=1\n"));
    assert_eq!(turn.file("secrets/deep/token"), Some("t\n"));
    assert_eq!(turn.file("other.key"), None);
    let copy = turn.run.worktree_path.clone().unwrap();
    let mode = fs::metadata(copy.join(".env"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    assert_eq!(project.committed(&turn.run), "work.txt");

    // The project still has the same files, so the copies are no reason to keep the worktree.
    let clean_up = || {
        let branch = turn.run.branch_name.as_deref();
        cleanup_unshared_worktree_checked(&project.repo, Some(&copy), branch, None, false, false)
    };
    project.git(&["merge", "-q", turn.run.branch_name.as_deref().unwrap()]);
    fs::write(copy.join("secrets/deep/token"), "changed here\n").unwrap();
    let refused = clean_up().unwrap_err();
    assert!(refused.contains("secrets/"), "{refused}");
    assert!(!refused.contains(".env"), "{refused}");
    fs::write(copy.join("secrets/deep/token"), "t\n").unwrap();
    assert_eq!(clean_up(), Ok(true));
}

#[test]
fn nothing_from_outside_the_repository_is_copied() {
    let project = Project::new(&[
        (".gitignore", "*.key\n"),
        (".worktreeinclude", "*.key\n../outside.txt\n"),
    ]);
    fs::write(project.folder.join("outside.txt"), "private\n").unwrap();
    symlink(
        project.folder.join("outside.txt"),
        project.repo.join("out.key"),
    )
    .unwrap();
    project.write("real.key", "real\n");
    symlink("real.key", project.repo.join("in.key")).unwrap();

    let turn = project.run(None, &["out.key", "in.key", "real.key"]);
    assert_eq!(turn.file("out.key"), None);
    assert_eq!(turn.file("in.key"), Some("real\n"));
    assert_eq!(turn.file("real.key"), Some("real\n"));
    assert!(turn.prompt.contains("out.key"), "{}", turn.prompt);
    assert!(turn.prompt.contains("../outside.txt"), "{}", turn.prompt);
    let copies = project.data.join("worktrees/outside.txt");
    assert!(!copies.exists());
}

#[test]
fn a_tracked_link_does_not_lead_a_copy_out_of_the_worktree() {
    let project = Project::new(&[(".gitignore", "*.key\n"), (".worktreeinclude", "*.key\n")]);
    let outside = project.folder.join("outside");
    fs::create_dir(&outside).unwrap();
    symlink(&outside, project.repo.join("keys")).unwrap();
    project.git(&["add", "keys"]);
    project.git(&["commit", "-q", "-m", "link"]);
    fs::remove_file(project.repo.join("keys")).unwrap();
    project.write("keys/deep/a.key", "a\n");

    let turn = project.run(None, &[]);
    assert!(turn.prompt.contains("keys/deep/a.key"), "{}", turn.prompt);
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
}

#[test]
fn a_secret_that_the_commit_does_not_ignore_stays_out_of_the_copy() {
    let project = Project::new(&[(".worktreeinclude", ".env\n")]);
    project.write(".gitignore", ".env\n");
    project.write(".env", "KEY=1\n");
    let turn = project.run(None, &[".env"]);
    assert_eq!(turn.file(".env"), None);
    assert!(turn.prompt.contains(".env"), "{}", turn.prompt);
    assert_eq!(project.committed(&turn.run), "work.txt");
}

#[test]
fn too_much_to_copy_is_not_copied_at_all() {
    let project = Project::new(&[
        (".gitignore", ".env\nbig.bin\n"),
        (".worktreeinclude", ".env\nbig.bin\n"),
    ]);
    project.write(".env", "KEY=1\n");
    let big = fs::File::create(project.repo.join("big.bin")).unwrap();
    big.set_len(60 * 1024 * 1024).unwrap();
    let turn = project.run(None, &[".env", "big.bin"]);
    assert_eq!(turn.file(".env"), None);
    assert!(turn.prompt.contains("MB"), "{}", turn.prompt);
    assert!(turn.prompt.contains(".worktreeinclude"), "{}", turn.prompt);
}

#[test]
fn the_setup_command_runs_once_the_user_has_approved_it() {
    let setup = "[worktree]\nsetup = \"echo ready > setup.txt && pwd >> setup.txt\"\n";
    let project = Project::new(&[(".dingo/config.toml", setup), (".gitignore", "setup.txt\n")]);
    let turn = project.run(None, &["setup.txt"]);
    assert_eq!(turn.file("setup.txt"), None);
    assert!(turn.prompt.contains("not approved"), "{}", turn.prompt);
    assert!(!turn.prompt.contains("dingo trust"), "{}", turn.prompt);

    project.approve_config();
    let turn = project.run(None, &["setup.txt"]);
    let folder = turn.run.worktree_path.clone().unwrap();
    let folder = folder.canonicalize().unwrap();
    let expected = format!("ready\n{}\n", folder.display());
    assert_eq!(turn.file("setup.txt"), Some(expected.as_str()));
    assert!(turn.prompt.ends_with("The task"), "{}", turn.prompt);
    assert!(!turn.prompt.contains("setup command"), "{}", turn.prompt);

    project.write(".dingo/config.toml", &setup.replace("ready", "changed"));
    let turn = project.run(None, &["setup.txt"]);
    assert_eq!(
        turn.file("setup.txt"),
        None,
        "a change needs a new approval"
    );
}

#[test]
fn the_agent_hears_that_the_setup_failed() {
    let setup = "[worktree]\nsetup = \"echo no such package >&2; exit 3\"\n";
    let project = Project::new(&[(".dingo/config.toml", setup)]);
    project.approve_config();
    let turn = project.run(None, &[]);
    assert!(turn.prompt.contains("no such package"), "{}", turn.prompt);
    assert!(turn.prompt.contains("exit code 3"), "{}", turn.prompt);
    let events = project.store.list_events(&turn.run.id).unwrap();
    let told = |event: &AgentEvent| matches!(event, AgentEvent::TextDelta { text } if text.contains("exit code 3"));
    let mut warnings = events.iter().filter(|event| event.role == "system");
    assert!(warnings.any(|event| told(&event.event)), "the user too");
}

#[test]
fn a_setup_that_hangs_is_ended() {
    let setup = "[worktree]\nsetup = \"sleep 60\"\n[timeouts]\nsetup_secs = 1\n";
    let project = Project::new(&[(".dingo/config.toml", setup)]);
    project.approve_config();
    let started = Instant::now();
    let turn = project.run(None, &[]);
    assert!(started.elapsed() < Duration::from_secs(20));
    assert!(turn.prompt.contains("timed out"), "{}", turn.prompt);
}

#[test]
fn a_subagent_hears_what_its_copy_does_not_have() {
    let project = Project::new(&[("lib.txt", "one\n"), (".gitignore", "*.log\n")]);
    project.write("lib.txt", "staged\n");
    project.git(&["add", "lib.txt"]);
    project.write("lib.txt", "staged\nand more\n");
    project.write("new.txt", "new\n");
    project.write("noise.log", "noise\n");
    let state = || {
        let index = fs::read(project.repo.join(".git/index")).unwrap();
        let status = project.git(&["--no-optional-locks", "status", "--porcelain"]);
        (index, status, project.git(&["rev-parse", "HEAD"]))
    };
    let before = state();
    let parent = project.run(None, &[]);
    assert!(!parent.prompt.contains("new.txt"), "it has no parent");

    let parent = RunRecord {
        id: "lead".to_owned(),
        role_name: "alpha".to_owned(),
        worktree_path: None,
        branch_name: None,
        base_branch: None,
        name: None,
        ..parent.run
    };
    project.store.insert_run(&parent).unwrap();
    project
        .store
        .set_last_exec_dir("lead", &project.repo)
        .unwrap();
    let child = project.run(Some(&parent), &["lib.txt", "new.txt"]);
    assert_eq!(child.file("lib.txt"), Some("one\n"));
    assert_eq!(child.file("new.txt"), None);
    assert!(child.prompt.contains("lib.txt"), "{}", child.prompt);
    assert!(child.prompt.contains("new.txt"), "{}", child.prompt);
    assert!(!child.prompt.contains("noise.log"), "{}", child.prompt);
    assert_eq!(project.committed(&child.run), "work.txt");
    assert_eq!(
        state(),
        before,
        "the parent keeps its files, index and commit"
    );

    project.git(&["add", "-A"]);
    project.git(&["commit", "-q", "-m", "all"]);
    let child = project.run(Some(&parent), &["lib.txt"]);
    assert_eq!(child.file("lib.txt"), Some("staged\nand more\n"));
    assert!(!child.prompt.contains("lib.txt"), "{}", child.prompt);
}

/// A project folder that has the old branch `old` open, and the session `lead`, whose own worktree
/// is two commits ahead of it.
struct Session {
    project: Project,
    lead: RunRecord,
    folder: PathBuf,
}

impl Session {
    fn new() -> Self {
        let project = Project::new(&[("lib.txt", "old\n")]);
        project.git(&["checkout", "-q", "-b", "old"]);
        let folder = project.data.join("worktrees/lead");
        let copy = folder.to_string_lossy().into_owned();
        project.git(&["worktree", "add", "-q", "-b", "dingo/lead", &copy]);
        let lead = RunRecord {
            id: "lead".to_owned(),
            role_name: "alpha".to_owned(),
            status: RunStatus::ReadyForMerge,
            worktree_path: Some(folder.clone()),
            branch_name: Some("dingo/lead".to_owned()),
            base_branch: Some("old".to_owned()),
            name: None,
            session_id: None,
            ..project.run(None, &[]).run
        };
        project.store.insert_run(&lead).unwrap();
        project.store.set_last_exec_dir("lead", &folder).unwrap();
        let session = Self {
            project,
            lead,
            folder,
        };
        session.commit("lib.txt", "session\n");
        session.commit("more.txt", "more\n");
        session
    }

    fn commit(&self, name: &str, text: &str) {
        fs::write(self.folder.join(name), text).unwrap();
        git(&self.folder, &["add", "-A"]);
        git(&self.folder, &["commit", "-q", "-m", name]);
    }

    fn child(&self) -> Turn {
        self.project
            .run(Some(&self.lead), &["lib.txt", "more.txt", "work.txt"])
    }

    fn now(&self, run: &RunRecord) -> RunRecord {
        self.project.store.get_run(&run.id).unwrap().unwrap()
    }

    fn merge(&self, run: &RunRecord) -> Result<(), String> {
        merge_worktree_branch(
            &self.project.repo,
            run.worktree_path.as_deref(),
            run.branch_name.as_deref().unwrap(),
            run.base_branch.as_deref().unwrap(),
        )
        .map_err(|err| err.to_string())
    }

    /// The outcome of each run, by its id.
    fn merge_queue(&self, runs: &[&RunRecord], squash: bool) -> Vec<(String, MergeQueueStatus)> {
        let runs = runs.iter().map(|run| self.now(run)).collect();
        let mut outcomes = Vec::new();
        let (store, data) = (&self.project.store, &self.project.data);
        let lock = |_: &Path, _: &[RunRecord]| Ok(());
        merge_queued_runs(store, data, runs, squash, lock, |_, outcome| {
            outcomes.push((outcome.run_id.clone(), outcome.status.clone()));
        });
        outcomes
    }

    /// The files in the changes of `run`, as a review shows them.
    fn changes(&self, run: &RunRecord) -> Vec<String> {
        let run = self.now(run);
        let (base, branch) = (run.base_branch.unwrap(), run.branch_name.unwrap());
        let diff = diff_worktree_branch(&self.project.repo, &base, &branch, false).unwrap();
        let files = diff
            .lines()
            .filter_map(|line| line.strip_prefix("diff --git a/"));
        files
            .map(|names| names.split(' ').next().unwrap().to_owned())
            .collect()
    }
}

#[test]
fn a_subagent_starts_at_the_last_commit_of_its_session() {
    let session = Session::new();
    fs::write(session.folder.join("draft.txt"), "draft\n").unwrap();
    let child = session.child();
    assert_eq!(child.file("lib.txt"), Some("session\n"));
    assert_eq!(child.file("more.txt"), Some("more\n"));
    assert!(child.prompt.contains("draft.txt"), "{}", child.prompt);
    assert!(!child.prompt.contains("lib.txt"), "{}", child.prompt);

    let run = &child.run;
    assert_eq!(run.base_branch.as_deref(), Some("dingo/lead"));
    assert_eq!(session.changes(run), ["work.txt"]);
    assert_eq!(merge_run_git_state(run), MergeRunGitState::Eligible);
    let (folder, branch) = (
        run.worktree_path.as_deref().unwrap(),
        run.branch_name.as_deref(),
    );
    let base = run.base_branch.as_deref();
    let work = unsaved_work(&session.project.repo, folder, branch.unwrap(), base);
    assert_eq!((work.commits, work.unreadable), (1, false));

    // By hand, as a lead does it. The session's own branch is merged nowhere yet.
    git(&session.folder, &["merge", "-q", branch.unwrap()]);
    assert_eq!(merge_run_git_state(run), MergeRunGitState::AlreadyMerged);
    assert_eq!(
        sweep_decision(&session.project.repo, Some(folder), branch, base, false),
        SweepDecision::Removable
    );
}

#[test]
fn a_subagent_of_a_subagent_starts_where_its_own_parent_is() {
    let session = Session::new();
    let child = session.child();
    session.commit("lib.txt", "later\n");
    let grandchild = session
        .project
        .run(Some(&child.run), &["lib.txt", "work.txt"]);
    assert_eq!(grandchild.file("work.txt"), Some("work\n"));
    assert_eq!(grandchild.file("lib.txt"), Some("session\n"));
    assert_eq!(grandchild.run.base_branch, child.run.branch_name);
}

#[test]
fn a_lead_still_in_the_project_folder_starts_subagents_from_its_worktree() {
    let session = Session::new();
    let store = &session.project.store;
    store
        .set_last_exec_dir("lead", &session.project.repo)
        .unwrap();
    assert_eq!(session.child().file("lib.txt"), Some("session\n"));
}

#[test]
fn without_a_worktree_of_the_session_a_subagent_starts_from_the_project_folder() {
    let session = Session::new();
    let folder = session.folder.to_string_lossy().into_owned();
    session.project.git(&["worktree", "remove", &folder]);
    let child = session.child();
    assert_eq!(child.file("lib.txt"), Some("old\n"));
    assert_eq!(child.run.base_branch.as_deref(), Some("old"));
}

#[test]
fn a_subagent_is_merged_into_the_worktree_of_its_session() {
    let session = Session::new();
    let child = session.child().run;
    let old = session.project.git(&["rev-parse", "old"]);

    fs::write(session.folder.join("draft.txt"), "draft\n").unwrap();
    let refused = session.merge(&child).unwrap_err();
    assert!(refused.contains("draft.txt"), "{refused}");
    assert!(refused.contains("worktrees/lead"), "{refused}");
    fs::remove_file(session.folder.join("draft.txt")).unwrap();

    session.merge(&child).unwrap();
    assert!(session.folder.join("work.txt").exists());
    assert!(!child.worktree_path.unwrap().exists());
    assert_eq!(session.project.git(&["rev-parse", "old"]), old);
    assert_eq!(session.project.git(&["status", "--porcelain"]), "");
}

#[test]
fn a_merge_into_a_session_that_is_checked_out_nowhere_says_so() {
    let session = Session::new();
    let child = session.child().run;
    git(&session.folder, &["checkout", "-q", "--detach"]);
    let refused = session.merge(&child).unwrap_err();
    assert!(refused.contains("'dingo/lead'"), "{refused}");
    assert!(refused.contains("no folder"), "{refused}");
    session.project.git(&["branch", "-q", "-D", "dingo/lead"]);
    let refused = session.merge(&child).unwrap_err();
    assert!(refused.contains("no longer exists"), "{refused}");
    assert!(child.worktree_path.unwrap().exists());
}

#[test]
fn the_merge_queue_takes_a_subagent_into_its_session_first() {
    let session = Session::new();
    let child = session.child().run;
    let outcomes = session.merge_queue(&[&session.lead, &child], false);
    let merged = |id: &str| (id.to_owned(), MergeQueueStatus::Merged);
    assert_eq!(outcomes, [merged(&child.id), merged("lead")]);
    assert!(session.project.repo.join("work.txt").exists());
    assert!(session.project.repo.join("more.txt").exists());
}

#[test]
fn a_subagent_left_behind_by_a_merge_keeps_only_its_own_changes() {
    for squash in [false, true] {
        let session = Session::new();
        let child = session.child().run;
        let start = session.project.git(&["rev-parse", "dingo/lead"]);
        let outcomes = session.merge_queue(&[&session.lead], squash);
        assert_eq!(outcomes[0].1, MergeQueueStatus::Merged);
        assert_eq!(session.changes(&child), ["work.txt"], "squash {squash}");

        let child = session.now(&child);
        let merged = session.merge(&child);
        if squash {
            // Its history has commits that the merge left out on purpose.
            assert_eq!(child.base_branch, Some(start));
            let refused = merged.unwrap_err();
            assert!(refused.contains("rebase --onto"), "{refused}");
        } else {
            assert_eq!(child.base_branch.as_deref(), Some("old"));
            merged.unwrap();
            assert!(session.project.repo.join("work.txt").exists());
        }
    }
}
