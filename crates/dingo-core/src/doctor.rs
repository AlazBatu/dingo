//! End-to-end environment, CLI, OAuth, daemon, storage, and MCP diagnostics (`dingo doctor`).

use std::path::Path;
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::config::ProjectConfig;
use crate::mcp::discover_mcp_servers;
use crate::permissions::load_permission_policy;
use crate::providers::{resolve_antigravity_token, resolve_claude_tokens};
use crate::server::{is_daemon_running, socket_path};
use crate::skipped::{skipped_in, Reason, Skipped, Subject};
use crate::store::SqliteStore;
use crate::trust::TrustKind;

/// Severity outcome for a single diagnostic check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DoctorStatus {
    Ok,
    Warn,
    Fail,
}

impl DoctorStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Fail => "fail",
        }
    }

    pub const fn badge(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::Warn => "WARN",
            Self::Fail => "FAIL",
        }
    }
}

/// One diagnostic probe result produced by [`run_doctor`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorCheck {
    pub category: String,
    pub name: String,
    pub status: DoctorStatus,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

/// Aggregated report returned by [`run_doctor`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorReport {
    pub ok: bool,
    pub checks: Vec<DoctorCheck>,
}

/// `true` when a CLI probe was refused by Dingo's PATH shim inside a run. Doctor must not report
/// that as a broken installation: direct CLI calls are intentionally blocked there.
fn is_shim_block(inside_run: bool, shimmed: bool, exit_code: Option<i32>) -> bool {
    inside_run && shimmed && exit_code == Some(crate::cli_shims::BLOCKED_EXIT_CODE)
}

fn probe_cli_version(binary: &str, args: &[&str]) -> DoctorCheck {
    let inside_run = std::env::var_os("DINGO_RUN_ID").is_some();
    let shimmed = crate::cli_shims::SHIMMED_CLIS.contains(&binary);
    let mut cmd = crate::cli_shims::probe_command(binary);
    cmd.args(args);
    match crate::process::command_output(cmd) {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let line = stdout
                .lines()
                .chain(stderr.lines())
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("available")
                .to_owned();
            DoctorCheck {
                category: "cli".to_owned(),
                name: binary.to_owned(),
                status: DoctorStatus::Ok,
                detail: line,
                hint: None,
            }
        }
        Ok(out) if is_shim_block(inside_run, shimmed, out.status.code()) => DoctorCheck {
            category: "cli".to_owned(),
            name: binary.to_owned(),
            status: DoctorStatus::Ok,
            detail: "direct call blocked inside a run; delegate with `dingo dispatch`".to_owned(),
            hint: None,
        },
        Ok(out) => DoctorCheck {
            category: "cli".to_owned(),
            name: binary.to_owned(),
            status: DoctorStatus::Warn,
            detail: format!("exited with status {:?}", out.status.code()),
            hint: Some(format!("verify `{binary}` installation in PATH")),
        },
        Err(_) => DoctorCheck {
            category: "cli".to_owned(),
            name: binary.to_owned(),
            status: DoctorStatus::Warn,
            detail: "not found in PATH".to_owned(),
            hint: Some(format!(
                "install `{binary}` if you plan to use this backend"
            )),
        },
    }
}

fn probe_claude_oauth() -> DoctorCheck {
    match resolve_claude_tokens() {
        Ok(_) => DoctorCheck {
            category: "auth".to_owned(),
            name: "claude-oauth".to_owned(),
            status: DoctorStatus::Ok,
            detail: "OAuth token resolved".to_owned(),
            hint: None,
        },
        Err(err) => DoctorCheck {
            category: "auth".to_owned(),
            name: "claude-oauth".to_owned(),
            status: DoctorStatus::Warn,
            detail: err.to_string(),
            hint: Some("run `claude` to sign in and populate Claude Code credentials".to_owned()),
        },
    }
}

fn probe_antigravity_oauth() -> DoctorCheck {
    match resolve_antigravity_token() {
        Ok(_) => DoctorCheck {
            category: "auth".to_owned(),
            name: "antigravity".to_owned(),
            status: DoctorStatus::Ok,
            detail: "bearer token resolved".to_owned(),
            hint: None,
        },
        Err(err) => DoctorCheck {
            category: "auth".to_owned(),
            name: "antigravity".to_owned(),
            status: DoctorStatus::Warn,
            detail: err.to_string(),
            hint: Some("run `agy auth login` to refresh Antigravity credentials".to_owned()),
        },
    }
}

/// Warns when the project checkout has uncommitted work.
///
/// `dingo merge` and the worktree sweep refuse a dirty repository, which otherwise looks like an
/// unexplained failure. Returns `None` outside a Git repository so `doctor` stays quiet there.
fn probe_git_worktree(project_root: &Path) -> Option<DoctorCheck> {
    let out = Command::new("git")
        .arg("-C")
        .arg(project_root)
        .args(["status", "--porcelain"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let dirty = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .count();
    Some(if dirty == 0 {
        DoctorCheck {
            category: "project".to_owned(),
            name: "git-worktree".to_owned(),
            status: DoctorStatus::Ok,
            detail: "clean".to_owned(),
            hint: None,
        }
    } else {
        DoctorCheck {
            category: "project".to_owned(),
            name: "git-worktree".to_owned(),
            status: DoctorStatus::Warn,
            detail: format!("{dirty} uncommitted path(s) in the main checkout"),
            hint: Some(
                "commit or stash them before `dingo merge` / `dingo gc`; merges refuse a dirty tree"
                    .to_owned(),
            ),
        }
    })
}

/// Reports a project file or MCP server that is not approved or cannot be used.
fn probe_skipped(skipped: &Skipped, project_root: &Path, data_dir: &Path) -> DoctorCheck {
    let effect = match skipped.effect.as_str() {
        "" => "nothing in it needs approval",
        effect => effect,
    };
    let approve = |kind, target| crate::trust::approval_hint(data_dir, kind, target, project_root);
    let (category, approve) = match &skipped.subject {
        Subject::File(kind) => ("approval", approve(*kind, None)),
        Subject::McpServer(name) => ("mcp", approve(TrustKind::Mcp, Some(name))),
        // Its servers are approved one by one, once it can be read.
        Subject::McpFile(_) => ("mcp", String::new()),
        Subject::Cli(kind) => ("approval", approve(*kind, None)),
    };
    let (detail, hint) = match &skipped.reason {
        Reason::NotApproved => (format!("present but not approved; {effect}"), approve),
        Reason::ChangedSinceApproval => (
            format!("present but not approved, since it changed after you approved it; {effect}"),
            approve,
        ),
        Reason::Unusable(why) => (
            format!("cannot be used; {effect}"),
            crate::trust::printable(why),
        ),
    };
    DoctorCheck {
        category: category.to_owned(),
        name: match &skipped.subject {
            // The CLI itself has a check under its bare name.
            Subject::Cli(kind) => format!("{} repository settings", kind.as_str()),
            subject => crate::trust::printable(subject.name()),
        },
        status: if skipped.effect.is_empty() {
            DoctorStatus::Ok
        } else {
            DoctorStatus::Warn
        },
        detail,
        hint: Some(hint),
    }
}

/// Summarizes the declared capabilities of every CLI adapter.
fn probe_adapter_capabilities() -> DoctorCheck {
    let caps = crate::capabilities::all_adapter_capabilities();
    let names: Vec<&str> = caps.iter().map(|c| c.name.as_str()).collect();
    let lines: Vec<String> = caps
        .iter()
        .map(crate::capabilities::format_capabilities_summary)
        .collect();

    if caps.is_empty() {
        return DoctorCheck {
            category: "capabilities".to_owned(),
            name: "adapter-matrix".to_owned(),
            status: DoctorStatus::Warn,
            detail: "no adapters declared".to_owned(),
            hint: Some("declare CliKind capabilities in dingo-core::capabilities".to_owned()),
        };
    }

    DoctorCheck {
        category: "capabilities".to_owned(),
        name: "adapter-matrix".to_owned(),
        status: DoctorStatus::Ok,
        detail: format!(
            "{} adapters declared: {}\n       {}",
            caps.len(),
            names.join(", "),
            lines.join("\n       ")
        ),
        hint: None,
    }
}

/// What it means that the running daemon is not the installed build.
pub const OLDER_DAEMON: &str = "the running daemon is an older build than this `dingo`, so its \
     runs still follow the rules of that build, such as which project files need your approval";

/// How to end the state [`OLDER_DAEMON`] describes.
pub const REPLACE_OLDER_DAEMON: &str =
    "Run `dingo` once its runs are finished; that starts the installed build";

/// Runs end-to-end diagnostics across CLIs, OAuth providers, daemon, SQLite store, and project
/// config. `daemon_is_older` says that the running daemon is not the installed build.
pub fn run_doctor(project_root: &Path, data_dir: &Path, daemon_is_older: bool) -> DoctorReport {
    let mut checks = vec![
        // 1. CLI binaries
        probe_cli_version("claude", &["--version"]),
        probe_cli_version("opencode", &["--version"]),
        probe_cli_version("agy", &["--version"]),
        probe_cli_version("codex", &["--version"]),
        probe_cli_version("git", &["--version"]),
        // 2. Subscription OAuth tokens
        probe_claude_oauth(),
        probe_antigravity_oauth(),
    ];

    // 3. Daemon & socket
    let sock = socket_path(data_dir);
    if daemon_is_older {
        checks.push(DoctorCheck {
            category: "daemon".to_owned(),
            name: "dingo-serve".to_owned(),
            status: DoctorStatus::Warn,
            detail: format!("{OLDER_DAEMON} ({})", sock.display()),
            hint: Some(REPLACE_OLDER_DAEMON.to_owned()),
        });
    } else if is_daemon_running(data_dir) {
        checks.push(DoctorCheck {
            category: "daemon".to_owned(),
            name: "dingo-serve".to_owned(),
            status: DoctorStatus::Ok,
            detail: format!("running at {}", sock.display()),
            hint: None,
        });
    } else {
        checks.push(DoctorCheck {
            category: "daemon".to_owned(),
            name: "dingo-serve".to_owned(),
            status: DoctorStatus::Warn,
            detail: format!("not running ({})", sock.display()),
            hint: Some("run `dingo` or `dingo serve` to start the background daemon".to_owned()),
        });
    }

    // 4. SQLite store
    let db_path = data_dir.join("state.db");
    match SqliteStore::open(&db_path).and_then(|s| s.list_runs(10_000).map(|r| r.len())) {
        Ok(count) => checks.push(DoctorCheck {
            category: "storage".to_owned(),
            name: "state.db".to_owned(),
            status: DoctorStatus::Ok,
            detail: format!("{} ({count} runs)", db_path.display()),
            hint: None,
        }),
        Err(err) => checks.push(DoctorCheck {
            category: "storage".to_owned(),
            name: "state.db".to_owned(),
            status: DoctorStatus::Fail,
            detail: format!("cannot open {}: {err}", db_path.display()),
            hint: Some("check filesystem permissions on Dingo data directory".to_owned()),
        }),
    }

    // 5. Project config & permissions
    let home = crate::config::user_home_dir();
    let user_settings = crate::config::check_user_settings(home.as_deref()).err();
    checks.push(DoctorCheck {
        category: "user".to_owned(),
        name: "user settings".to_owned(),
        status: match user_settings {
            None => DoctorStatus::Ok,
            Some(_) => DoctorStatus::Fail,
        },
        detail: user_settings.map_or_else(
            || "~/.dingo settings can be used".to_owned(),
            |err| err.to_string(),
        ),
        hint: None,
    });
    match ProjectConfig::load_from_dir(project_root) {
        Ok(Some(cfg)) => checks.push(DoctorCheck {
            category: "project".to_owned(),
            name: "config.toml".to_owned(),
            status: DoctorStatus::Ok,
            detail: format!(
                "backend={}, verify_commands={}, auto_compact={}%",
                cfg.defaults.worker,
                cfg.verify.commands.len(),
                cfg.defaults.auto_compact_threshold_pct
            ),
            hint: None,
        }),
        Ok(None) => checks.push(DoctorCheck {
            category: "project".to_owned(),
            name: "config.toml".to_owned(),
            status: DoctorStatus::Warn,
            detail: "not initialized (.dingo/config.toml missing)".to_owned(),
            hint: Some("run `dingo init` to create project configuration".to_owned()),
        }),
        Err(err) => checks.push(DoctorCheck {
            category: "project".to_owned(),
            name: "config.toml".to_owned(),
            status: DoctorStatus::Fail,
            detail: err.to_string(),
            hint: Some("fix TOML syntax in .dingo/config.toml".to_owned()),
        }),
    }

    let policy = load_permission_policy(project_root, data_dir);
    checks.push(DoctorCheck {
        category: "project".to_owned(),
        name: "permissions".to_owned(),
        status: DoctorStatus::Ok,
        detail: format!(
            "mode={}, deny_paths={}, disabled_tools={}",
            policy.mode,
            policy.deny_paths.len(),
            policy.disabled_tools.len()
        ),
        hint: None,
    });

    if let Some(git_check) = probe_git_worktree(project_root) {
        checks.push(git_check);
    }

    checks.extend(
        skipped_in(project_root, home.as_deref(), data_dir)
            .iter()
            .map(|skipped| probe_skipped(skipped, project_root, data_dir)),
    );

    // 6. MCP servers
    let mcp_servers = discover_mcp_servers(project_root);
    let names: Vec<String> = mcp_servers.keys().cloned().collect();
    checks.push(DoctorCheck {
        category: "mcp".to_owned(),
        name: "servers".to_owned(),
        status: DoctorStatus::Ok,
        detail: if names.is_empty() {
            "none configured".to_owned()
        } else {
            format!("{} configured ({})", names.len(), names.join(", "))
        },
        hint: None,
    });

    // 7. Declared adapter capabilities
    checks.push(probe_adapter_capabilities());

    let ok = checks.iter().all(|c| c.status != DoctorStatus::Fail);
    DoctorReport { ok, checks }
}

/// Formats a [`DoctorReport`] for human-readable terminal display.
pub fn format_doctor_report(report: &DoctorReport) -> String {
    let mut out = String::new();
    for c in &report.checks {
        out.push_str(&format!(
            "[{:<4}] {:<8} {:<14} {}\n",
            c.status.badge(),
            c.category,
            c.name,
            c.detail
        ));
        if let Some(ref hint) = c.hint {
            out.push_str(&format!("       hint: {hint}\n"));
        }
    }
    let warnings = report
        .checks
        .iter()
        .filter(|c| c.status == DoctorStatus::Warn)
        .count();
    out.push_str(&match (report.ok, warnings) {
        (false, _) => "Doctor summary: FAILED (see FAIL entries above)".to_owned(),
        (true, 0) => "Doctor summary: OK (no failing checks)".to_owned(),
        (true, n) => format!("Doctor summary: OK, with {n} to look at (see WARN entries above)"),
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use uuid::Uuid;

    #[test]
    fn shim_blocks_are_not_reported_as_broken_installs() {
        let blocked = crate::cli_shims::BLOCKED_EXIT_CODE;
        assert!(is_shim_block(true, true, Some(blocked)));
        assert!(!is_shim_block(false, true, Some(blocked)), "outside a run");
        assert!(
            !is_shim_block(true, false, Some(blocked)),
            "not a shimmed CLI"
        );
        assert!(!is_shim_block(true, true, Some(1)), "a different failure");
        assert!(!is_shim_block(true, true, None), "killed by a signal");
    }

    #[test]
    fn doctor_warns_when_the_main_checkout_is_dirty() {
        let dir = std::env::temp_dir().join(format!("dingo-doc-git-{}", Uuid::new_v4()));
        let data_dir = std::env::temp_dir().join(format!("dingo-doc-git-data-{}", Uuid::new_v4()));
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&dir).unwrap();
        let run = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(args)
                .status()
                .expect("spawn git");
            assert!(status.success(), "git {args:?} failed");
        };
        run(&["init", "-b", "main"]);
        fs::write(dir.join("tracked.txt"), "one\n").unwrap();
        run(&["add", "."]);
        run(&[
            "-c",
            "user.name=doctor",
            "-c",
            "user.email=doctor@local",
            "commit",
            "-m",
            "init",
        ]);

        let clean = run_doctor(&dir, &data_dir, false)
            .checks
            .into_iter()
            .find(|c| c.name == "git-worktree")
            .expect("git-worktree check");
        assert_eq!(clean.status, DoctorStatus::Ok, "{clean:?}");

        fs::write(dir.join("tracked.txt"), "two\n").unwrap();
        let dirty = run_doctor(&dir, &data_dir, false)
            .checks
            .into_iter()
            .find(|c| c.name == "git-worktree")
            .expect("git-worktree check");
        assert_eq!(dirty.status, DoctorStatus::Warn, "{dirty:?}");
        assert!(dirty.detail.contains("1 uncommitted"), "{dirty:?}");
        assert!(dirty.hint.is_some());

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn doctor_reports_adapter_capabilities() {
        let dir = std::env::temp_dir().join(format!("dingo-doc-caps-{}", Uuid::new_v4()));
        let data_dir = dir.join("data");
        fs::create_dir_all(&data_dir).unwrap();
        let report = run_doctor(&dir, &data_dir, false);
        let check = report
            .checks
            .iter()
            .find(|c| c.name == "adapter-matrix")
            .expect("adapter-matrix check");
        assert_eq!(check.category, "capabilities");
        assert_eq!(check.status, DoctorStatus::Ok, "{check:?}");
        assert!(
            check.detail.contains("adapters declared"),
            "detail lacks adapter count: {}",
            check.detail
        );
        for needle in ["claude", "codex", "agy", "+resume", "+tools"] {
            assert!(
                check.detail.contains(needle),
                "detail missing {needle:?}: {}",
                check.detail
            );
        }
        let formatted = format_doctor_report(&report);
        assert!(formatted.contains("capabilities"));
        assert!(formatted.contains("adapter-matrix"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn doctor_report_checks_storage_and_project_config() {
        let dir = std::env::temp_dir().join(format!("dingo-doc-{}", Uuid::new_v4()));
        let data_dir = dir.join("data");
        fs::create_dir_all(&data_dir).unwrap();
        let report = run_doctor(&dir, &data_dir, false);
        assert!(report.ok, "fresh temp dir should have no FAIL checks");
        assert!(report.checks.iter().any(|c| c.name == "state.db"));
        assert!(report.checks.iter().any(|c| c.name == "config.toml"));
        assert!(report.checks.iter().any(|c| c.name == "permissions"));
        let formatted = format_doctor_report(&report);
        assert!(formatted.contains("Doctor summary: OK"));
        let _ = fs::remove_dir_all(&dir);
    }
}
