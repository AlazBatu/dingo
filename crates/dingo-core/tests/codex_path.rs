// Genuine Unix-only case: the fixture CLIs are POSIX shell scripts and the test
// assumes POSIX executable permissions and `/usr/bin:/bin` layout.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use dingo_core::adapter::{AdapterRequest, AgentEvent, CliAdapter, ProgramAgent, ProviderId};
use dingo_core::cli_shims::resolve_cli_binary;
use dingo_core::tools::{enter_run_context, ToolRunContext};

fn executable(path: &Path, content: &str) {
    fs::write(path, content).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn codex_starts_with_minimal_daemon_path() {
    // Change HOME and PATH only in a private test process.
    if std::env::var_os("DINGO_TEST_NVM").is_none() {
        let home = std::env::temp_dir().join(format!("dingo-nvm-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&home).unwrap();
        let bin = home.join(".nvm/versions/node/v22.23.3/bin");
        fs::create_dir_all(&bin).unwrap();
        executable(&bin.join("codex"), "#!/usr/bin/env node\n");
        executable(
            &bin.join("node"),
            r#"#!/bin/sh
set -eu
test "$1" = "$HOME/.nvm/versions/node/v22.23.3/bin/codex"
test "${PATH%%:*}" = "$DINGO_DATA_DIR/shims"
case "$*" in *' -c approvals_reviewer="user" exec '*) ;; *' exec '*) exit 3 ;; esac
printf '%s\n' '{"type":"thread.started","thread_id":"nvm-test"}'
"#,
        );

        let older = home.join(".nvm/versions/node/v22.9.0/bin");
        fs::create_dir_all(&older).unwrap();
        executable(&older.join("node"), "#!/bin/sh\nexit 1\n");
        executable(&older.join("codex"), "#!/bin/sh\nexit 1\n");
        let result = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "codex_starts_with_minimal_daemon_path",
                "--nocapture",
            ])
            .env_clear()
            .env("DINGO_TEST_NVM", "1")
            .env("HOME", &home)
            .env("PATH", "/usr/bin:/bin")
            .status();
        fs::remove_dir_all(home).unwrap();
        assert!(result.unwrap().success());
        return;
    }

    let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
    let bin = home.join(".nvm/versions/node/v22.23.3/bin");
    // Never invoke a host CLI, even if installed under /usr/bin.
    assert_eq!(resolve_cli_binary("codex"), bin.join("codex"));
    let _guard = enter_run_context(ToolRunContext {
        run_id: "nvm-test".into(),
        data_dir: home.join("data"),
        project_root: home.clone(),
        read_only: false,
        max_tool_calls: 4,
        cancel_flag: None,
        permission_policy: Default::default(),
        approval_handler: None,
        actor: dingo_core::actor::ActorContext::user(),
    });
    let request = AdapterRequest {
        prompt: "ping".into(),
        working_dir: home,
        role_instructions: None,
    };
    let mut events = Vec::new();
    ProgramAgent::new(ProviderId::CODEX)
        .run(&request, &mut |ev| events.push(ev))
        .unwrap();
    assert!(events.iter().any(|ev| matches!(
        ev, AgentEvent::Started { session_id: Some(id), .. } if id == "nvm-test"
    )));
}
