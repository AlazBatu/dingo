//! What a file rewind may and may not discard, driven through real runs in a temp git repo.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use dingo_core::adapter::{AdapterError, AdapterRequest, AgentEvent, CliAdapter, CliKind};
use dingo_core::engine::{
    continue_run, execute_run, rewind_run_with_options, ContinueOptions, RunOptions,
};
use dingo_core::permissions::PermissionPolicy;
use dingo_core::store::{RunRecord, SqliteStore};
use dingo_core::workspace::{merge_worktree_branch, MergePolicy};

#[path = "common/isolated_home.rs"]
mod isolated_home;

/// An agent turn that does `0` in its working directory.
struct Turn(fn(&Path));

impl CliAdapter for Turn {
    fn kind(&self) -> CliKind {
        CliKind::OpenCode
    }

    fn run(
        &self,
        request: &AdapterRequest,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<(), AdapterError> {
        (self.0)(&request.working_dir);
        on_event(AgentEvent::TextDelta {
            text: "done".to_owned(),
        });
        Ok(())
    }
}

/// A git repo with one commit on `main`, a Dingo data dir, and a store.
struct Project {
    root: PathBuf,
    repo: PathBuf,
    data: PathBuf,
    store: SqliteStore,
}

impl Project {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("dingo-rewind-{}", uuid::Uuid::new_v4()));
        let (repo, data) = (root.join("repo"), root.join("data"));
        fs::create_dir_all(repo.join("packages/app")).expect("create repo");
        fs::create_dir_all(&data).expect("create data dir");
        let store = SqliteStore::open(&data.join("state.db")).expect("open store");
        git(&repo, &["init", "-q", "-b", "main"]);
        write(&repo, "app.txt", "initial\n");
        write(&repo, "packages/app/lib.txt", "initial\n");
        commit_all(&repo, "init");
        Self {
            root,
            repo,
            data,
            store,
        }
    }

    /// Starts a run in `dir`. `alpha` works in the checkout itself, `worker` in a worktree.
    fn start(&self, dir: &Path, role: &str, parent: Option<&str>, turn: fn(&Path)) -> RunRecord {
        let options = RunOptions {
            actor: dingo_core::actor::ActorContext::user(),
            project_root: dir.to_path_buf(),
            data_dir: self.data.clone(),
            parent_run_id: parent.map(str::to_owned),
            role_name: role.to_owned(),
            prompt: "work".to_owned(),
            worker: CliKind::OpenCode,
            reviewer: None,
            merge_policy: MergePolicy::ManualApproval,
            isolated_worktree: false,
            max_retries: 0,
            max_tool_calls: 80,
            verify: Default::default(),
            role_instructions: None,
            reviewer_instructions: None,
            cancel_flag: None,
            permission_policy: PermissionPolicy::default(),
            approval_handler: None,
        };
        execute_run(&self.store, &Turn(turn), None, &options, &mut |_| {}).expect("run turn")
    }

    /// Continues `run`; an empty `prompt` is a wake-up without a user turn.
    fn follow_up(&self, run: &RunRecord, prompt: &str, turn: fn(&Path)) {
        let options = ContinueOptions {
            data_dir: self.data.clone(),
            follow_up_prompt: prompt.to_owned(),
            reviewer: None,
            max_retries: 0,
            max_tool_calls: 80,
            context_window_tokens: 200_000,
            auto_compact_threshold_pct: 80,
            verify: Default::default(),
            role_instructions: None,
            reviewer_instructions: None,
            cancel_flag: None,
            permission_policy: PermissionPolicy::default(),
            approval_handler: None,
        };
        continue_run(
            &self.store,
            &run.id,
            &Turn(turn),
            None,
            &options,
            &mut |_| {},
        )
        .expect("follow-up turn");
    }

    fn worktree(&self, owner: &RunRecord) -> PathBuf {
        let run = self.store.get_run(&owner.id).expect("get run");
        run.expect("run exists").worktree_path.expect("worktree")
    }

    /// Merges the worktree `owner` holds, as `dingo merge` does.
    fn merge(&self, owner: &RunRecord) {
        let run = self.store.get_run(&owner.id).expect("get run");
        let run = run.expect("run exists");
        merge_worktree_branch(
            &self.repo,
            run.worktree_path.as_deref(),
            run.branch_name.as_deref().expect("branch"),
            run.base_branch.as_deref().expect("base"),
        )
        .expect("merge");
        self.store.clear_worktree(&run.id).expect("clear worktree");
    }

    fn rewind(&self, run: &RunRecord, steps: usize) -> Result<(), String> {
        rewind_run_with_options(&self.store, &run.id, steps, true)
            .map(drop)
            .map_err(|err| err.to_string())
    }

    fn checkpoint_refs(&self) -> String {
        git(&self.repo, &["for-each-ref", "refs/dingo/checkpoints"])
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=user", "-c", "user.email=user@local"])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run git");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "git {args:?} failed: {stderr}");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn commit_all(dir: &Path, message: &str) {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", message]);
}

fn write(dir: &Path, name: &str, text: &str) {
    fs::write(dir.join(name), text).expect("write file");
}

fn read(dir: &Path, name: &str) -> String {
    fs::read_to_string(dir.join(name))
        .unwrap_or_default()
        .replace("\r\n", "\n")
}

/// `HEAD`, its branch, and every uncommitted change: what a refused rewind must not alter.
fn state(dir: &Path) -> (String, String, String) {
    (
        git(dir, &["rev-parse", "HEAD"]),
        git(dir, &["rev-parse", "--abbrev-ref", "HEAD"]),
        git(dir, &["status", "--porcelain"]),
    )
}

fn no_op(_: &Path) {}

#[test]
fn a_recreated_worktree_keeps_the_next_childs_work() {
    let project = Project::new();
    let alpha = project.start(&project.repo, "alpha", None, no_op);
    let parent = Some(alpha.id.as_str());
    let first = project.start(&project.repo, "worker", parent, |dir| {
        write(dir, "first.txt", "first\n")
    });
    let old_path = project.worktree(&alpha);
    project.merge(&alpha);
    project.start(&project.repo, "worker", parent, |dir| {
        write(dir, "second.txt", "second\n")
    });
    let shared = project.worktree(&alpha);
    assert_eq!(shared, old_path, "the scenario needs a reused path");
    write(&shared, "scratch.txt", "untracked\n");
    let before = state(&shared);

    assert!(project.rewind(&first, 1).is_err());

    assert_eq!(state(&shared), before);
    assert_eq!(read(&shared, "second.txt"), "second\n");
    assert_eq!(read(&shared, "scratch.txt"), "untracked\n");
}

#[test]
fn a_shared_worktree_keeps_a_later_siblings_work_until_that_is_rewound() {
    let project = Project::new();
    let alpha = project.start(&project.repo, "alpha", None, no_op);
    let parent = Some(alpha.id.as_str());
    let first = project.start(&project.repo, "worker", parent, |dir| {
        write(dir, "first.txt", "first\n")
    });
    let second = project.start(&project.repo, "worker", parent, |dir| {
        write(dir, "second.txt", "second\n")
    });
    let shared = project.worktree(&alpha);
    let before = state(&shared);

    let err = project
        .rewind(&first, 1)
        .expect_err("sibling work is newer");
    assert!(err.contains("--keep-files"), "{err}");
    assert_eq!(state(&shared), before);
    assert_eq!(read(&shared, "second.txt"), "second\n");

    project.rewind(&second, 1).expect("the newest run rewinds");
    assert!(!shared.join("second.txt").exists());
    assert_eq!(read(&shared, "first.txt"), "first\n");
}

#[test]
fn two_sessions_in_one_checkout_do_not_discard_each_other() {
    let project = Project::new();
    let first = project.start(&project.repo, "alpha", None, no_op);
    project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "app.txt", "other session\n")
    });

    assert!(project.rewind(&first, 1).is_err());
    assert_eq!(read(&project.repo, "app.txt"), "other session\n");
}

#[test]
fn a_branch_switched_after_the_checkpoint_is_left_alone() {
    let project = Project::new();
    let run = project.start(&project.repo, "alpha", None, no_op);
    git(&project.repo, &["switch", "-q", "-c", "feature"]);
    let same_commit = state(&project.repo);
    assert!(project.rewind(&run, 1).is_err());
    assert_eq!(state(&project.repo), same_commit);

    write(&project.repo, "feature.txt", "feature\n");
    commit_all(&project.repo, "feature work");
    write(&project.repo, "app.txt", "still editing\n");
    let before = state(&project.repo);

    assert!(project.rewind(&run, 1).is_err());
    assert_eq!(state(&project.repo), before);
    assert_eq!(read(&project.repo, "app.txt"), "still editing\n");
    assert_eq!(read(&project.repo, "feature.txt"), "feature\n");
}

#[test]
fn a_commit_in_the_users_checkout_is_never_dropped() {
    let project = Project::new();
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "app.txt", "agent\n")
    });
    commit_all(&project.repo, "user keeps the agent's edit");
    let before = state(&project.repo);

    assert!(project.rewind(&run, 1).is_err());
    assert_eq!(state(&project.repo), before);
    assert_eq!(read(&project.repo, "app.txt"), "agent\n");
}

#[test]
fn a_history_moved_back_by_the_user_is_left_alone() {
    let project = Project::new();
    write(&project.repo, "app.txt", "second\n");
    commit_all(&project.repo, "second");
    let run = project.start(&project.repo, "alpha", None, no_op);
    git(&project.repo, &["reset", "-q", "--hard", "HEAD~1"]);
    let before = state(&project.repo);

    assert!(project.rewind(&run, 1).is_err());
    assert_eq!(state(&project.repo), before);
}

#[test]
fn a_runs_own_worktree_commits_are_undone() {
    let project = Project::new();
    let run = project.start(&project.repo, "worker", None, |dir| {
        write(dir, "one.txt", "one\n")
    });
    let worktree = project.worktree(&run);
    let after_first_turn = git(&worktree, &["rev-parse", "HEAD"]);
    project.follow_up(&run, "more", |dir| {
        write(dir, "two.txt", "two\n");
        commit_all(dir, "the agent commits");
        write(dir, "three.txt", "three\n");
    });
    // A finished child wakes the run without a user turn, so without a checkpoint of its own.
    project.follow_up(&run, "", |dir| write(dir, "four.txt", "four\n"));
    assert_eq!(read(&worktree, "four.txt"), "four\n");

    project.rewind(&run, 1).expect("undo the second turn");
    assert_eq!(git(&worktree, &["rev-parse", "HEAD"]), after_first_turn);
    assert_eq!(git(&worktree, &["status", "--porcelain"]), "");
    assert_eq!(read(&worktree, "one.txt"), "one\n");
    assert!(!worktree.join("two.txt").exists() && !worktree.join("four.txt").exists());

    project.rewind(&run, 1).expect("undo the first turn");
    assert!(!worktree.join("one.txt").exists());
}

#[test]
fn a_users_commit_between_worktree_turns_blocks_the_rewind() {
    let project = Project::new();
    let run = project.start(&project.repo, "worker", None, |dir| {
        write(dir, "one.txt", "one\n")
    });
    let worktree = project.worktree(&run);
    write(&worktree, "by-hand.txt", "user\n");
    commit_all(&worktree, "user fix");
    project.follow_up(&run, "more", |dir| write(dir, "two.txt", "two\n"));
    let before = state(&worktree);

    assert!(project.rewind(&run, 2).is_err());
    assert_eq!(state(&worktree), before);
    project
        .rewind(&run, 1)
        .expect("the turn after the user's commit is still the run's own");
    assert_eq!(read(&worktree, "by-hand.txt"), "user\n");
    assert!(!worktree.join("two.txt").exists());
}

#[test]
fn the_state_a_rewind_discards_can_be_recovered() {
    let project = Project::new();
    let run = project.start(&project.repo, "alpha", None, no_op);
    write(&project.repo, "app.txt", "edited by hand\n");
    write(&project.repo, "notes.txt", "untracked\n");

    project.rewind(&run, 1).expect("rewind");
    assert_eq!(state(&project.repo).2, "");
    let trash = ["for-each-ref", "--format=%(refname)", "refs/dingo/trash"];
    let saved = git(&project.repo, &trash);
    let show = |file: &str| git(&project.repo, &["show", &format!("{saved}:{file}")]);
    assert_eq!(show("app.txt"), "edited by hand");
    assert_eq!(show("notes.txt"), "untracked");
}

#[test]
fn a_project_in_a_subdirectory_rewinds() {
    let project = Project::new();
    let run = project.start(&project.repo.join("packages/app"), "alpha", None, |dir| {
        write(dir, "lib.txt", "changed\n");
        write(dir, "new.txt", "new\n");
        write(dir, "../../app.txt", "changed\n");
    });

    project.rewind(&run, 1).expect("rewind from a subdirectory");
    assert_eq!(read(&project.repo, "packages/app/lib.txt"), "initial\n");
    assert_eq!(read(&project.repo, "app.txt"), "initial\n");
    assert!(!project.repo.join("packages/app/new.txt").exists());
}

#[test]
fn a_parents_checkpoints_survive_the_merge_of_a_childs_work() {
    let project = Project::new();
    let alpha = project.start(&project.repo, "alpha", None, no_op);
    let child = project.start(&project.repo, "worker", Some(&alpha.id), |dir| {
        write(dir, "child.txt", "child\n")
    });
    project.merge(&alpha);
    assert_eq!(project.store.list_checkpoints(&alpha.id).unwrap().len(), 1);
    assert!(project
        .store
        .list_checkpoints(&child.id)
        .unwrap()
        .is_empty());

    // The merge is newer than the parent's first checkpoint, so that one stays blocked.
    assert!(project.rewind(&alpha, 1).is_err());
    assert_eq!(read(&project.repo, "child.txt"), "child\n");

    project.follow_up(&alpha, "edit", |dir| write(dir, "app.txt", "agent\n"));
    project
        .rewind(&alpha, 1)
        .expect("undo the turn after the merge");
    assert_eq!(read(&project.repo, "app.txt"), "initial\n");
    assert_eq!(read(&project.repo, "child.txt"), "child\n");
}

#[test]
fn checkpoint_refs_are_deleted_with_their_rows() {
    let project = Project::new();
    let alpha = project.start(&project.repo, "alpha", None, no_op);
    project.start(&project.repo, "worker", Some(&alpha.id), |dir| {
        write(dir, "child.txt", "child\n")
    });
    assert_eq!(project.checkpoint_refs().lines().count(), 2);
    project.merge(&alpha);
    assert_eq!(project.checkpoint_refs().lines().count(), 1);

    project.follow_up(&alpha, "again", no_op);
    assert_eq!(project.checkpoint_refs().lines().count(), 2);
    project.rewind(&alpha, 1).expect("rewind");
    assert_eq!(project.checkpoint_refs().lines().count(), 1);

    project.store.delete_run(&alpha.id).expect("delete run");
    assert_eq!(project.checkpoint_refs(), "");
}

#[test]
fn a_checkpoint_from_before_directory_tracking_never_restores_files() {
    let project = Project::new();
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "app.txt", "agent\n")
    });
    // The database as version 18 left it, with a checkpoint row already in it.
    let db = project.data.join("state.db");
    let conn = rusqlite::Connection::open(&db).expect("open db");
    for column in ["exec_dir", "head_after"] {
        // `head_after` is missing on a build that predates it.
        let _ = conn.execute(&format!("ALTER TABLE checkpoints DROP COLUMN {column}"), []);
    }
    conn.execute_batch("PRAGMA user_version = 18")
        .expect("set version");
    drop(conn);

    let store = SqliteStore::open(&db).expect("migrate");
    let checkpoints = store.list_checkpoints(&run.id).expect("list");
    assert_eq!(checkpoints.len(), 1, "the migration keeps the row");
    assert_eq!(checkpoints[0].exec_dir, None);

    let err = rewind_run_with_options(&store, &run.id, 1, true).expect_err("no directory");
    assert!(err.to_string().contains("--keep-files"), "{err}");
    assert_eq!(read(&project.repo, "app.txt"), "agent\n");
    rewind_run_with_options(&store, &run.id, 1, false).expect("conversation-only rewind");
    assert_eq!(read(&project.repo, "app.txt"), "agent\n");
}

/// One file git cannot delete must not leave `HEAD` on the agent's commit.
#[cfg(unix)]
#[test]
fn an_undeletable_file_does_not_leave_a_half_done_rewind() {
    use std::os::unix::fs::PermissionsExt;
    let project = Project::new();
    let run = project.start(&project.repo, "worker", None, |dir| {
        write(dir, "one.txt", "one\n")
    });
    let worktree = project.worktree(&run);
    let locked = worktree.join("locked");
    fs::create_dir(&locked).expect("mkdir");
    write(&locked, "file.txt", "stuck\n");
    let set_mode = |mode| fs::set_permissions(&locked, fs::Permissions::from_mode(mode));
    set_mode(0o555).expect("lock dir");

    let result = project.rewind(&run, 1);
    set_mode(0o755).expect("unlock dir");

    let err = result.expect_err("the leftover file is reported");
    assert!(err.contains("locked/file.txt"), "{err}");
    assert_eq!(
        git(&worktree, &["rev-parse", "HEAD"]),
        git(&project.repo, &["rev-parse", "main"])
    );
    assert_eq!(git(&worktree, &["status", "--porcelain"]), "?? locked/");
    project
        .rewind(&run, 1)
        .expect("a retry finishes the rewind");
    assert!(!locked.exists());
}
