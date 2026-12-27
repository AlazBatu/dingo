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
use dingo_core::store::{RunRecord, SqliteStore};
use dingo_core::trust::{approve_project_file, TrustKind};
use dingo_core::workspace::{cleanup_unshared_worktree_checked, MergePolicy};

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
        fs::write(request.working_dir.join("work.txt"), "work\n")?;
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
        cleanup_unshared_worktree_checked(&project.repo, Some(&copy), branch, false, false)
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
