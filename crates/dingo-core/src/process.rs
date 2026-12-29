//! Shared subprocess management: process groups, wall/idle timeouts,
//! cancellation, bounded head+tail output capture, and PID liveness checks.

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::clock::awake_ms;

#[cfg(any(test, windows))]
mod cmd_shim;

/// Default grace period between SIGTERM and SIGKILL when terminating a process group.
pub const DEFAULT_KILL_GRACE: Duration = Duration::from_millis(500);

/// Default maximum time to wait when joining output reader threads after process exit/kill.
pub const DEFAULT_READER_JOIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Result of running a captured command with wall-clock/idle timeout and cancellation support.
#[derive(Debug, Clone)]
pub struct CommandOutput {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub idle_timed_out: bool,
    pub cancelled: bool,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub duration: Duration,
}

/// The signal that ended a process, if one did.
#[cfg(unix)]
pub(crate) fn signal_of(status: ExitStatus) -> Option<i32> {
    std::os::unix::process::ExitStatusExt::signal(&status)
}

#[cfg(not(unix))]
pub(crate) fn signal_of(_status: ExitStatus) -> Option<i32> {
    None
}

impl CommandOutput {
    pub fn success(&self) -> bool {
        !self.timed_out && !self.idle_timed_out && !self.cancelled && self.exit_code == Some(0)
    }
}

/// Options controlling `run_command_capture`.
#[derive(Debug, Clone)]
pub struct RunCommandOptions {
    pub wall_timeout: Option<Duration>,
    pub idle_timeout: Option<Duration>,
    pub max_output_bytes: usize,
    pub kill_grace: Duration,
    pub reader_join_timeout: Duration,
}

impl Default for RunCommandOptions {
    fn default() -> Self {
        Self {
            wall_timeout: Some(Duration::from_secs(120)),
            idle_timeout: None,
            max_output_bytes: 64 * 1024,
            kill_grace: DEFAULT_KILL_GRACE,
            reader_join_timeout: DEFAULT_READER_JOIN_TIMEOUT,
        }
    }
}

/// Configures a `Command` so that it starts in its own process group/tree.
///
/// On Unix the child runs in a new process group (`setpgid(0, 0)`); on Windows it gets
/// `CREATE_NEW_PROCESS_GROUP` and is attached to a Job Object after spawn
/// ([`ChildProcessGroupGuard::try_new`]). This guarantees that grandchildren spawned by
/// shells/CLIs can be terminated together.
pub fn configure_process_group(cmd: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `setpgid(0, 0)` is async-signal-safe and sets the child's PGID to its own PID.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP);
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = cmd;
    }
}

/// Lets this process have more files open than macOS gives it, 256 at first. What it starts gets the
/// same limit, as from a terminal where somebody has raised it. The hard limit stays as it is.
pub(crate) fn make_room_for_files() {
    #[cfg(unix)]
    {
        // macOS refuses more than 10240 where the hard limit is "unlimited".
        const WANTED: libc::rlim_t = 8192;
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: both calls only read or write `limit`, which outlives them.
        let done = unsafe {
            if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) != 0 {
                return;
            }
            let wanted = WANTED.min(limit.rlim_max);
            if limit.rlim_cur >= wanted {
                return;
            }
            limit.rlim_cur = wanted;
            libc::setrlimit(libc::RLIMIT_NOFILE, &limit)
        };
        if done != 0 {
            let err = io::Error::last_os_error();
            eprintln!("dingo: the limit of open files stays as it is: {err}");
        }
    }
}

/// When the process started, in the words of `ps`. Empty when there is none, or only a zombie:
/// one that has ended and that its parent has not asked about. With the number it names one
/// process, since numbers are used again.
pub(crate) fn started_at(pid: u32) -> String {
    let ps = Command::new("ps")
        .env("LC_ALL", "C")
        .args(["-o", "stat=,lstart=", "-p", &pid.to_string()])
        .output();
    let line = ps
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        .unwrap_or_default();
    match line.split_once(char::is_whitespace) {
        Some((state, started)) if !state.starts_with('Z') => started.trim().to_owned(),
        _ => String::new(),
    }
}

/// Like [`is_process_alive`], but not for a zombie.
pub(crate) fn is_process_working(pid: u32) -> bool {
    is_process_alive(pid) && (cfg!(not(unix)) || !started_at(pid).is_empty())
}

/// Sends a graceful termination request to the process tree, waits up to `grace`, then
/// escalates to a hard kill. On Windows the tree is killed through the Job Object when one
/// was registered for `pid`, falling back to `TerminateProcess` for the single pid.
pub fn terminate_process_group(pid: u32, grace: Duration) {
    #[cfg(unix)]
    {
        let pgid = -(pid as libc::pid_t);
        let raw_pid = pid as libc::pid_t;
        // SAFETY: sending signals to a known process group and pid.
        unsafe {
            libc::kill(pgid, libc::SIGTERM);
            libc::kill(raw_pid, libc::SIGTERM);
        }
        let deadline = Instant::now() + grace;
        while Instant::now() < deadline {
            if !is_process_group_alive(pid) {
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
        // SAFETY: escalating to SIGKILL on the process group and pid after grace elapsed.
        unsafe {
            libc::kill(pgid, libc::SIGKILL);
            libc::kill(raw_pid, libc::SIGKILL);
        }
    }
    #[cfg(windows)]
    {
        windows_job::terminate_tree(pid, grace);
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (pid, grace);
    }
}

/// Ends one process at once. Nothing on Windows, where a job ends everything below the CLI.
pub(crate) fn kill_process(pid: u32) {
    #[cfg(unix)]
    if let Some(pid) = i32::try_from(pid).ok().filter(|pid| *pid > 1) {
        // SAFETY: `kill` takes any number and touches no memory of this process.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    let _ = pid;
}

/// Kills the entire process group/tree immediately.
pub fn kill_process_group_immediate(pid: u32) {
    #[cfg(unix)]
    {
        let pgid = -(pid as libc::pid_t);
        let raw_pid = pid as libc::pid_t;
        // SAFETY: sending SIGKILL to process group and pid.
        unsafe {
            libc::kill(pgid, libc::SIGKILL);
            libc::kill(raw_pid, libc::SIGKILL);
        }
    }
    #[cfg(windows)]
    {
        windows_job::kill_tree_immediate(pid);
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
    }
}

/// Checks whether a specific PID is still alive (exists and is not a reaped process).
pub fn is_process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        // SAFETY: `kill(pid, 0)` performs existence/permission check without sending a signal.
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc == 0 {
            return true;
        }
        matches!(
            io::Error::last_os_error().raw_os_error(),
            Some(code) if code == libc::EPERM
        )
    }
    #[cfg(windows)]
    {
        windows_job::is_process_alive(pid)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        true
    }
}

/// Acquires an exclusive, blocking cross-process lock on an open file.
///
/// Uses `flock(LOCK_EX)` on Unix and `LockFileEx` on Windows. Other platforms return an
/// explicit "unsupported" error instead of silently running without mutual exclusion.
pub fn lock_file_exclusive(file: &std::fs::File) -> io::Result<()> {
    lock_file(file, Lock::Exclusive, true).map(drop)
}

/// The same for a lock that several can hold at once, but not beside an exclusive one.
pub(crate) fn lock_file_shared(file: &std::fs::File) -> io::Result<()> {
    lock_file(file, Lock::Shared, true).map(drop)
}

/// [`lock_file_exclusive`] without waiting: `false` when someone else holds the lock.
pub fn try_lock_file_exclusive(file: &std::fs::File) -> io::Result<bool> {
    lock_file(file, Lock::Exclusive, false)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lock {
    Exclusive,
    Shared,
}

fn lock_file(file: &std::fs::File, lock: Lock, wait: bool) -> io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let kind = match lock {
            Lock::Exclusive => libc::LOCK_EX,
            Lock::Shared => libc::LOCK_SH,
        };
        let flags = kind | if wait { 0 } else { libc::LOCK_NB };
        // SAFETY: `file` owns a valid fd for the duration of the call.
        if unsafe { libc::flock(file.as_raw_fd(), flags) } == 0 {
            return Ok(true);
        }
        match io::Error::last_os_error() {
            err if err.kind() == io::ErrorKind::WouldBlock => Ok(false),
            err => Err(err),
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::ERROR_LOCK_VIOLATION;
        use windows_sys::Win32::Storage::FileSystem::{
            LockFileEx, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
        };
        use windows_sys::Win32::System::IO::OVERLAPPED;
        let kind = match lock {
            Lock::Exclusive => LOCKFILE_EXCLUSIVE_LOCK,
            Lock::Shared => 0,
        };
        let flags = kind | if wait { 0 } else { LOCKFILE_FAIL_IMMEDIATELY };
        // SAFETY: OVERLAPPED is a plain C struct and zero is a valid value.
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        // SAFETY: valid file handle and initialized OVERLAPPED.
        let ok = unsafe {
            LockFileEx(
                file.as_raw_handle() as _,
                flags,
                0,
                u32::MAX,
                u32::MAX,
                &mut overlapped,
            )
        };
        if ok != 0 {
            return Ok(true);
        }
        match io::Error::last_os_error() {
            err if err.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) => Ok(false),
            err => Err(err),
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (file, lock, wait);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "cross-process file locking is not supported on this platform",
        ))
    }
}

/// Releases a lock acquired with [`lock_file_exclusive`].
pub fn unlock_file(file: &std::fs::File) {
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        // SAFETY: `file` owns a valid fd for the duration of the call.
        unsafe {
            libc::flock(file.as_raw_fd(), libc::LOCK_UN);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::UnlockFileEx;
        use windows_sys::Win32::System::IO::OVERLAPPED;
        // SAFETY: OVERLAPPED is a plain C struct and zero is a valid value.
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        // SAFETY: valid file handle; same byte range (0..=u64::MAX) as the lock call.
        unsafe {
            UnlockFileEx(
                file.as_raw_handle() as _,
                0,
                u32::MAX,
                u32::MAX,
                &mut overlapped,
            );
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
    }
}

#[cfg(unix)]
fn is_process_group_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let pgid = -(pid as libc::pid_t);
    // SAFETY: `kill(-pid, 0)` checks whether any process remains in the group.
    let rc = unsafe { libc::kill(pgid, 0) };
    if rc == 0 {
        return true;
    }
    matches!(io::Error::last_os_error().raw_os_error(), Some(code) if code == libc::EPERM)
}

/// Returns the shell invocation `(program, args)` that runs `command` with the platform shell.
///
/// Unix uses `sh -c <command>`; Windows uses `cmd.exe /D /C <command>` (with `ComSpec` or
/// `%SystemRoot%\System32\cmd.exe` resolved explicitly).
pub fn shell_program_and_args(command: &str) -> (String, Vec<String>) {
    #[cfg(windows)]
    {
        (
            windows_shell_exe(),
            vec!["/D".to_owned(), "/C".to_owned(), command.to_owned()],
        )
    }
    #[cfg(not(windows))]
    {
        ("sh".to_owned(), vec!["-c".to_owned(), command.to_owned()])
    }
}

/// Builds a `Command` from a shell program/argument pair returned by [`shell_program_and_args`].
///
/// On Windows, `cmd.exe /C` must receive its payload through `CommandExt::raw_arg`: the
/// standard CRT argument quoting escapes embedded `"` as `\"`, which `cmd.exe` does not
/// understand and which corrupts every command string containing quotes. The payload is
/// wrapped in one extra outer quote pair as required by `cmd /C`.
pub fn command_from_shell_parts(program: &str, args: &[String]) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let is_cmd_payload = args.len() == 3
            && args[0].eq_ignore_ascii_case("/D")
            && args[1].eq_ignore_ascii_case("/C")
            && Path::new(program)
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.eq_ignore_ascii_case("cmd.exe") || name.eq_ignore_ascii_case("cmd")
                });
        if is_cmd_payload {
            let mut cmd = Command::new(program);
            cmd.arg("/D").arg("/C").raw_arg(format!("\"{}\"", args[2]));
            return cmd;
        }
    }
    let mut cmd = Command::new(program);
    cmd.args(args);
    cmd
}

/// Builds a `Command` that runs `command` with the platform shell.
pub fn shell_command(command: &str) -> Command {
    let (program, args) = shell_program_and_args(command);
    command_from_shell_parts(&program, &args)
}

/// Quotes a value for interpolation into a shell command string.
///
/// Unix single-quotes the value; Windows references the `DINGO_EDITED_FILE` environment
/// variable so paths with spaces, `%`, or `&` are not reparsed by `cmd.exe`.
pub fn shell_quote_file_ref(set_value: &str) -> String {
    #[cfg(windows)]
    {
        let _ = set_value;
        "\"%DINGO_EDITED_FILE%\"".to_owned()
    }
    #[cfg(not(windows))]
    {
        format!("'{}'", set_value.replace('\'', "'\\''"))
    }
}

#[cfg(windows)]
fn windows_shell_exe() -> String {
    let comspec = std::env::var("COMSPEC")
        .ok()
        .map(|s| s.trim().trim_matches('"').to_owned())
        .filter(|s| !s.is_empty());
    if let Some(comspec) = comspec {
        return comspec;
    }
    if let Ok(root) = std::env::var("SystemRoot") {
        let candidate = Path::new(&root).join("System32").join("cmd.exe");
        if candidate.is_file() {
            return candidate.to_string_lossy().into_owned();
        }
    }
    "cmd.exe".to_owned()
}

/// Returns executable filename candidates for `name` on Windows in explicit preference
/// order: native `.exe` and `.com` before script wrappers `.cmd` and `.bat`.
pub fn windows_name_candidates(name: &str) -> Vec<String> {
    if Path::new(name).extension().is_some() {
        return vec![name.to_owned()];
    }
    ["exe", "com", "cmd", "bat"]
        .iter()
        .map(|ext| format!("{name}.{ext}"))
        .collect()
}

#[cfg(windows)]
fn has_path_separator(program: &str) -> bool {
    program.contains('/') || program.contains('\\')
}

#[cfg(windows)]
fn is_windows_batch_file(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"))
}

/// Resolves `program` to an explicit executable path using Windows `PATHEXT`-style lookup
/// (`.exe` before `.cmd`). On non-Windows this returns the input unchanged.
pub fn resolve_program_path(program: &str) -> PathBuf {
    #[cfg(windows)]
    {
        let given = Path::new(program);
        if given.extension().is_some() && (given.is_absolute() || has_path_separator(program)) {
            return given.to_path_buf();
        }
        let names = windows_name_candidates(program);
        if has_path_separator(program) {
            for name in &names {
                let candidate = if let Some(parent) = given.parent() {
                    parent.join(name)
                } else {
                    PathBuf::from(name)
                };
                if candidate.is_file() {
                    return candidate;
                }
            }
            return given.to_path_buf();
        }
        if let Some(path) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path) {
                if dir.as_os_str().is_empty() {
                    continue;
                }
                for name in &names {
                    let candidate = dir.join(name);
                    if candidate.is_file() {
                        return candidate;
                    }
                }
            }
        }
        given.to_path_buf()
    }
    #[cfg(not(windows))]
    {
        PathBuf::from(program)
    }
}

/// Escapes cmd.exe metacharacters with `^` (matches the cross-spawn algorithm).
pub fn escape_windows_cmd_meta(input: &str) -> String {
    const META: &[char] = &[
        '(', ')', ']', '[', '%', '!', '^', '"', '`', '<', '>', '&', '|', ';', ',', ' ', '*', '?',
    ];
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if META.contains(&ch) {
            out.push('^');
        }
        out.push(ch);
    }
    out
}

/// Quotes a single opaque argument for a `cmd.exe /C` command line invoking a `.cmd`/`.bat`.
///
/// Follows the CRT quoting rules first, then escapes cmd metacharacters. Control characters
/// that can break out of the command string (`\r`, `\n`, NUL) are rejected instead of being
/// silently dropped, so callers fail closed rather than run a mutated command line.
pub fn quote_windows_cmd_arg(arg: &str) -> io::Result<String> {
    if arg.chars().any(|ch| ch == '\0' || ch == '\r' || ch == '\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "argument contains a control character that cannot be passed safely through cmd.exe",
        ));
    }
    let mut quoted = String::with_capacity(arg.len() + 2);
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                quoted.push('\\');
            }
            backslashes = 0;
            quoted.push('"');
        } else {
            for _ in 0..backslashes {
                quoted.push('\\');
            }
            backslashes = 0;
            quoted.push(ch);
        }
    }
    for _ in 0..(backslashes * 2) {
        quoted.push('\\');
    }
    let wrapped = format!("\"{quoted}\"");
    Ok(escape_windows_cmd_meta(&wrapped))
}

/// True for npm `cmd-shim` wrappers under `node_modules/.bin`, which need a second meta
/// escape because the shim re-expands `%*` when proxying to Node.
#[cfg(any(test, windows))]
fn is_node_modules_cmd_shim(program: &str) -> bool {
    let normalized = program.replace('/', "\\").to_ascii_lowercase();
    normalized.contains("node_modules\\.bin\\")
}

#[cfg(any(test, windows))]
fn windows_batch_arg(arg: &str, double_escape: bool) -> io::Result<String> {
    let quoted = quote_windows_cmd_arg(arg)?;
    if double_escape {
        Ok(escape_windows_cmd_meta(&quoted))
    } else {
        Ok(quoted)
    }
}

/// The command line that makes `cmd.exe` run the script `program` with `args`. `cmd.exe` cannot
/// take every argument, so the error says what the user can do about it.
#[cfg(any(test, windows))]
fn windows_batch_command_line(program: &str, args: &[&str]) -> io::Result<String> {
    /// `cmd.exe` holds 8,191 characters, its own path and options included.
    const MAX_LINE: usize = 7_800;
    let refuse = |why: &str| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{program} is a script that Dingo cannot start without cmd.exe, and {why}. Install the program again with its own installer or with npm, then restart Dingo."
            ),
        )
    };
    let double_escape = is_node_modules_cmd_shim(program);
    let mut line = escape_windows_cmd_meta(program);
    for arg in args {
        let arg = windows_batch_arg(arg, double_escape)
            .map_err(|_| refuse("cmd.exe takes no line breaks in an argument"))?;
        line.push(' ');
        line.push_str(&arg);
    }
    if line.encode_utf16().count() > MAX_LINE {
        return Err(refuse("cmd.exe takes no more than 8191 characters"));
    }
    Ok(line)
}

/// Says in plain words that a command line was too long. Windows only calls it a file name.
#[cfg(any(test, windows))]
fn explain_windows_spawn_error(err: io::Error, program: &str) -> io::Error {
    const ERROR_FILENAME_EXCED_RANGE: i32 = 206;
    if err.raw_os_error() != Some(ERROR_FILENAME_EXCED_RANGE) {
        return err;
    }
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "the command line for {program} is longer than the 32767 characters Windows allows"
        ),
    )
}

/// Spawns a command with explicit stdio configuration, resolving `.exe` vs `.cmd` on
/// Windows. A `.cmd` wrapper of a package manager is skipped for the program it starts; any other
/// `.cmd`/`.bat` runs through `cmd.exe /D /V:OFF /S /C` with every argument safely quoted.
/// Native executables and all Unix commands spawn directly.
pub fn spawn_command(
    mut cmd: Command,
    stdin: Stdio,
    stdout: Stdio,
    stderr: Stdio,
) -> io::Result<Child> {
    crate::sandbox::global_sandbox()
        .private
        .check_command(&cmd)?;
    crate::private_run::check_program(&cmd)?;
    #[cfg(windows)]
    if let Some(wrapped) = windows_prepare_batch_command(&cmd)? {
        cmd = wrapped;
    }
    cmd.stdin(stdin).stdout(stdout).stderr(stderr);
    let spawned = cmd.spawn();
    #[cfg(windows)]
    let spawned = spawned
        .map_err(|err| explain_windows_spawn_error(err, &cmd.get_program().to_string_lossy()));
    spawned
}

/// Runs a command to completion with null stdin and captured stdout/stderr, like
/// [`Command::output`], but handles `.cmd`/`.bat` wrappers on Windows.
pub fn command_output(cmd: Command) -> io::Result<Output> {
    let child = spawn_command(cmd, Stdio::null(), Stdio::piped(), Stdio::piped())?;
    child.wait_with_output()
}

#[cfg(windows)]
fn windows_prepare_batch_command(cmd: &Command) -> io::Result<Option<Command>> {
    use std::os::windows::process::CommandExt;

    let raw_program = cmd
        .get_program()
        .to_str()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "batch program path is not valid Unicode",
            )
        })?
        .to_owned();
    let resolved = resolve_program_path(&raw_program);
    if !is_windows_batch_file(&resolved) {
        return Ok(None);
    }
    let program = resolved.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "batch program path is not valid Unicode",
        )
    })?;
    if program
        .chars()
        .any(|ch| ch == '\0' || ch == '\r' || ch == '\n')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "batch program path contains a control character",
        ));
    }
    let mut node_path = None;
    let mut wrapped = if let Some(target) = cmd_shim::shim_target(program, &WindowsFiles)? {
        let mut direct = Command::new(target.program);
        direct.args(target.args).args(cmd.get_args());
        if let Some(mut folders) = target.node_path {
            let set = cmd.get_envs().find(|(key, _)| *key == "NODE_PATH");
            let current = match set {
                Some((_, value)) => value.map(ToOwned::to_owned),
                None => std::env::var_os("NODE_PATH"),
            };
            if let Some(current) = current.filter(|value| !value.is_empty()) {
                folders = format!("{folders};{}", current.to_string_lossy());
            }
            node_path = Some(folders);
        }
        direct
    } else {
        let args = cmd
            .get_args()
            .map(|arg| {
                arg.to_str().ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "argument is not valid Unicode for cmd.exe batch invocation",
                    )
                })
            })
            .collect::<io::Result<Vec<_>>>()?;
        let command_line = windows_batch_command_line(program, &args)?;
        let mut shell = Command::new(windows_shell_exe());
        shell
            .args(["/D", "/V:OFF", "/S", "/C"])
            .raw_arg(format!("\"{command_line}\""));
        shell
    };
    if let Some(dir) = cmd.get_current_dir() {
        wrapped.current_dir(dir);
    }
    for (key, value) in cmd.get_envs() {
        match value {
            Some(val) => {
                wrapped.env(key, val);
            }
            None => {
                wrapped.env_remove(key);
            }
        }
    }
    if let Some(folders) = node_path {
        wrapped.env("NODE_PATH", folders);
    }
    wrapped.creation_flags(windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP);
    Ok(Some(wrapped))
}

#[cfg(windows)]
struct WindowsFiles;

#[cfg(windows)]
impl cmd_shim::Files for WindowsFiles {
    fn read(&self, path: &str) -> Option<String> {
        // Wrappers are short. Do not load a large script only to find that it is none.
        const MAX_BYTES: u64 = 64 * 1024;
        let is_short = std::fs::metadata(path).is_ok_and(|meta| meta.len() <= MAX_BYTES);
        is_short.then(|| std::fs::read_to_string(path).ok())?
    }

    fn is_file(&self, path: &str) -> bool {
        Path::new(path).is_file()
    }

    fn find_on_path(&self, name: &str) -> Option<String> {
        let found = resolve_program_path(name);
        found.is_file().then(|| found.to_str().map(str::to_owned))?
    }
}

/// Guard that ensures a spawned `Child` process group/tree is terminated and reaped on drop
/// if not explicitly waited to completion.
pub struct ChildProcessGroupGuard {
    child: Option<Child>,
    grace: Duration,
    #[cfg(windows)]
    job: Option<Arc<windows_job::WindowsJob>>,
    #[cfg(windows)]
    pid: Option<u32>,
}

impl ChildProcessGroupGuard {
    /// Attaches the spawned child to a fresh process group/tree. On Windows this creates a
    /// Job Object with `KILL_ON_JOB_CLOSE` and assigns the child; if the Job Object cannot be
    /// created or assigned the child is terminated and an error is returned (fail closed).
    pub fn try_new(child: Child) -> io::Result<Self> {
        #[cfg(windows)]
        {
            let pid = child.id();
            match windows_job::WindowsJob::attach(pid) {
                Ok(job) => {
                    let job = Arc::new(job);
                    windows_job::register(pid, Arc::clone(&job));
                    Ok(Self {
                        child: Some(child),
                        grace: DEFAULT_KILL_GRACE,
                        job: Some(job),
                        pid: Some(pid),
                    })
                }
                Err(err) => {
                    let mut child = child;
                    let _ = child.kill();
                    let _ = child.wait();
                    Err(err)
                }
            }
        }
        #[cfg(not(windows))]
        {
            let _ = &child;
            Ok(Self {
                child: Some(child),
                grace: DEFAULT_KILL_GRACE,
            })
        }
    }

    pub fn with_grace(mut self, grace: Duration) -> Self {
        self.grace = grace;
        self
    }

    pub fn id(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    pub fn child_mut(&mut self) -> Option<&mut Child> {
        self.child.as_mut()
    }

    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        if let Some(mut child) = self.child.take() {
            child.wait()
        } else {
            Err(io::Error::other("child already consumed"))
        }
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if let Some(child) = self.child.as_mut() {
            let status = child.try_wait()?;
            if status.is_some() {
                self.child = None;
            }
            Ok(status)
        } else {
            Ok(None)
        }
    }

    pub fn terminate_and_wait(&mut self) -> Option<ExitStatus> {
        if let Some(mut child) = self.child.take() {
            let pid = child.id();
            terminate_process_group(pid, self.grace);
            let _ = child.kill();
            child.wait().ok()
        } else {
            None
        }
    }
}

impl Drop for ChildProcessGroupGuard {
    fn drop(&mut self) {
        let _ = self.terminate_and_wait();
        #[cfg(windows)]
        {
            if let Some(pid) = self.pid.take() {
                windows_job::unregister(pid);
            }
            // Dropping the last Arc closes the Job Object; KILL_ON_JOB_CLOSE cleans up any
            // remaining descendants that were spawned after the direct child exited.
            self.job.take();
        }
    }
}

#[cfg(windows)]
mod windows_job {
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::io;
    use std::mem::size_of;
    use std::ptr;
    use std::sync::{Arc, Mutex, OnceLock};
    use std::thread;
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ACCESS_DENIED, HANDLE, STILL_ACTIVE,
    };
    use windows_sys::Win32::System::Console::{GenerateConsoleCtrlEvent, CTRL_BREAK_EVENT};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectBasicAccountingInformation,
        JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
        TerminateJobObject, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, TerminateProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_SET_QUOTA, PROCESS_TERMINATE,
    };

    /// Owns a Job Object handle. `KILL_ON_JOB_CLOSE` guarantees descendants die when the last
    /// handle closes, even if the parent process exits/crashes.
    pub(super) struct WindowsJob {
        handle: HANDLE,
    }

    // SAFETY: Job Object handles are kernel objects with no thread affinity; the Win32 APIs
    // used here accept them from any thread and are internally synchronized.
    unsafe impl Send for WindowsJob {}
    unsafe impl Sync for WindowsJob {}

    impl WindowsJob {
        fn create() -> io::Result<Self> {
            // The Job is unnamed and has default security attributes (owner-only access).
            // SAFETY: passing null attributes/name is documented and returns a new handle.
            let handle = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: `info` is a valid, initialized structure of the declared length.
            let ok = unsafe {
                SetInformationJobObject(
                    handle,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const c_void,
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if ok == 0 {
                let err = io::Error::last_os_error();
                // SAFETY: closing the freshly created handle exactly once.
                unsafe { CloseHandle(handle) };
                return Err(err);
            }
            Ok(Self { handle })
        }

        pub(super) fn attach(pid: u32) -> io::Result<Self> {
            let job = Self::create()?;
            // SAFETY: `pid` is a live child process owned by this process; access flags match
            // the documented requirements for AssignProcessToJobObject.
            let process = unsafe {
                OpenProcess(
                    PROCESS_SET_QUOTA | PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
                    0,
                    pid,
                )
            };
            if process.is_null() {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: both handles are valid; the process handle is closed after assignment.
            let ok = unsafe { AssignProcessToJobObject(job.handle, process) };
            let assign_err = if ok == 0 {
                Some(io::Error::last_os_error())
            } else {
                None
            };
            // SAFETY: closing the temporary process handle exactly once.
            unsafe { CloseHandle(process) };
            if let Some(err) = assign_err {
                return Err(io::Error::new(
                    err.kind(),
                    format!("failed to assign child process {pid} to Job Object: {err}"),
                ));
            }
            Ok(job)
        }

        fn active_processes(&self) -> Option<u32> {
            let mut accounting = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
            // SAFETY: `accounting` is a valid initialized structure of the declared length.
            let ok = unsafe {
                QueryInformationJobObject(
                    self.handle,
                    JobObjectBasicAccountingInformation,
                    &mut accounting as *mut _ as *mut c_void,
                    size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                    ptr::null_mut(),
                )
            };
            (ok != 0).then_some(accounting.ActiveProcesses)
        }

        fn terminate(&self, exit_code: u32) -> bool {
            // SAFETY: `self.handle` is a valid Job Object handle for its lifetime.
            unsafe { TerminateJobObject(self.handle, exit_code) != 0 }
        }
    }

    impl Drop for WindowsJob {
        fn drop(&mut self) {
            // SAFETY: closing the owned handle exactly once; KILL_ON_JOB_CLOSE kills leftover
            // descendants.
            unsafe { CloseHandle(self.handle) };
        }
    }

    fn registry() -> &'static Mutex<HashMap<u32, Arc<WindowsJob>>> {
        static JOBS: OnceLock<Mutex<HashMap<u32, Arc<WindowsJob>>>> = OnceLock::new();
        JOBS.get_or_init(|| Mutex::new(HashMap::new()))
    }

    pub(super) fn register(pid: u32, job: Arc<WindowsJob>) {
        if let Ok(mut map) = registry().lock() {
            map.insert(pid, job);
        }
    }

    pub(super) fn unregister(pid: u32) {
        if let Ok(mut map) = registry().lock() {
            map.remove(&pid);
        }
    }

    fn lookup(pid: u32) -> Option<Arc<WindowsJob>> {
        registry()
            .lock()
            .ok()
            .and_then(|map| map.get(&pid).cloned())
    }

    fn terminate_pid(pid: u32) {
        if pid == 0 {
            return;
        }
        // SAFETY: opening the known child pid with terminate-only rights and terminating it.
        let process = unsafe { OpenProcess(PROCESS_TERMINATE, 0, pid) };
        if !process.is_null() {
            unsafe {
                TerminateProcess(process, 1);
                CloseHandle(process);
            }
        }
    }

    pub(super) fn terminate_tree(pid: u32, grace: Duration) {
        let Some(job) = lookup(pid) else {
            terminate_pid(pid);
            return;
        };
        // Best-effort console break for children attached to the same console; if it is not
        // delivered (e.g. detached/daemon child) we escalate to TerminateJobObject.
        // SAFETY: sending CTRL_BREAK_EVENT to the child's process group; failure is harmless.
        unsafe {
            GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, pid);
        }
        let deadline = Instant::now() + grace;
        while Instant::now() < deadline {
            // Query failure must not look like an empty job; fall through to terminate.
            if job.active_processes() == Some(0) {
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
        job.terminate(1);
    }

    pub(super) fn kill_tree_immediate(pid: u32) {
        if let Some(job) = lookup(pid) {
            job.terminate(1);
        } else {
            terminate_pid(pid);
        }
    }

    pub(super) fn is_process_alive(pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        // SAFETY: query-only access to a known pid; the handle is closed before returning.
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            // SAFETY: GetLastError has no preconditions.
            return unsafe { GetLastError() } == ERROR_ACCESS_DENIED;
        }
        let mut code = 0u32;
        // SAFETY: valid process handle and out-pointer.
        let ok = unsafe { GetExitCodeProcess(process, &mut code) };
        // SAFETY: closing the temporary handle exactly once.
        unsafe { CloseHandle(process) };
        ok != 0 && code == STILL_ACTIVE as u32
    }
}

/// Captures a bounded head+tail slice from a reader stream while updating an activity timestamp.
pub struct BoundedStreamResult {
    pub text: String,
    pub truncated: bool,
}

fn spawn_bounded_reader<R: Read + Send + 'static>(
    mut reader: R,
    max_bytes: usize,
    last_activity_ms: Arc<AtomicU64>,
) -> JoinHandle<BoundedStreamResult> {
    thread::spawn(move || {
        let max_bytes = max_bytes.max(64);
        let head_budget = max_bytes / 2;
        let tail_budget = max_bytes - head_budget;

        let mut head = Vec::with_capacity(head_budget.min(8192));
        let mut tail = Vec::with_capacity(tail_budget.min(8192));
        let mut truncated = false;
        let mut buf = [0u8; 4096];

        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    last_activity_ms.store(awake_ms(), Ordering::Relaxed);
                    let chunk = &buf[..n];
                    if !truncated && head.len() + chunk.len() <= head_budget {
                        head.extend_from_slice(chunk);
                    } else if !truncated {
                        let remaining_head = head_budget.saturating_sub(head.len());
                        head.extend_from_slice(&chunk[..remaining_head]);
                        let overflow = &chunk[remaining_head..];
                        if tail_budget > 0 {
                            if overflow.len() >= tail_budget {
                                tail.clear();
                                tail.extend_from_slice(&overflow[overflow.len() - tail_budget..]);
                                truncated = true;
                            } else {
                                tail.extend_from_slice(overflow);
                                if tail.len() > tail_budget {
                                    let drop_len = tail.len() - tail_budget;
                                    tail.drain(..drop_len);
                                    truncated = true;
                                }
                            }
                        } else {
                            truncated = true;
                        }
                    } else if tail_budget > 0 {
                        if chunk.len() >= tail_budget {
                            tail.clear();
                            tail.extend_from_slice(&chunk[chunk.len() - tail_budget..]);
                        } else {
                            tail.extend_from_slice(chunk);
                            if tail.len() > tail_budget {
                                let drop_len = tail.len() - tail_budget;
                                tail.drain(..drop_len);
                            }
                        }
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }

        let text = if truncated {
            let head_str = String::from_utf8_lossy(&head);
            let tail_str = String::from_utf8_lossy(&tail);
            format!("{head_str}\n...[output truncated]...\n{tail_str}")
        } else {
            let mut combined = head;
            combined.extend_from_slice(&tail);
            String::from_utf8_lossy(&combined).into_owned()
        };

        BoundedStreamResult { text, truncated }
    })
}

fn join_reader_with_timeout(
    handle: JoinHandle<BoundedStreamResult>,
    timeout: Duration,
) -> BoundedStreamResult {
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let res = handle.join().unwrap_or(BoundedStreamResult {
            text: String::new(),
            truncated: false,
        });
        let _ = tx.send(res);
    });
    rx.recv_timeout(timeout).unwrap_or(BoundedStreamResult {
        text: String::new(),
        truncated: true,
    })
}

/// Runs a `Command` in its own process group with stdin nulled, bounded stdout/stderr capture,
/// wall-clock timeout, optional idle timeout (no output for `idle_timeout`), and cancel support.
pub fn run_command_capture(
    mut cmd: Command,
    options: &RunCommandOptions,
    cancel_flag: Option<&Arc<AtomicBool>>,
) -> io::Result<CommandOutput> {
    let start = Instant::now();
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_process_group(&mut cmd);

    let mut child = spawn_command(cmd, Stdio::null(), Stdio::piped(), Stdio::piped())?;
    let pid = child.id();
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let last_activity_ms = Arc::new(AtomicU64::new(awake_ms()));
    let stdout_handle = stdout_pipe
        .map(|r| spawn_bounded_reader(r, options.max_output_bytes, Arc::clone(&last_activity_ms)));
    let stderr_handle = stderr_pipe
        .map(|r| spawn_bounded_reader(r, options.max_output_bytes, Arc::clone(&last_activity_ms)));

    let mut guard = ChildProcessGroupGuard::try_new(child)?.with_grace(options.kill_grace);
    let exit_status: Option<ExitStatus>;
    let mut timed_out = false;
    let mut idle_timed_out = false;
    let mut cancelled = false;

    loop {
        if let Some(status) = guard.try_wait()? {
            exit_status = Some(status);
            break;
        }
        if let Some(flag) = cancel_flag {
            if flag.load(Ordering::Relaxed) {
                cancelled = true;
                exit_status = guard.terminate_and_wait();
                break;
            }
        }
        if let Some(wall) = options.wall_timeout {
            if start.elapsed() >= wall {
                timed_out = true;
                exit_status = guard.terminate_and_wait();
                break;
            }
        }
        if let Some(idle) = options.idle_timeout {
            let last_ms = last_activity_ms.load(Ordering::Relaxed);
            let elapsed_idle_ms = awake_ms().saturating_sub(last_ms);
            if Duration::from_millis(elapsed_idle_ms) >= idle {
                idle_timed_out = true;
                exit_status = guard.terminate_and_wait();
                break;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }

    // Ensure no orphaned grandchildren remain holding pipes open if the leader exited
    // after timeout/cancel.
    if timed_out || idle_timed_out || cancelled {
        kill_process_group_immediate(pid);
    }

    let stdout_res = stdout_handle
        .map(|h| join_reader_with_timeout(h, options.reader_join_timeout))
        .unwrap_or(BoundedStreamResult {
            text: String::new(),
            truncated: false,
        });
    let stderr_res = stderr_handle
        .map(|h| join_reader_with_timeout(h, options.reader_join_timeout))
        .unwrap_or(BoundedStreamResult {
            text: String::new(),
            truncated: false,
        });

    Ok(CommandOutput {
        exit_code: exit_status.and_then(|s| s.code()),
        stdout: stdout_res.text,
        stderr: stderr_res.text,
        timed_out,
        idle_timed_out,
        cancelled,
        stdout_truncated: stdout_res.truncated,
        stderr_truncated: stderr_res.truncated,
        duration: start.elapsed(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sleep_command() -> Command {
        #[cfg(windows)]
        {
            shell_command("ping -n 31 127.0.0.1 > nul")
        }
        #[cfg(not(windows))]
        {
            shell_command("sleep 30")
        }
    }

    #[test]
    fn wall_timeout_kills_process_group_with_background_grandchild() {
        let cmd = if cfg!(windows) {
            shell_command("start /B ping -n 31 127.0.0.1 > nul & ping -n 31 127.0.0.1 > nul")
        } else {
            shell_command("sleep 30 & sleep 30")
        };
        let opts = RunCommandOptions {
            wall_timeout: Some(Duration::from_millis(200)),
            idle_timeout: None,
            max_output_bytes: 4096,
            kill_grace: Duration::from_millis(100),
            reader_join_timeout: Duration::from_millis(500),
        };
        let out = run_command_capture(cmd, &opts, None).expect("run command");
        assert!(out.timed_out);
        assert!(!out.success());
        assert!(out.duration < Duration::from_secs(3));
    }

    #[test]
    fn idle_timeout_triggers_when_no_output() {
        let cmd = if cfg!(windows) {
            shell_command("echo hi & ping -n 11 127.0.0.1 > nul")
        } else {
            shell_command("echo hi; sleep 10")
        };
        let opts = RunCommandOptions {
            wall_timeout: Some(Duration::from_secs(10)),
            idle_timeout: Some(Duration::from_millis(250)),
            max_output_bytes: 4096,
            kill_grace: Duration::from_millis(100),
            reader_join_timeout: Duration::from_millis(500),
        };
        let out = run_command_capture(cmd, &opts, None).expect("run command");
        assert!(out.idle_timed_out);
        assert!(
            out.stdout.to_ascii_lowercase().contains("hi"),
            "stdout={:?}",
            out.stdout
        );
        assert!(out.duration < Duration::from_secs(3));
    }

    #[test]
    fn cancel_flag_terminates_process() {
        let flag = Arc::new(AtomicBool::new(false));
        let flag_clone = Arc::clone(&flag);
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(150));
            flag_clone.store(true, Ordering::Relaxed);
        });
        let cmd = sleep_command();
        let opts = RunCommandOptions {
            wall_timeout: Some(Duration::from_secs(10)),
            idle_timeout: None,
            max_output_bytes: 4096,
            kill_grace: Duration::from_millis(100),
            reader_join_timeout: Duration::from_millis(500),
        };
        let out = run_command_capture(cmd, &opts, Some(&flag)).expect("run command");
        assert!(out.cancelled);
        assert!(out.duration < Duration::from_secs(3));
    }

    #[test]
    fn shell_command_preserves_quoted_and_meta_arguments() {
        let out = command_output(shell_command("echo \"hello world\"")).expect("run shell echo");
        assert!(out.status.success(), "{out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        if cfg!(windows) {
            // cmd.exe preserves the literal quotes and `&` is not split outside quotes.
            assert!(stdout.contains("\"hello world\""), "stdout={stdout:?}");
        } else {
            assert!(stdout.contains("hello world"), "stdout={stdout:?}");
        }
        let out = command_output(shell_command("echo \"a & b\"")).expect("run shell echo");
        assert!(out.status.success(), "{out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("a & b"), "stdout={stdout:?}");
        assert!(!stdout.contains("'b'"), "stdout={stdout:?}");
    }

    #[test]
    fn plain_command_output_is_captured() {
        let cmd = shell_command("echo marker-ok");
        let opts = RunCommandOptions {
            wall_timeout: Some(Duration::from_secs(5)),
            ..RunCommandOptions::default()
        };
        let out = run_command_capture(cmd, &opts, None).expect("run command");
        assert!(out.success(), "{out:?}");
        assert!(out.stdout.contains("marker-ok"), "stdout={:?}", out.stdout);
    }

    #[cfg(unix)]
    #[test]
    fn bounded_output_keeps_head_and_tail() {
        let cmd = shell_command(
            "printf 'START_MARKER\\n'; i=0; while [ $i -lt 500 ]; do printf 'line-%04d\\n' $i; i=$((i+1)); done; printf 'END_MARKER\\n'",
        );
        let opts = RunCommandOptions {
            wall_timeout: Some(Duration::from_secs(5)),
            idle_timeout: None,
            max_output_bytes: 256,
            kill_grace: Duration::from_millis(100),
            reader_join_timeout: Duration::from_millis(500),
        };
        let out = run_command_capture(cmd, &opts, None).expect("run command");
        assert!(out.success());
        assert!(out.stdout_truncated);
        assert!(out.stdout.contains("START_MARKER"));
        assert!(out.stdout.contains("END_MARKER"));
    }

    #[test]
    fn is_process_alive_detects_current_pid() {
        assert!(is_process_alive(std::process::id()));
        assert!(!is_process_alive(0));
    }

    #[test]
    fn windows_name_candidates_prefer_native_executables() {
        assert_eq!(
            windows_name_candidates("claude"),
            vec!["claude.exe", "claude.com", "claude.cmd", "claude.bat"]
        );
        assert_eq!(windows_name_candidates("claude.cmd"), vec!["claude.cmd"]);
    }

    #[test]
    fn quote_windows_cmd_arg_preserves_opaque_arguments() {
        assert_eq!(quote_windows_cmd_arg("plain").unwrap(), "^\"plain^\"");
        let spaced = quote_windows_cmd_arg("hello world").unwrap();
        assert_eq!(spaced, "^\"hello^ world^\"");
        let meta = quote_windows_cmd_arg("a&b|c<d>e").unwrap();
        assert!(meta.starts_with("^\""));
        assert!(meta.ends_with("^\""));
        assert!(meta.contains("^&"));
        assert!(meta.contains("^|"));
        assert!(meta.contains("^<"));
        assert!(meta.contains("^>"));
        // Embedded quote and trailing backslash follow CRT doubling rules.
        let quoted = quote_windows_cmd_arg("say \"hi\"\\").unwrap();
        assert!(quoted.contains("\\^\"hi"), "{quoted}");
        assert!(ends_with_escaped_backslash_quote(&quoted), "{quoted}");
        let embedded = quote_windows_cmd_arg("a\\\"b").unwrap();
        assert!(embedded.contains("a\\\\\\^\"b"), "{embedded}");
        let trailing_two = quote_windows_cmd_arg("tail\\\\").unwrap();
        assert_eq!(trailing_two, "^\"tail\\\\\\\\^\"");
    }

    fn ends_with_escaped_backslash_quote(value: &str) -> bool {
        value.ends_with("\\\\^\"")
    }

    #[test]
    fn quote_windows_cmd_arg_rejects_control_characters() {
        for bad in ["a\nb", "a\rb", "a\0b"] {
            let err = quote_windows_cmd_arg(bad).expect_err("control char must be rejected");
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }
        assert!(quote_windows_cmd_arg("100% ^ & | ( )").is_ok());
    }

    #[test]
    fn what_cmd_cannot_take_is_refused_with_the_way_out() {
        let script = r"C:\tools\claude.cmd";
        let line = windows_batch_command_line(script, &["-p", "a b"]).unwrap();
        assert_eq!(line, "C:\\tools\\claude.cmd ^\"-p^\" ^\"a^ b^\"");
        for (arg, why) in [
            ("two\nlines".to_owned(), "no line breaks"),
            ("x".repeat(9_000), "8191 characters"),
        ] {
            let error = windows_batch_command_line(script, &[&arg]).unwrap_err();
            let error = error.to_string();
            assert!(error.contains(script), "{error}");
            assert!(error.contains(why), "{error}");
            assert!(error.contains("Install the program again"), "{error}");
        }
    }

    #[test]
    fn a_command_line_that_is_too_long_is_called_that() {
        let error = explain_windows_spawn_error(io::Error::from_raw_os_error(206), "claude");
        assert!(
            error.to_string().contains("longer than the 32767"),
            "{error}"
        );
        let other = explain_windows_spawn_error(io::Error::from_raw_os_error(2), "claude");
        assert_eq!(other.raw_os_error(), Some(2));
    }

    #[test]
    fn cmd_shim_detection_and_double_escape_preserve_prompt_data() {
        assert!(is_node_modules_cmd_shim(
            r"C:\work\node_modules\.bin\claude.cmd"
        ));
        assert!(is_node_modules_cmd_shim(
            "C:/Work/NODE_MODULES/.BIN/opencode.CMD"
        ));
        assert!(!is_node_modules_cmd_shim(r"C:\tools\claude.cmd"));

        let prompt = "literal 100% & \"quoted\" path\\file ^ prompt";
        let once = windows_batch_arg(prompt, false).unwrap();
        let twice = windows_batch_arg(prompt, true).unwrap();
        assert!(once.starts_with("^\"") && once.ends_with("^\""));
        assert!(once.contains('^'), "{once}");
        assert!(
            twice.matches('^').count() > once.matches('^').count(),
            "double-escaped shim arg must add one escape layer: once={once} twice={twice}"
        );
        for literal in ["100", "quoted", "path", "prompt"] {
            assert!(twice.contains(literal), "missing {literal} in {twice}");
        }
    }

    #[test]
    fn shell_program_and_args_matches_platform() {
        let (program, args) = shell_program_and_args("echo ok");
        if cfg!(windows) {
            assert!(program.to_ascii_lowercase().ends_with("cmd.exe"));
            assert_eq!(args, vec!["/D", "/C", "echo ok"]);
        } else {
            assert_eq!(program, "sh");
            assert_eq!(args, vec!["-c", "echo ok"]);
        }
    }

    #[test]
    fn shell_quote_file_ref_is_platform_appropriate() {
        let quoted = shell_quote_file_ref("/tmp/a b'c");
        if cfg!(windows) {
            assert_eq!(quoted, "\"%DINGO_EDITED_FILE%\"");
        } else {
            assert_eq!(quoted, "'/tmp/a b'\\''c'");
        }
    }

    #[cfg(windows)]
    #[test]
    fn job_guard_terminates_child_tree_and_reaps() {
        let mut cmd = shell_command("ping -n 31 127.0.0.1 > nul");
        configure_process_group(&mut cmd);
        let child =
            spawn_command(cmd, Stdio::null(), Stdio::piped(), Stdio::piped()).expect("spawn");
        let mut guard = ChildProcessGroupGuard::try_new(child).expect("attach job");
        assert!(guard.id().is_some());
        let status = guard.terminate_and_wait();
        assert!(status.is_some(), "terminated child must be reaped");
    }

    #[cfg(windows)]
    #[test]
    fn command_output_runs_cmd_batch_with_quoted_args() {
        let dir = std::env::temp_dir().join(format!("dingo-process-batch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let script = dir.join("echo args.cmd");
        std::fs::write(&script, "@echo off\r\necho %~1\r\n").expect("write batch");
        let mut cmd = Command::new(&script);
        cmd.arg("hello world");
        let out = command_output(cmd).expect("run batch");
        assert!(out.status.success(), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("hello world"),
            "stdout={:?}",
            String::from_utf8_lossy(&out.stdout)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The test program stands in for a CLI. An argument with a line break only gets through when
    /// `cmd.exe` is not involved.
    #[cfg(windows)]
    #[test]
    fn a_package_manager_wrapper_is_skipped_for_its_program() {
        let dir = std::env::temp_dir().join(format!("dingo-process-shim-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let exe = std::env::current_exe().expect("test program");
        let script = dir.join("tool.cmd");
        let body = format!("@echo off\r\n\"{}\" --list --exact %*\r\n", exe.display());
        std::fs::write(&script, body).expect("write wrapper");
        let mut cmd = Command::new(&script);
        cmd.arg("first line\nsecond 100% & \"quoted\"");
        let out = command_output(cmd).expect("start through the wrapper");
        assert!(out.status.success(), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("0 tests"),
            "{out:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
