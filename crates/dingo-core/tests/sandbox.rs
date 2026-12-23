//! macOS-only integration test for the `sandbox-exec` wrapper.

#![cfg(target_os = "macos")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use std::sync::{Mutex, MutexGuard};

use dingo_core::sandbox::{
    extra_writable_paths, wrap_command, wrap_command_with_denied_exec, SandboxMode, SandboxNetwork,
};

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

    fn sandboxed(&self, program: &str, args: &[&str]) -> Command {
        let extra = extra_writable_paths(&self.path, &[], SandboxMode::WorkspaceWrite);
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

fn sandbox_exec_present() -> bool {
    Path::new("/usr/bin/sandbox-exec").exists()
}

fn curl_present() -> bool {
    Command::new("curl")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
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
fn workspace_write_allows_workspace_but_blocks_home() {
    if !sandbox_exec_present() {
        return;
    }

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
fn extra_writable_path_allows_writes_outside_workspace() {
    if !sandbox_exec_present() {
        return;
    }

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
fn denied_exec_blocks_absolute_path_but_allows_other_commands() {
    if !sandbox_exec_present() {
        return;
    }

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
fn network_deny_blocks_curl() {
    if !sandbox_exec_present() {
        return;
    }
    if !curl_present() {
        return;
    }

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
fn workspace_write_cannot_plant_code_in_tool_homes() {
    if !sandbox_exec_present() {
        return;
    }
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
fn workspace_write_allows_dependency_caches() {
    if !sandbox_exec_present() {
        return;
    }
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
        gradle_lock,
        ".m2/repository/org/a.jar",
        ".local/share/pnpm/store/v10/files/00",
        ".cache/uv/archive-v0/a",
        "Library/Caches/go-build/00/a",
        "Library/Caches/pip/http-v2/a",
    ]
    .into_iter()
    .filter(|rel| !home.can_write(rel))
    .collect();
    assert!(blocked.is_empty(), "sandbox blocked {blocked:#?}");
}

#[test]
fn cargo_builds_a_new_dependency_in_a_relocated_cargo_home() {
    if !sandbox_exec_present() {
        return;
    }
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
fn writable_directory_cannot_become_a_link_to_a_read_only_one() {
    if !sandbox_exec_present() {
        return;
    }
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
