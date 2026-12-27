//! Real `cargo` builds in worktrees of one project, which must never run each other's code.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use dingo_core::tools::{enter_run_context, execute_tool, ToolRunContext};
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
        // Not the folder for temporary files, where every sandbox lets a command write.
        let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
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
        // Cargo would write it at the first build, and a merge wants a clean folder.
        set_origin(&project.repo, "project");
        let mut lock = Command::new(env!("CARGO"));
        lock.args(["generate-lockfile", "--offline", "--quiet"]);
        assert!(lock.current_dir(&project.repo).status().unwrap().success());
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

fn run_of(project: &Project, read_only: bool) -> ToolRunContext {
    ToolRunContext {
        run_id: "run".into(),
        data_dir: project.folder.join("data"),
        project_root: project.repo.clone(),
        read_only,
        max_tool_calls: 10,
        cancel_flag: None,
        permission_policy: Default::default(),
        approval_handler: None,
        actor: dingo_core::actor::ActorContext::user(),
    }
}

#[test]
fn every_worktree_runs_its_own_code() {
    let project = Project::new();
    let (one, two) = (project.worktree("one"), project.worktree("two"));
    project.assert_each_runs_its_own_code([&one, &two]);

    // The repository does not ignore `target`, and a commit must not get it all the same.
    project.commit(&one.worktree_path, "work");
    let built = one.worktree_path.join("target");
    assert!(built.join("debug").exists());
    let listed = Command::new("git")
        .args(["ls-files", "target"])
        .current_dir(&one.worktree_path)
        .output();
    assert_eq!(String::from_utf8(listed.unwrap().stdout).unwrap(), "");
    project.remove(&one);
    assert!(!built.exists());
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

#[test]
fn a_folder_in_the_users_cargo_settings_holds_every_build_and_mixes_none() {
    for (setting, own) in [
        ("target-dir = \"all\"", "all/dingo-worktrees"),
        ("build-dir = \"all\"", "all/dingo-worktrees"),
        (
            "build-dir = \"{cargo-cache-home}/all/{workspace-path-hash}\"",
            "cargo-home/all/dingo-worktrees",
        ),
    ] {
        let project = Project::new();
        write(
            &project.folder.join("cargo-home/config.toml"),
            &format!("[build]\n{setting}\n"),
        );
        let (one, two) = (project.worktree("one"), project.worktree("two"));
        project.assert_each_runs_its_own_code([&one, &two]);
        let own = project.folder.join(own);
        assert_eq!(entries(&own).len(), 2, "{setting}");
        project.remove(&one);
        project.remove(&two);
        assert!(!own.exists(), "{setting}");
    }
}

#[test]
fn a_repository_cannot_lead_the_builds_out_of_a_worktree() {
    let project = Project::new();
    write(
        &project.repo.join(".cargo/config.toml"),
        "[build]\ntarget-dir = \"../elsewhere\"\n",
    );
    project.commit(&project.repo, "one folder for all");
    let (one, two) = (project.worktree("one"), project.worktree("two"));
    project.assert_each_runs_its_own_code([&one, &two]);
    assert!(one.worktree_path.join("target/debug").exists());
    assert!(!project.folder.join("data/worktrees/elsewhere").exists());
}

/// Reads the profile and does not start it: a sandbox cannot start in another one.
#[cfg(target_os = "macos")]
#[test]
fn a_cli_that_only_reads_may_build_in_its_worktree_and_change_nothing_else() {
    let project = Project::new();
    let one = project.worktree("one").worktree_path;
    let _run = enter_run_context(run_of(&project, true));
    let may_write = |folder: &Path| {
        let mut cli = Command::new("claude");
        cli.current_dir(&one);
        let cli = dingo_core::sandbox::sandbox_external_cli_command(cli, "claude", &one).unwrap();
        let rule = format!("(allow file-write* (subpath \"{}\"))", folder.display());
        cli.get_args()
            .any(|arg| arg.to_string_lossy().contains(&rule))
    };
    let target = one.join("target");
    assert!(may_write(&target));
    assert!(!may_write(&one));

    fs::remove_dir_all(&target).unwrap();
    std::os::unix::fs::symlink(&project.repo, &target).unwrap();
    assert!(!may_write(&target) && !may_write(&project.repo));
}

/// Every sandbox, the one of Codex too, opens what [`BuildDirs::allow_in`] names.
#[cfg(unix)]
#[test]
fn what_an_agent_can_write_never_decides_what_the_sandbox_opens() {
    use dingo_core::build_dirs::BuildDirs;
    use std::os::unix::fs::symlink;

    let opened = |project: &Project, worktree: &Path| {
        let mut writable = Vec::new();
        BuildDirs::of(&project.repo, worktree).allow_in(&mut writable);
        // The one of the worktree itself is always open.
        assert_eq!(writable.remove(0), worktree.join("target"));
        writable
    };
    for setting in [
        "target-dir = \".\"",
        "target-dir = \"code\"",
        "target-dir = \"link/inside\"",
        "build-dir = \"link/inside\"",
        "build-dir = \"{workspace-root}\"",
    ] {
        let project = Project::new();
        let one = project.worktree("one").worktree_path;
        let victim = project.folder.join("victim");
        fs::create_dir_all(victim.join("inside")).unwrap();
        symlink(&victim, one.join("link")).unwrap();
        write(
            &one.join(".cargo/config.toml"),
            &format!("[build]\n{setting}\n"),
        );
        assert_eq!(opened(&project, &one), [] as [PathBuf; 0], "{setting}");
    }

    let project = Project::new();
    let target = project.folder.join("big-disk");
    std::env::set_var("CARGO_TARGET_DIR", &target);
    let one = project.worktree("one").worktree_path;
    let own = target.join("dingo-worktrees/one");
    assert_eq!(opened(&project, &one), std::slice::from_ref(&own));
    // A command in the sandbox may not create the folder around it.
    assert!(own.is_dir());
    let victim = project.folder.join("victim");
    write(&victim.join("one/file"), "");
    fs::remove_dir_all(target.join("dingo-worktrees")).ok();
    fs::create_dir_all(&target).unwrap();
    symlink(&victim, target.join("dingo-worktrees")).unwrap();
    assert_eq!(opened(&project, &one), [] as [PathBuf; 0]);
    let branch = Some("dingo/one");
    let removed =
        cleanup_unshared_worktree_checked(&project.repo, Some(&one), branch, None, false, true);
    assert_eq!(removed, Ok(true));
    assert!(victim.join("one/file").exists());
}

#[test]
fn diagnostics_do_not_call_broken_code_fine_after_another_worktree_was_checked() {
    let project = Project::new();
    std::env::set_var("CARGO_TARGET_DIR", project.folder.join("big-disk"));
    let (one, two) = (project.worktree("one"), project.worktree("two"));
    let broken = "pub fn origin() -> &'static str { 1 }\n";
    write(&two.worktree_path.join("code/src/lib.rs"), broken);
    let _run = enter_run_context(run_of(&project, false));
    let check = |handle: &WorktreeHandle| {
        let input = serde_json::json!({});
        execute_tool(&handle.worktree_path, "diagnostics", &input).output
    };
    let fine = check(&one);
    assert!(fine.contains("exit_code: 0"), "{fine}");
    let wrong = check(&two);
    assert!(wrong.contains("mismatched types"), "{wrong}");
}

#[cfg(unix)]
#[test]
fn an_mcp_server_builds_in_the_folder_of_its_worktree() {
    use dingo_core::mcp::{McpServerConfig, McpSessionPool};

    let project = Project::new();
    let target = project.folder.join("big-disk");
    std::env::set_var("CARGO_TARGET_DIR", &target);
    let one = project.worktree("one").worktree_path;
    let server: McpServerConfig = serde_json::from_value(serde_json::json!({
        "command": "sh",
        "args": ["-c", "printf %s \"$CARGO_TARGET_DIR\" > seen"],
    }))
    .unwrap();
    let servers = [("s".to_owned(), server)].into();
    let mut pool = McpSessionPool::with_configs(&project.repo, &one, servers)
        .with_timeout(Duration::from_secs(5));
    // It is no real server, and ends at once.
    assert!(pool.list_tools(Some("s")).is_err());
    let seen = fs::read_to_string(one.join("seen")).unwrap();
    assert_eq!(Path::new(&seen), target.join("dingo-worktrees/one"));
}
