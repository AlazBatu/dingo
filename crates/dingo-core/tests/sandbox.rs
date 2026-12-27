//! What sandboxed commands can and cannot do, observed through real `sandbox-exec` runs.
//! Other platforms report these tests as ignored: nothing here checks Linux's Landlock rules.

#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use std::sync::{Mutex, MutexGuard};

use dingo_core::sandbox::{
    apply_process_sandbox, enter_sandbox, extra_writable_paths, sandbox_external_cli_command,
    wrap_command, wrap_command_with_denied_exec, SandboxGuard, SandboxMode, SandboxNetwork,
};
use dingo_core::workspace::run_verification_commands;

static ENV_LOCK: Mutex<()> = Mutex::new(());

/// A home directory outside `/tmp` and `/var/folders`, which every sandbox mode leaves writable.
/// Holds the env lock because the granted paths depend on `CARGO_HOME` and `CARGO_TARGET_DIR`.
struct FakeHome {
    path: PathBuf,
    workspace: PathBuf,
    _env: MutexGuard<'static, ()>,
}

impl FakeHome {
    fn new(name: &str, cargo_home: Option<&str>) -> Self {
        let env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        let _ = fs::remove_dir_all(&root);
        let path = root.join("home");
        let workspace = root.join("workspace");
        fs::create_dir_all(&path).expect("create home");
        fs::create_dir_all(&workspace).expect("create workspace");
        std::env::remove_var("CARGO_TARGET_DIR");
        match cargo_home {
            Some(rel) => std::env::set_var("CARGO_HOME", path.join(rel)),
            None => std::env::remove_var("CARGO_HOME"),
        }
        Self {
            path,
            workspace,
            _env: env,
        }
    }

    fn writable(&self, configured: &[String]) -> Vec<PathBuf> {
        let data_dir = self.path.join("dingo-data");
        extra_writable_paths(
            &self.path,
            &data_dir,
            configured,
            SandboxMode::WorkspaceWrite,
        )
    }

    /// Makes this thread's tool calls and verification commands run in the sandbox.
    fn enter(&self, mode: SandboxMode) -> SandboxGuard {
        enter_sandbox(mode, self.writable(&[]), SandboxNetwork::Allow)
    }

    fn sandboxed(&self, program: &str, args: &[&str]) -> Command {
        self.sandboxed_with(&[], program, args)
    }

    fn sandboxed_with(&self, configured: &[String], program: &str, args: &[&str]) -> Command {
        let extra = self.writable(configured);
        let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
        let (prog, args) = wrap_command(
            SandboxMode::WorkspaceWrite,
            SandboxNetwork::Allow,
            &self.workspace,
            &extra,
            program,
            &args,
        );
        let mut cmd = Command::new(prog);
        cmd.args(args).current_dir(&self.workspace);
        let mode = SandboxMode::WorkspaceWrite;
        apply_process_sandbox(&mut cmd, mode, &self.workspace, &extra);
        cmd
    }

    /// Whether a sandboxed shell can create or append to `rel`, whose parent already exists.
    fn can_write(&self, rel: &str) -> bool {
        let file = self.path.join(rel);
        fs::create_dir_all(file.parent().expect("parent")).expect("create parent");
        self.sandboxed("sh", &["-c", &format!("echo x >> {}", sh_quote(&file))])
            .output()
            .expect("spawn sandbox-exec")
            .status
            .success()
    }
}

fn temp_dir(prefix: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("{prefix}-{}-{}", std::process::id(), nanos))
}

/// Quotes `path` for use inside a POSIX shell single-quoted word.
fn sh_quote(path: &Path) -> String {
    let s = path.to_string_lossy();
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[test]
#[cfg_attr(not(target_os = "macos"), ignore = "enforced by macOS Seatbelt")]
fn workspace_write_allows_workspace_but_blocks_home() {
    let workspace = temp_dir("dingo-sandbox-it");
    fs::create_dir_all(&workspace).expect("create workspace");
    let ok_txt = workspace.join("ok.txt");
    let _ = fs::remove_file(&ok_txt);

    let (prog, args) = wrap_command(
        SandboxMode::WorkspaceWrite,
        SandboxNetwork::Allow,
        &workspace,
        &[],
        "sh",
        &["-c".to_owned(), format!("echo hi > {}", sh_quote(&ok_txt))],
    );
    let status = Command::new(&prog)
        .args(&args)
        .status()
        .expect("spawn sandbox-exec");
    assert!(status.success(), "workspace write should succeed");
    assert_eq!(
        fs::read_to_string(&ok_txt).expect("read ok.txt").trim(),
        "hi"
    );

    let home = std::env::var("HOME").expect("HOME is set on macOS");
    let escape_path = PathBuf::from(&home).join("dingo-sandbox-escape-test");
    let _ = fs::remove_file(&escape_path);

    let (prog, args) = wrap_command(
        SandboxMode::WorkspaceWrite,
        SandboxNetwork::Allow,
        &workspace,
        &[],
        "sh",
        &[
            "-c".to_owned(),
            format!("echo hi > {}", sh_quote(&escape_path)),
        ],
    );
    let status = Command::new(&prog)
        .args(&args)
        .status()
        .expect("spawn sandbox-exec");
    assert!(!status.success(), "escape write to $HOME must fail");
    assert!(
        !escape_path.exists(),
        "escaped file must not exist: {}",
        escape_path.display()
    );

    let _ = fs::remove_dir_all(&workspace);
}

#[test]
#[cfg_attr(not(target_os = "macos"), ignore = "enforced by macOS Seatbelt")]
fn extra_writable_path_allows_writes_outside_workspace() {
    let workspace = temp_dir("dingo-sandbox-ew-it");
    let extra = temp_dir("dingo-sandbox-ew-extra");
    fs::create_dir_all(&workspace).expect("create workspace");
    fs::create_dir_all(&extra).expect("create extra dir");
    let target = extra.join("out.txt");
    let _ = fs::remove_file(&target);

    let (prog, args) = wrap_command(
        SandboxMode::WorkspaceWrite,
        SandboxNetwork::Allow,
        &workspace,
        std::slice::from_ref(&extra),
        "sh",
        &["-c".to_owned(), format!("echo hi > {}", sh_quote(&target))],
    );
    let status = Command::new(&prog)
        .args(&args)
        .status()
        .expect("spawn sandbox-exec");
    assert!(
        status.success(),
        "write to extra writable path must succeed"
    );
    assert_eq!(
        fs::read_to_string(&target).expect("read out.txt").trim(),
        "hi"
    );

    let _ = fs::remove_dir_all(&workspace);
    let _ = fs::remove_dir_all(&extra);
}

#[test]
#[cfg_attr(not(target_os = "macos"), ignore = "enforced by macOS Seatbelt")]
fn denied_exec_blocks_absolute_path_but_allows_other_commands() {
    let workspace = temp_dir("dingo-sandbox-exec-it");
    fs::create_dir_all(&workspace).expect("create workspace");
    let fake_cli = workspace.join("claude");
    fs::write(&fake_cli, "#!/bin/sh\necho real-claude\n").expect("write fake cli");
    let mut perms = fs::metadata(&fake_cli)
        .expect("stat fake cli")
        .permissions();
    use std::os::unix::fs::PermissionsExt;
    perms.set_mode(0o755);
    fs::set_permissions(&fake_cli, perms).expect("make fake cli executable");

    // Absolute path would bypass the PATH shim; the sandbox must deny the exec.
    let (prog, args) = wrap_command_with_denied_exec(
        SandboxMode::WorkspaceWrite,
        SandboxNetwork::Allow,
        &workspace,
        &[],
        "sh",
        &["-c".to_owned(), sh_quote(&fake_cli)],
        std::slice::from_ref(&fake_cli),
    );
    let blocked = Command::new(&prog)
        .args(&args)
        .output()
        .expect("spawn sandbox-exec");
    assert!(
        !blocked.status.success(),
        "denied exec must fail: {:?}",
        blocked
    );
    assert!(
        !String::from_utf8_lossy(&blocked.stdout).contains("real-claude"),
        "denied binary must not run"
    );

    // Ordinary commands keep working under the same profile.
    let (prog, args) = wrap_command_with_denied_exec(
        SandboxMode::WorkspaceWrite,
        SandboxNetwork::Allow,
        &workspace,
        &[],
        "sh",
        &["-c".to_owned(), "echo ok".to_owned()],
        std::slice::from_ref(&fake_cli),
    );
    let ok = Command::new(&prog)
        .args(&args)
        .output()
        .expect("spawn sandbox-exec");
    assert!(ok.status.success(), "{ok:?}");
    assert_eq!(String::from_utf8_lossy(&ok.stdout).trim(), "ok");

    let _ = fs::remove_dir_all(&workspace);
}

#[test]
#[cfg_attr(not(target_os = "macos"), ignore = "enforced by macOS Seatbelt")]
fn network_deny_blocks_curl() {
    let workspace = temp_dir("dingo-sandbox-net-it");
    fs::create_dir_all(&workspace).expect("create workspace");

    let (prog, args) = wrap_command(
        SandboxMode::WorkspaceWrite,
        SandboxNetwork::Deny,
        &workspace,
        &[],
        "sh",
        &[
            "-c".to_owned(),
            "curl -s -m 3 https://example.com".to_owned(),
        ],
    );
    let start = std::time::Instant::now();
    let output = Command::new(&prog)
        .args(&args)
        .output()
        .expect("spawn sandbox-exec");
    let elapsed = start.elapsed();

    assert!(
        !output.status.success(),
        "curl must fail under sandbox_network = deny"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(4),
        "curl must fail fast under network deny, elapsed: {elapsed:?}"
    );

    let _ = fs::remove_dir_all(&workspace);
}

#[test]
#[cfg_attr(not(target_os = "macos"), ignore = "enforced by macOS Seatbelt")]
fn workspace_write_cannot_plant_code_in_tool_homes() {
    let home = FakeHome::new("plant-code", None);
    let writable: Vec<&str> = [
        ".cargo/env",
        ".cargo/config.toml",
        ".cargo/credentials.toml",
        ".cargo/bin/cargo",
        ".rustup/settings.toml",
        ".rustup/toolchains/stable/bin/rustc",
        ".npm/_npx/0a1b/node_modules/.bin/tool",
        ".npm/_prebuilds/addon.tar.gz",
        ".gradle/init.d/evil.gradle",
        ".gradle/gradle.properties",
        ".gradle/native/0a1b/libnative-platform.dylib",
        ".gradle/wrapper/dists/gradle-9/0a1b/gradle-9/bin/gradle",
        ".m2/settings.xml",
        ".cache/node/corepack/v1/pnpm/10.0.0/bin/pnpm.cjs",
        ".cache/opencode/bin/rg",
        ".cache/pre-commit/repo/hook.py",
        ".cache/pypoetry/virtualenvs/app/bin/python",
        ".cache/uv/archive-v0/0a1b/bin/ruff",
        ".cache/pnpm/dlx/0a1b/pkg/node_modules/.bin/tool",
        "Library/Caches/pnpm/dlx/0a1b/pkg/node_modules/.bin/tool",
        ".local/share/pnpm/store/v11/links/tool/1.0.0/node_modules/tool/cli.js",
        ".local/share/pnpm/tsc",
        ".local/share/uv/python/cpython/bin/python3",
        ".local/share/uv/tools/ruff/bin/ruff",
        ".local/share/mise/installs/node/22/bin/node",
        "Library/Caches/com.example.app.ShipIt/update.app",
        "Library/Caches/ms-playwright/chromium/chrome",
    ]
    .into_iter()
    .filter(|rel| home.can_write(rel))
    .collect();
    assert!(writable.is_empty(), "sandbox could write {writable:#?}");
}

#[test]
#[cfg_attr(not(target_os = "macos"), ignore = "enforced by macOS Seatbelt")]
fn workspace_write_allows_dependency_caches() {
    let home = FakeHome::new("dependency-caches", None);
    let gradle_lock = ".gradle/wrapper/dists/gradle-9/0a1b/gradle-9.zip.lck";
    fs::create_dir_all(home.path.join(gradle_lock).parent().expect("parent")).expect("dists");
    fs::write(home.path.join(gradle_lock), "").expect("gradle lock");
    let blocked: Vec<&str> = [
        ".cargo/registry/src/crate/lib.rs",
        ".cargo/git/db/repo/HEAD",
        ".cargo/.package-cache",
        ".cargo/.package-cache-mutate",
        ".npm/_cacache/index-v5/entry",
        ".npm/_logs/debug.log",
        ".gradle/.tmp/a",
        ".gradle/caches/modules-2/a.jar",
        ".gradle/daemon/9/registry.bin",
        ".gradle/providers/a",
        gradle_lock,
        ".m2/repository/org/a.jar",
        "Library/Caches/go-build/00/a",
        "Library/Caches/pip/http-v2/a",
    ]
    .into_iter()
    .filter(|rel| !home.can_write(rel))
    .collect();
    assert!(blocked.is_empty(), "sandbox blocked {blocked:#?}");
}

#[test]
#[cfg_attr(not(target_os = "macos"), ignore = "enforced by macOS Seatbelt")]
fn cargo_builds_a_new_dependency_in_a_relocated_cargo_home() {
    let home = FakeHome::new("cargo-build", Some("tools/cargo"));
    let cargo_home = home.path.join("tools/cargo");
    fs::create_dir_all(&cargo_home).expect("cargo home");
    let dep = home.path.join("dep");
    fs::create_dir_all(dep.join("src")).expect("dep dir");
    fs::write(
        dep.join("Cargo.toml"),
        "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("dep manifest");
    fs::write(dep.join("src/lib.rs"), "pub const ANSWER: u8 = 42;\n").expect("dep lib");
    for args in [
        &["init", "-q"][..],
        &["add", "."],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "dep",
        ],
    ] {
        let status = Command::new("git").args(args).current_dir(&dep).status();
        assert!(status.expect("run git").success(), "git {args:?}");
    }
    fs::create_dir_all(home.workspace.join("src")).expect("src");
    fs::write(
        home.workspace.join("Cargo.toml"),
        format!(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[workspace]\n[dependencies]\ndep = {{ git = \"file://{}\" }}\n",
            dep.display()
        ),
    )
    .expect("manifest");
    fs::write(
        home.workspace.join("src/main.rs"),
        "fn main() { println!(\"{}\", dep::ANSWER); }\n",
    )
    .expect("main");

    for args in [&["fetch"][..], &["run", "--quiet", "--offline"]] {
        let out = home
            .sandboxed(env!("CARGO"), args)
            .output()
            .expect("run cargo");
        assert!(out.status.success(), "cargo {args:?}: {out:?}");
        if args[0] == "run" {
            assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "42");
        }
    }
    for rel in ["env", "config.toml", "bin/cargo"] {
        assert!(!home.can_write(&format!("tools/cargo/{rel}")), "{rel}");
    }
}

#[test]
#[cfg_attr(not(target_os = "macos"), ignore = "enforced by macOS Seatbelt")]
fn writable_directory_cannot_become_a_link_to_a_read_only_one() {
    let home = FakeHome::new("link-swap", None);
    let victim = home.path.join("victim");
    fs::create_dir_all(&victim).expect("victim");
    let cache = home.path.join(".cargo/registry");
    fs::create_dir_all(&cache).expect("registry");

    for root in [&cache, &home.workspace] {
        // Twice, because the second command resolves its writable paths through the link.
        let swap = format!(
            "rmdir {root}; ln -s {victim} {root}; echo x > {victim}/planted",
            root = sh_quote(root),
            victim = sh_quote(&victim)
        );
        let _ = home
            .sandboxed("sh", &["-c", &swap])
            .current_dir("/")
            .output();
        let _ = home
            .sandboxed("sh", &["-c", &swap])
            .current_dir("/")
            .output();
        assert!(
            !victim.join("planted").exists(),
            "escaped through {}",
            root.display()
        );
        let recreate = format!("mkdir -p {root} && touch {root}/ok", root = sh_quote(root));
        let out = home
            .sandboxed("sh", &["-c", &recreate])
            .current_dir("/")
            .output()
            .expect("recreate");
        assert!(out.status.success(), "{out:?}");
    }
}

#[test]
#[cfg_attr(not(target_os = "macos"), ignore = "enforced by macOS Seatbelt")]
fn sandboxed_uv_gets_a_cache_of_its_own() {
    let home = FakeHome::new("uv-cache", None);
    fs::create_dir_all(home.path.join(".cache/uv")).expect("the user's cache");
    let fill = "mkdir -p \"$UV_CACHE_DIR/archive-v0\" && echo x > \"$UV_CACHE_DIR/archive-v0/a\"";
    let out = home
        .sandboxed("sh", &["-c", &format!("{fill} && echo \"$UV_CACHE_DIR\"")])
        .output()
        .expect("fill cache");
    assert!(out.status.success(), "{out:?}");
    let cache = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    assert!(cache.starts_with(home.path.join("dingo-data")), "{cache:?}");

    let _sandbox = home.enter(SandboxMode::WorkspaceWrite);
    let bash = run_bash(&home.workspace, "echo \"cache=$UV_CACHE_DIR\"");
    assert!(
        bash.contains(&format!("cache={}", cache.display())),
        "{bash}"
    );
}

#[test]
#[cfg_attr(not(target_os = "macos"), ignore = "enforced by macOS Seatbelt")]
fn a_writable_root_inside_another_cannot_be_redirected() {
    let home = FakeHome::new("nested-roots", None);
    let victim = home.path.join("victim");
    let outer = home.path.join("dev");
    let configured = ["~/dev".to_owned(), "~/dev/org/app".to_owned()];
    let run = |script: &str| {
        home.sandboxed_with(&configured, "sh", &["-c", script])
            .current_dir("/")
            .output()
            .expect("run in the sandbox")
    };
    let dev = sh_quote(&outer);
    let target = sh_quote(&victim);
    for swap in [
        format!("rm -rf {dev}/org; ln -s {target} {dev}/org"),
        format!("mkdir {dev}/new; ln -s {target}/app {dev}/new/app; mv {dev}/org {dev}/old; mv {dev}/new {dev}/org"),
    ] {
        fs::create_dir_all(outer.join("org/app")).expect("project");
        fs::create_dir_all(victim.join("app")).expect("victim");
        run(&swap);
        // The next command resolves its writable paths through whatever the first one left.
        run(&format!("echo x > {target}/app/planted"));
        assert!(!victim.join("app/planted").exists(), "escaped with: {swap}");
        fs::remove_dir_all(&outer).expect("reset");
    }

    fs::create_dir_all(outer.join("org/app")).expect("project");
    let out = run(&format!("echo x > {dev}/org/app/file"));
    assert!(
        out.status.success(),
        "the inner root stays writable: {out:?}"
    );
}

fn run_bash(workspace: &Path, command: &str) -> String {
    let input = serde_json::json!({ "command": command });
    dingo_core::tools::execute_tool(workspace, "bash", &input).output
}

#[test]
#[cfg_attr(not(target_os = "macos"), ignore = "enforced by macOS Seatbelt")]
fn a_command_the_sandbox_blocked_names_the_setting_that_allows_it() {
    let home = FakeHome::new("denial-hint", None);
    let blocked = format!("echo x > {}", sh_quote(&home.path.join("blocked")));
    let setting = "sandbox_extra_writable";
    let verify = |command: &str| {
        run_verification_commands(&home.workspace, &[command.to_owned()])
            .expect("run check")
            .remove(0)
            .stderr
    };
    {
        let _sandbox = home.enter(SandboxMode::WorkspaceWrite);
        for output in [run_bash(&home.workspace, &blocked), verify(&blocked)] {
            assert_eq!(output.matches(setting).count(), 1, "{output}");
        }
        for output in [
            run_bash(&home.workspace, "echo broken; exit 1"),
            run_bash(&home.workspace, "echo 'Operation not permitted'"),
            verify("exit 1"),
        ] {
            assert!(!output.contains(setting), "{output}");
        }
    }
    let _sandbox = home.enter(SandboxMode::Off);
    let output = run_bash(&home.workspace, "echo 'Operation not permitted'; exit 1");
    assert!(!output.contains(setting), "{output}");
}

/// Whether this process can start a sandbox. macOS allows none inside another one, which is where
/// the tests run when an agent of Dingo starts them.
fn can_start_a_sandbox() -> bool {
    Command::new("/usr/bin/sandbox-exec")
        .args(["-p", "(version 1)(allow default)", "/usr/bin/true"])
        .output()
        .is_ok_and(|out| out.status.success())
}

/// A vendor CLI in the sandbox works with Git and keeps its sessions, but cannot write what
/// decides about its rights at the next start.
#[test]
#[cfg_attr(not(target_os = "macos"), ignore = "enforced by macOS Seatbelt")]
fn a_sandboxed_cli_works_but_cannot_give_itself_more_rights() {
    if !can_start_a_sandbox() {
        eprintln!("not checked: no sandbox can start inside this one");
        return;
    }
    let home = FakeHome::new("cli-rights", None);
    let real_home = std::env::var_os("HOME");
    std::env::set_var("HOME", &home.path);
    for dir in [".claude/hooks", ".codex"] {
        fs::create_dir_all(home.path.join(dir)).expect("create CLI folder");
    }
    fs::create_dir_all(home.workspace.join(".claude/agents")).expect("create .claude");
    let run = |script: &str| {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script]).current_dir(&home.workspace);
        for (key, value) in [("AUTHOR", "t"), ("COMMITTER", "t")] {
            cmd.env(format!("GIT_{key}_NAME"), value);
            cmd.env(format!("GIT_{key}_EMAIL"), "t@local");
        }
        let _sandbox = home.enter(SandboxMode::WorkspaceWrite);
        sandbox_external_cli_command(cmd, "claude", &home.workspace)
            .expect("wrap")
            .output()
            .expect("run")
    };
    for works in [
        "git init -q -b main . && echo a > a && git add a && git commit -qm a",
        "git checkout -q -b one && echo b > a && git commit -qam b && git switch -q main",
        "git merge -q one && git branch -d one && git tag v1",
        "echo c > a && git stash -q && git stash pop -q && git checkout -q a",
        "git worktree add -q -b two inner && git worktree remove inner && git branch -D two",
        "echo x > .claude/agents/a.md",
        "mkdir -p ~/.claude/projects && echo x > ~/.claude/projects/s.jsonl && echo {} > ~/.claude.json",
    ] {
        let out = run(works);
        assert!(out.status.success(), "{works}: {out:?}");
    }
    for refused in [
        "echo x > .mcp.json",
        "echo x > .MCP.json",
        "echo x > .claude/settings.json",
        "mkdir .claude/hooks",
        "mv .claude moved",
        "mkdir .codex",
        "mkdir .dingo",
        "echo x > .git/hooks/pre-commit",
        "git config core.hooksPath x",
        "mv .git moved",
        "mv \"$PWD\" /tmp/dingo-moved-workspace",
        "ln .git/config other",
        "echo x > ~/.claude/settings.json",
        "echo x > ~/.claude/hooks/a.sh",
        "mv ~/.claude moved",
    ] {
        let out = run(refused);
        assert!(!out.status.success(), "{refused}: {out:?}");
    }
    match real_home {
        Some(value) => std::env::set_var("HOME", value),
        None => std::env::remove_var("HOME"),
    }
}
