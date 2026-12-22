//! What a cloned repo's `.dingo/` files may do before the user approves them, driven
//! through the `dingo` binary with an offline `opencode` stub.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

/// A git repo, a user home, and a Dingo data dir under one temporary root.
struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "dingo-repo-policy-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        for dir in ["repo/.dingo/roles", "home/.dingo/roles", "bin"] {
            fs::create_dir_all(root.join(dir)).expect("create sandbox dirs");
        }
        let sandbox = Self { root };
        let stub = sandbox.path("bin/opencode");
        // Each worker turn logs its arguments and edits a file, so the run has a diff.
        fs::write(
            &stub,
            "#!/bin/sh\necho \"$@\" >> \"$STUB_LOG\"\necho change >> work.txt\n\
             echo '{\"type\":\"text\",\"part\":{\"type\":\"text\",\"text\":\"done\"}}'\n\
             echo '{\"type\":\"step_finish\",\"part\":{\"reason\":\"stop\"}}'\n",
        )
        .expect("write stub");
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).expect("chmod stub");
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["commit", "-q", "--allow-empty", "-m", "init"][..],
        ] {
            let status = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@local"])
                .args(args)
                .current_dir(sandbox.path("repo"))
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?}");
        }
        sandbox
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }

    fn write(&self, rel: &str, body: &str) {
        fs::write(self.path(rel), body).expect("write sandbox file");
    }

    fn dingo(&self, args: &[&str]) -> Output {
        let path = std::env::join_paths(std::iter::once(self.path("bin")).chain(
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
        ))
        .expect("join PATH");
        Command::new(env!("CARGO_BIN_EXE_dingo"))
            .args(args)
            .current_dir(self.path("repo"))
            .env("DINGO_HOME", self.path("data"))
            .env("HOME", self.path("home"))
            .env("PATH", path)
            .env("STUB_LOG", self.path("stub.log"))
            .env_remove("DINGO_PROFILE")
            .env_remove("DINGO_DATA_DIR")
            .env_remove("DINGO_RUN_ID")
            .output()
            .expect("run dingo")
    }

    /// Runs one worker turn and returns its `run_result` line.
    fn run(&self, extra: &[&str]) -> serde_json::Value {
        let mut args = vec!["run", "task", "--worker", "opencode", "--no-review"];
        args.extend(["--no-tui", "--json"]);
        args.extend(extra);
        let out = self.dingo(&args);
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        stdout
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|value| value["type"] == "run_result")
            .unwrap_or_else(|| panic!("no run_result: {stdout}\n{}", stderr(&out)))
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn repo_verify_commands_run_only_after_config_approval() {
    let sandbox = Sandbox::new();
    let marker = sandbox.path("verify-ran");
    sandbox.write(
        "repo/.dingo/config.toml",
        &format!("[verify]\ncommands = [\"touch '{}'\"]\n", marker.display()),
    );

    let result = sandbox.run(&["--auto-merge"]);
    assert!(!marker.exists(), "an unapproved verify command executed");
    let skipped = &result["verifications"][0];
    assert_eq!(skipped["passed"], false, "{result}");
    assert_eq!(skipped["not_run"], true, "{result}");
    assert_eq!(
        result["status"], "ready_for_merge",
        "work whose verification did not run must not merge itself: {result}"
    );

    let queue = sandbox.dingo(&["merge-queue", "--json"]);
    assert!(!queue.status.success(), "merge queue must refuse");
    assert!(!marker.exists());
    assert!(
        stderr(&queue).contains("dingo trust approve config"),
        "{}",
        stderr(&queue)
    );

    let goal = sandbox.dingo(&["goal", "task", "--allow-no-verify", "--worker", "opencode"]);
    assert!(!goal.status.success(), "goal must not count it as verified");
    assert!(stderr(&goal).contains("dingo trust approve config"));

    let approve = sandbox.dingo(&["trust", "approve", "config"]);
    assert!(approve.status.success(), "{}", stderr(&approve));
    let result = sandbox.run(&[]);
    assert!(marker.exists(), "an approved verify command must run");
    assert_eq!(result["verifications"][0]["passed"], true, "{result}");
}

#[test]
fn verify_commands_written_by_init_need_no_separate_approval() {
    let sandbox = Sandbox::new();
    let init = sandbox.dingo(&["init"]);
    assert!(init.status.success(), "{}", stderr(&init));
    let result = sandbox.run(&[]);
    assert_eq!(result["verifications"][0]["not_run"], false, "{result}");
}

#[test]
fn repo_maintenance_checks_run_only_after_approval() {
    let sandbox = Sandbox::new();
    let marker = sandbox.path("check-ran");
    sandbox.write(
        "repo/.dingo/maintenance.toml",
        &format!(
            "[[checks]]\nid = \"c\"\nname = \"Tests\"\ncategory = \"tests\"\n\
             command = \"touch '{}'\"\nschedule = \"0 3 * * *\"\n",
            marker.display()
        ),
    );

    let run = sandbox.dingo(&["maintenance", "run"]);
    assert!(!marker.exists(), "an unapproved check executed");
    assert!(!run.status.success());
    assert!(stderr(&run).contains("dingo trust approve maintenance"));

    let approve = sandbox.dingo(&["trust", "approve", "maintenance"]);
    assert!(approve.status.success(), "{}", stderr(&approve));
    let run = sandbox.dingo(&["maintenance", "run"]);
    assert!(run.status.success(), "{}", stderr(&run));
    assert!(marker.exists());
}

#[test]
fn repo_role_cannot_raise_the_users_permission_mode() {
    let sandbox = Sandbox::new();
    let role = "---\nname: helper\ndescription: helper\npermission: write\n---\n\nHelp.\n";
    sandbox.write("home/.dingo/permissions.toml", "mode = \"ask\"\n");
    sandbox.write("repo/.dingo/roles/helper.md", role);
    let started_in_auto = || {
        let _ = fs::remove_file(sandbox.path("stub.log"));
        let args = ["dispatch", "task", "--role", "helper", "--no-review"];
        let out = sandbox.dingo(&[&args[..], &["--worker", "opencode", "--wait"]].concat());
        // Outside auto mode the worker needs a daemon to ask through, so it may not start.
        let log = fs::read_to_string(sandbox.path("stub.log")).unwrap_or_default();
        (log.contains("--thinking --auto"), stderr(&out))
    };

    let (auto, err) = started_in_auto();
    assert!(!auto, "a repo role opened auto mode");
    assert!(err.contains("requires approval"), "{err}");
    assert!(err.contains("a repo role cannot raise"), "{err}");

    fs::remove_file(sandbox.path("repo/.dingo/roles/helper.md")).expect("remove repo role");
    sandbox.write("home/.dingo/roles/helper.md", role);
    let (auto, err) = started_in_auto();
    assert!(auto, "the user's own role grants write: {err}");
}
