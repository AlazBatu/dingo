//! A temp git repo driven through real runs, for the tests of `dingo rewind`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Once;

use dingo_core::adapter::{AdapterError, AdapterRequest, AgentEvent, CliAdapter, CliKind};
use dingo_core::engine::{continue_run, execute_run, ContinueOptions, RunOptions};
use dingo_core::permissions::PermissionPolicy;
use dingo_core::rewind::rewind_run_with_options;
use dingo_core::store::{RunRecord, SqliteStore};
use dingo_core::workspace::{merge_worktree_branch, MergePolicy};

/// An agent turn that does `0` in its working directory.
struct Turn<'a>(&'a (dyn Fn(&Path) + Sync));

impl CliAdapter for Turn<'_> {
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
pub struct Project {
    pub root: PathBuf,
    pub repo: PathBuf,
    pub data: PathBuf,
    pub store: SqliteStore,
}

impl Project {
    pub fn new() -> Self {
        // Without Solo mode Alpha may not write at all.
        static SOLO: Once = Once::new();
        SOLO.call_once(|| {
            let home = PathBuf::from(std::env::var_os("HOME").expect("isolated home"));
            fs::create_dir_all(home.join(".dingo")).expect("create user config dir");
            write(
                &home,
                ".dingo/config.toml",
                "[defaults]\nalpha_solo = true\n",
            );
        });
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
    pub fn start(
        &self,
        dir: &Path,
        role: &str,
        parent: Option<&str>,
        turn: impl Fn(&Path) + Sync,
    ) -> RunRecord {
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
        execute_run(&self.store, &Turn(&turn), None, &options, &mut |_| {}).expect("run turn")
    }

    /// Continues `run`; an empty `prompt` is a wake-up without a user turn.
    pub fn follow_up(&self, run: &RunRecord, prompt: &str, turn: impl Fn(&Path) + Sync) {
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
            &Turn(&turn),
            None,
            &options,
            &mut |_| {},
        )
        .expect("follow-up turn");
    }

    pub fn worktree(&self, owner: &RunRecord) -> PathBuf {
        let run = self.store.get_run(&owner.id).expect("get run");
        run.expect("run exists").worktree_path.expect("worktree")
    }

    /// Merges the worktree `owner` holds, as `dingo merge` does.
    pub fn merge(&self, owner: &RunRecord) {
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

    /// Undoes the last `steps` turns of `run`, files included.
    pub fn rewind(&self, run: &RunRecord, steps: usize) -> Result<(), String> {
        rewind_run_with_options(&self.store, &run.id, steps, true)
            .map(drop)
            .map_err(|err| err.to_string())
    }

    /// Expects the undo of `run` in `dir` to be refused without changing anything there, and
    /// returns why.
    #[track_caller]
    pub fn rewind_refused(&self, dir: &Path, run: &RunRecord, steps: usize) -> String {
        let before = everything(dir);
        let err = self.rewind(run, steps).expect_err("the undo is refused");
        assert_eq!(everything(dir), before, "a refused undo changed something");
        err
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

pub fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=user", "-c", "user.email=user@local"])
        .args(["-c", "protocol.file.allow=always"])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run git");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "git {args:?} failed: {stderr}");
    String::from_utf8_lossy(&out.stdout).trim_end().to_owned()
}

pub fn commit_all(dir: &Path, message: &str) {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", message]);
}

pub fn write(dir: &Path, name: &str, text: impl AsRef<[u8]>) {
    fs::write(dir.join(name), text).expect("write file");
}

pub fn read(dir: &Path, name: &str) -> String {
    fs::read_to_string(dir.join(name)).unwrap_or_default()
}

pub fn status(dir: &Path) -> String {
    git(dir, &["--no-optional-locks", "status", "--porcelain"])
}

/// Every file of `dir` except git's own, by path; a symlink maps to its target.
pub fn files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(dir).expect("read dir") {
            let path = entry.expect("dir entry").path();
            let name = path.strip_prefix(root).expect("inside root").to_path_buf();
            let meta = fs::symlink_metadata(&path).expect("metadata");
            if meta.is_symlink() {
                let target = fs::read_link(&path).expect("read link");
                out.insert(name, target.to_string_lossy().into_owned().into_bytes());
            } else if meta.is_file() {
                out.insert(name, fs::read(&path).unwrap_or_default());
            } else if path.file_name().is_some_and(|name| name != ".git") {
                walk(root, &path, out);
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

/// What a refused undo must leave byte-identical: files, index, `HEAD`, and refs.
pub fn everything(dir: &Path) -> (BTreeMap<PathBuf, Vec<u8>>, Vec<u8>, String, String) {
    let index = dir.join(git(dir, &["rev-parse", "--git-path", "index"]));
    let head = dir.join(git(dir, &["rev-parse", "--git-path", "HEAD"]));
    (
        files(dir),
        fs::read(index).unwrap_or_default(),
        fs::read_to_string(head).expect("read HEAD"),
        git(dir, &["for-each-ref"]),
    )
}
