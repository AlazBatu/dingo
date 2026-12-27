//! Starts one command the way a session does, with folders closed. `probe_private_folders.py`
//! tries the ways around the sandbox with it. Not a part of Dingo.
//!
//!     confine <mode> <folder to work in> <kind> <what> <input> [closed folder]...
//!
//! `kind` is `shell` (`what` is `-`), `cli` (`what` names it), `verify` (`-`), `git` (`-`, the input
//! is a list) or `tool` (`what` names it).

use std::path::{Path, PathBuf};
use std::process::Command;

use dingo_core::sandbox::{self, PrivateFolders, SandboxMode, SandboxNetwork};

fn main() {
    match run(std::env::args().skip(1).collect()) {
        Ok(text) => println!("{text}"),
        Err(text) => {
            eprintln!("{text}");
            std::process::exit(1);
        }
    }
}

fn run(args: Vec<String>) -> Result<String, String> {
    let [mode, work, kind, what, input, closed @ ..] = args.as_slice() else {
        return Err("see the top of examples/confine.rs".into());
    };
    let mode = match mode.as_str() {
        "off" => SandboxMode::Off,
        "workspace_write" => SandboxMode::WorkspaceWrite,
        "read_only" => SandboxMode::ReadOnly,
        other => return Err(format!("no mode {other}")),
    };
    let work = Path::new(work);
    let closed: Vec<PathBuf> = closed.iter().map(PathBuf::from).collect();
    let _closed = sandbox::enter_private_folders(PrivateFolders::close(&closed)?);
    let _mode = sandbox::enter_sandbox(mode, Vec::new(), SandboxNetwork::Allow);
    let output = |mut cmd: Command| {
        let out = cmd.current_dir(work).output().map_err(|e| e.to_string())?;
        let text = [out.stdout, out.stderr].concat();
        Ok(String::from_utf8_lossy(&text).into_owned())
    };
    match kind.as_str() {
        "shell" => {
            let args = ["-c".to_owned(), input.clone()];
            let network = SandboxNetwork::Allow;
            let (program, args) =
                sandbox::wrap_shell_command(mode, network, work, &[], "sh", &args)?;
            let mut cmd = Command::new(program);
            cmd.args(args);
            output(cmd)
        }
        "cli" => {
            let mut cmd = Command::new("sh");
            cmd.arg("-c").arg(input).current_dir(work);
            output(sandbox::sandbox_external_cli_command(cmd, what, work)?)
        }
        "verify" => {
            let commands = [input.clone()];
            let results = dingo_core::workspace::run_verification_commands(work, &commands)
                .map_err(|e| e.to_string())?;
            Ok(format!("{}{}", results[0].stdout, results[0].stderr))
        }
        "git" => {
            let args: Vec<&str> = serde_json::from_str(input).map_err(|e| e.to_string())?;
            output(dingo_core::git::command(work, &args).map_err(|e| e.to_string())?)
        }
        "tool" => {
            let input = serde_json::from_str(input).map_err(|e| e.to_string())?;
            Ok(dingo_core::tools::execute_tool(work, what, &input).output)
        }
        other => Err(format!("no kind {other}")),
    }
}
