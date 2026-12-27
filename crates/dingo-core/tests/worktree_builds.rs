//! Real `cargo` builds in worktrees of one project, which must never run each other's code.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use dingo_core::workspace::{
    cleanup_unshared_worktree_checked, create_worktree, detect_git_repo, merge_worktree_branch,
    run_verification_commands_with_options_in_project, WorktreeHandle,
};

static ENV_LOCK: Mutex<()> = Mutex::new(());
const SETTINGS: [&str; 4] = [
    "CARGO_TARGET_DIR",
    "CARGO_BUILD_TARGET_DIR",
    "CARGO_BUILD_BUILD_DIR",
    "CARGO_HOME",
];

/// A Rust workspace whose program prints which checkout its library came from.
struct Project {
    folder: PathBuf,
    repo: PathBuf,
    before: Vec<(&'static str, Option<OsString>)>,
    _env: MutexGuard<'static, ()>,
}

impl Project {
    fn new() -> Self {
        let env = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let before = SETTINGS.map(|name| (name, std::env::var_os(name))).into();
        let name = format!("dingo-builds-{}", uuid::Uuid::new_v4());
        let folder = std::env::temp_dir().canonicalize().unwrap().join(name);
        let project = Self {
            repo: folder.join("project"),
            folder,
            before,
            _env: env,
        };
        for name in SETTINGS {
            std::env::remove_var(name);
        }
        // Not the one of this computer, which can have settings of its own.
        std::env::set_var("CARGO_HOME", project.folder.join("cargo-home"));
        let package = |name: &str, rest: &str| {
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{rest}")
        };
        for (file, text) in [
            (
                "Cargo.toml",
                "[workspace]\nresolver = \"2\"\nmembers = [\"code\", \"app\"]\n".to_owned(),
            ),
            ("code/Cargo.toml", package("code", "")),
            (
                "app/Cargo.toml",
                package("app", "[dependencies]\ncode = { path = \"../code\" }\n"),
            ),
            (
                "app/src/main.rs",
                "fn main() { println!(\"{}\", code::origin()); }\n".to_owned(),
            ),
        ] {
            write(&project.repo.join(file), &text);
        }
        set_origin(&project.repo, "project");
        project.git(&["init", "-q", "-b", "main"]);
        project.commit(&project.repo, "start");
        project
    }

    fn git_in(&self, folder: &Path, args: &[&str]) {
        let who = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
        let mut git = Command::new("git");
        let done = git.args(who).args(args).current_dir(folder).status();
        assert!(done.unwrap().success(), "git {args:?}");
    }

    fn git(&self, args: &[&str]) {
        self.git_in(&self.repo, args);
    }

    fn commit(&self, folder: &Path, message: &str) {
        self.git_in(folder, &["add", "-A"]);
        self.git_in(folder, &["commit", "-q", "-m", message]);
    }

    /// A worktree in which the library has the same signature and other code.
    fn worktree(&self, id: &str) -> WorktreeHandle {
        let repo = detect_git_repo(&self.repo).unwrap();
        let handle = create_worktree(&repo, &self.folder.join("data"), id).unwrap();
        set_origin(&handle.worktree_path, id);
        handle
    }

    /// Which code runs when Dingo checks `folder`.
    fn runs_in(&self, folder: &Path) -> String {
        let results = run_verification_commands_with_options_in_project(
            folder,
            &self.repo,
            &["cargo run --quiet --offline".to_owned()],
            Duration::from_secs(120),
            None,
        );
        assert!(results[0].passed, "{}", results[0].stderr);
        results[0].stdout.trim().to_owned()
    }

    /// Builds in turns, so that every build finds what the others left.
    fn assert_each_runs_its_own_code(&self, worktrees: [&WorktreeHandle; 2]) {
        let [one, two] = worktrees.map(|handle| handle.worktree_path.as_path());
        let ran: Vec<String> = [one, two, &self.repo, one, two]
            .map(|folder| self.runs_in(folder))
            .into();
        assert_eq!(ran, ["one", "two", "project", "one", "two"]);
    }

    fn remove(&self, handle: &WorktreeHandle) {
        let (folder, branch) = (&handle.worktree_path, &handle.branch_name);
        let removed = cleanup_unshared_worktree_checked(
            &self.repo,
            Some(folder),
            Some(branch),
            None,
            false,
            true,
        );
        assert_eq!(removed, Ok(true));
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        for (name, value) in &self.before {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
        let _ = fs::remove_dir_all(&self.folder);
    }
}

fn write(file: &Path, text: &str) {
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, text).unwrap();
}

fn set_origin(folder: &Path, origin: &str) {
    let text = format!("pub fn origin() -> &'static str {{ \"{origin}\" }}\n");
    write(&folder.join("code/src/lib.rs"), &text);
}

fn entries(folder: &Path) -> Vec<String> {
    let entries = fs::read_dir(folder).into_iter().flatten().flatten();
    entries
        .map(|entry| entry.file_name().into_string().unwrap())
        .collect()
}

#[test]
fn every_worktree_runs_its_own_code() {
    let project = Project::new();
    let (one, two) = (project.worktree("one"), project.worktree("two"));
    project.assert_each_runs_its_own_code([&one, &two]);
}

#[test]
fn a_target_dir_of_the_user_holds_every_build_and_mixes_none() {
    let project = Project::new();
    let target = project.folder.join("big-disk");
    std::env::set_var("CARGO_TARGET_DIR", &target);
    let (one, two) = (project.worktree("one"), project.worktree("two"));
    project.assert_each_runs_its_own_code([&one, &two]);
    for handle in [&one, &two] {
        assert!(!handle.worktree_path.join("target/debug").exists());
    }

    let own = target.join("dingo-worktrees");
    project.remove(&one);
    assert_eq!(entries(&own), ["two"]);
    project.commit(&two.worktree_path, "work");
    let (folder, branch) = (Some(two.worktree_path.as_path()), &two.branch_name);
    merge_worktree_branch(&project.repo, folder, branch, "main").unwrap();
    assert!(!own.exists());
    assert!(target.join("debug").exists(), "the project's own build");
}
