//! macOS-only integration test for the `sandbox-exec` wrapper.

#![cfg(target_os = "macos")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use dingo_core::sandbox::{
    wrap_command, wrap_command_with_denied_exec, SandboxMode, SandboxNetwork,
};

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
