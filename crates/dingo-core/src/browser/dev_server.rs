//! The project's own dev server, started for one agent turn.
//!
//! The user approves the command, but an agent may change what `npm run dev` does later. So it
//! always runs in Dingo's sandbox, even when the user left the sandbox off for the shell.

use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crate::build_dirs::BuildDirs;
use crate::process::ChildProcessGroupGuard;
use crate::sandbox::{self, SandboxMode};
use crate::tools::ToolRunContext;

/// Long enough to install the packages first.
const START_TIMEOUT: Duration = Duration::from_secs(300);
const STOP_GRACE: Duration = Duration::from_secs(1);

/// Whether this machine can hold the server back. Without that an approval is not remembered.
pub(super) fn can_sandbox() -> bool {
    sandbox::ensure_sandbox_supported(SandboxMode::WorkspaceWrite).is_ok()
}

/// Starts `command` and waits until it listens on `port`. `spawned` gets the process number at
/// once, so that a cleanup from outside finds the server while it still starts.
pub(super) fn start(
    ctx: &ToolRunContext,
    working_dir: &Path,
    command: &str,
    port: u16,
    log: &Path,
    spawned: impl FnOnce(u32) -> Result<(), String>,
) -> Result<ChildProcessGroupGuard, String> {
    let mut config = sandbox::global_sandbox();
    if config.mode == SandboxMode::Off && can_sandbox() {
        let home = crate::config::user_home_dir().unwrap_or_default();
        config.mode = SandboxMode::WorkspaceWrite;
        config.extra_writable =
            sandbox::extra_writable_paths(&home, &ctx.data_dir, &[], config.mode);
    }
    let build_dirs = BuildDirs::of(&ctx.project_root, working_dir);
    build_dirs.allow_in(&mut config.extra_writable);
    let (shell, args) = crate::process::shell_program_and_args(command);
    let (shell, args) = sandbox::wrap_shell_command(
        config.mode,
        config.network,
        working_dir,
        &config.extra_writable,
        &shell,
        &args,
    )?;
    let mut cmd = crate::process::command_from_shell_parts(&shell, &args);
    let env = crate::security::safe_bash_env();
    let path = env
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("PATH"))
        .map(|(_, value)| value.into());
    cmd.env_clear()
        .envs(env)
        .env("PORT", port.to_string())
        .env("BROWSER", "none")
        .current_dir(working_dir);
    build_dirs.set_on(&mut cmd);
    let path: Option<std::ffi::OsString> = path;
    crate::cli_shims::apply_run_child_env(&mut cmd, &ctx.run_id, &ctx.data_dir, path.as_deref())
        .map_err(|e| e.to_string())?;
    crate::process::configure_process_group(&mut cmd);
    sandbox::apply_process_sandbox(&mut cmd, config.mode, working_dir, &config.extra_writable);
    let out = std::fs::File::create(log).map_err(|e| e.to_string())?;
    let errors = out.try_clone().map_err(|e| e.to_string())?;
    let child = cmd
        .stdin(std::process::Stdio::null())
        .stdout(out)
        .stderr(errors)
        .spawn()
        .map_err(|e| format!("cannot start the dev server: {e}"))?;
    let mut server = ChildProcessGroupGuard::try_new(child)
        .map_err(|e| e.to_string())?
        .with_grace(STOP_GRACE);
    spawned(server.id().unwrap_or_default())?;

    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        if super::site::connect(port).is_some() {
            return Ok(server);
        }
        let failure = if let Some(status) = server.try_wait().map_err(|e| e.to_string())? {
            format!("The dev server ended before it listened on port {port} ({status}).")
        } else if ctx
            .cancel_flag
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
        {
            "run cancelled by user".to_owned()
        } else if Instant::now() > deadline {
            format!("The dev server did not listen on port {port} within five minutes.")
        } else {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        let log = tail(log);
        let hint = sandbox::denial_hint(config.mode, &log).unwrap_or_default();
        return Err(format!("{failure}\nIts output:\n{log}\n{hint}")
            .trim_end()
            .to_owned());
    }
}

/// The end of the server's output.
pub(super) fn tail(log: &Path) -> String {
    const LINES: usize = 60;
    const CHARS: usize = 6000;
    let raw = std::fs::read(log).unwrap_or_default();
    let text = String::from_utf8_lossy(&raw);
    let lines: Vec<&str> = text.lines().collect();
    let text = lines[lines.len().saturating_sub(LINES)..].join("\n");
    let skip = text.chars().count().saturating_sub(CHARS);
    text.chars().skip(skip).collect()
}
