//! Process, environment and binary-resolution helpers for the Dingo desktop shell.
//!
//! These helpers are deliberately independent from Tauri so they can be unit
//! tested without a window or webview.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read};
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
#[cfg(unix)]
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub const WAIT_TIMEOUT: Duration = Duration::from_secs(15);
pub const POLL_INTERVAL: Duration = Duration::from_millis(120);
pub const LOG_CAPACITY: usize = 16 * 1024;
/// Default loopback port for the embedded web UI, matching `dingo web`.
pub const DEFAULT_WEB_PORT: u16 = 7878;
/// Number of sequential loopback ports probed from [`DEFAULT_WEB_PORT`] before
/// falling back to an OS-assigned ephemeral port.
pub const WEB_PORT_SCAN_ATTEMPTS: u16 = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinarySource {
    Override,
    Bundled,
    Path,
}

impl BinarySource {
    pub fn label(self) -> &'static str {
        match self {
            Self::Override => "DINGO_BIN",
            Self::Bundled => "bundled with the app",
            Self::Path => "PATH",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedBinary {
    pub path: PathBuf,
    pub source: BinarySource,
}

impl ResolvedBinary {
    pub fn new(path: PathBuf, source: BinarySource) -> Self {
        Self { path, source }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub message: String,
    pub hint: String,
}

impl Failure {
    pub fn new(message: impl Into<String>, hint: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            hint: hint.into(),
        }
    }
}

pub fn binary_name() -> &'static str {
    if cfg!(windows) {
        "dingo.exe"
    } else {
        "dingo"
    }
}

pub fn executable_name(stem: &str) -> String {
    if cfg!(windows) {
        format!("{stem}.exe")
    } else {
        stem.to_owned()
    }
}

pub fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.is_file() && (metadata.permissions().mode() & 0o111 != 0)
    }

    #[cfg(not(unix))]
    {
        metadata.is_file()
    }
}

pub fn bundled_binary_path(exe_dir: &Path) -> PathBuf {
    exe_dir.join(binary_name())
}

const PLACEHOLDER_MARKER: &[u8] = b"DINGO_SIDECAR_PLACEHOLDER";

fn is_placeholder_file(path: &Path) -> bool {
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    let mut buffer = [0_u8; 256];
    let Ok(read) = file.read(&mut buffer) else {
        return false;
    };
    buffer[..read]
        .windows(PLACEHOLDER_MARKER.len())
        .any(|window| window == PLACEHOLDER_MARKER)
}

fn placeholder_failure(path: &Path) -> Failure {
    Failure::new(
        format!(
            "Dingo CLI is still the development placeholder, not a real binary: {}",
            path.display()
        ),
        "For development, set DINGO_BIN or run `cargo run --manifest-path \
         desktop/scripts/prepare-sidecar/Cargo.toml`, then retry. In a packaged app this \
         file must be the real dingo binary.",
    )
}

fn override_failure(message: impl Into<String>) -> Failure {
    Failure::new(
        message,
        "Unset DINGO_BIN or point it to a valid `dingo` binary.",
    )
}

fn missing_binary_failure(bundled_path: Option<&Path>) -> Failure {
    let expected = bundled_path
        .map(|path| format!(" Expected bundle location: {}", path.display()))
        .unwrap_or_default();
    Failure::new(
        format!("Dingo CLI (dingo) not found.{expected}"),
        "The app package may be incomplete or damaged. Reinstall the app. If running from \
         source, add `dingo` to PATH or set DINGO_BIN to its full path.",
    )
}

pub fn resolve_binary(
    exe_dir: Option<&Path>,
    bin_override: Option<&OsStr>,
    path_env: Option<&OsStr>,
) -> Result<ResolvedBinary, Failure> {
    if let Some(raw) = bin_override {
        let raw_text = raw.to_string_lossy();
        let trimmed = raw_text.trim();
        if trimmed.is_empty() {
            return Err(override_failure("DINGO_BIN cannot be empty."));
        }
        let path = PathBuf::from(trimmed);
        if is_executable_file(&path) {
            if is_placeholder_file(&path) {
                return Err(placeholder_failure(&path));
            }
            return Ok(ResolvedBinary::new(path, BinarySource::Override));
        }
        return Err(override_failure(format!(
            "DINGO_BIN file not found or not executable: {}",
            path.display()
        )));
    }

    let mut placeholder_seen: Option<PathBuf> = None;

    if let Some(dir) = exe_dir {
        let sibling = bundled_binary_path(dir);
        if is_executable_file(&sibling) {
            if is_placeholder_file(&sibling) {
                placeholder_seen = Some(sibling);
            } else {
                return Ok(ResolvedBinary::new(sibling, BinarySource::Bundled));
            }
        }
    }

    if let Some(path_env) = path_env {
        for dir in env::split_paths(path_env) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            let candidate = dir.join(binary_name());
            if is_executable_file(&candidate) {
                if is_placeholder_file(&candidate) {
                    placeholder_seen.get_or_insert(candidate);
                } else {
                    return Ok(ResolvedBinary::new(candidate, BinarySource::Path));
                }
            }
        }
    }

    if let Some(path) = placeholder_seen {
        return Err(placeholder_failure(&path));
    }
    Err(missing_binary_failure(
        exe_dir.map(bundled_binary_path).as_deref(),
    ))
}

pub fn find_in_path(program: &str, path_env: Option<&OsStr>) -> Option<PathBuf> {
    let path_env = path_env?;
    let name = executable_name(program);
    env::split_paths(path_env)
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join(&name))
        .find(|candidate| is_executable_file(candidate))
}

fn path_key(path: &Path) -> String {
    let key = path.to_string_lossy().into_owned();
    if cfg!(windows) {
        key.to_ascii_lowercase()
    } else {
        key
    }
}

/// The `bin` folders of the Node versions in `versions`, newest first.
fn node_versions(versions: &Path, bin: &str) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(versions) else {
        return Vec::new();
    };
    let mut found: Vec<(Vec<u64>, PathBuf)> = entries
        .filter_map(|entry| entry.ok())
        .map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let numbers = name.trim_start_matches('v').split('.');
            let version = numbers.map(str::parse).collect::<Result<_, _>>();
            // A folder that is not a version comes last.
            (version.unwrap_or_default(), entry.path().join(bin))
        })
        .filter(|(_, bin)| bin.is_dir())
        .collect();
    found.sort_by(|a, b| b.cmp(a));
    found.into_iter().map(|(_, bin)| bin).collect()
}

fn node_bin_dirs(home: &Path) -> Vec<PathBuf> {
    let mut dirs = node_versions(&home.join(".nvm/versions/node"), "bin");
    for root in [
        ".local/share/fnm",
        "Library/Application Support/fnm",
        ".fnm",
    ] {
        let versions = home.join(root).join("node-versions");
        dirs.extend(node_versions(&versions, "installation/bin"));
    }
    dirs
}

/// How long the start waits for the login shell. A slower one is left out.
#[cfg(unix)]
const LOGIN_SHELL_TIMEOUT: Duration = Duration::from_secs(3);

/// The `PATH` that the user's terminal has. The Dock and most Linux desktops start apps with
/// the system folders only, and tools such as mise, asdf or nvm add theirs in the files of the
/// shell. Reads it once; `None` when the shell gives no answer in time.
pub fn login_shell_path() -> Option<OsString> {
    #[cfg(unix)]
    {
        static PATH: std::sync::OnceLock<Option<OsString>> = std::sync::OnceLock::new();
        PATH.get_or_init(|| {
            let shell = env::var_os("SHELL").map(PathBuf::from);
            let shell = shell.filter(|shell| shell.is_absolute() && is_executable_file(shell));
            let system = if cfg!(target_os = "macos") {
                "/bin/zsh"
            } else {
                "/bin/bash"
            };
            let shell = shell.unwrap_or_else(|| system.into());
            let kept = env::var_os("HOME")
                .map(|home| PathBuf::from(home).join(".local/share/dingo/login-path"));
            let read = move || read_login_path(&shell, LOGIN_SHELL_TIMEOUT);
            let Some(kept) = kept else {
                return read();
            };
            // The files of a shell take most of a second, and nothing shows until then. What
            // changed since the last start counts from the next one.
            if let Some(path) = kept_path(&kept) {
                thread::spawn(move || read().map(|path| keep_path(&kept, &path)));
                return Some(path);
            }
            let path = read()?;
            keep_path(&kept, &path);
            Some(path)
        })
        .clone()
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// Stores `path` with the folders in it that exist, one per line.
#[cfg(unix)]
fn keep_path(file: &Path, path: &OsStr) {
    let mut lines = vec![path.to_owned()];
    lines.extend(
        env::split_paths(path)
            .filter(|dir| dir.is_dir())
            .map(PathBuf::into_os_string),
    );
    let next = file.with_extension("next");
    if fs::write(&next, lines.join(OsStr::new("\n")).as_encoded_bytes()).is_ok() {
        let _ = fs::rename(next, file);
    }
}

/// The path of the last start, unless one of its folders is gone: another version of Node has
/// another folder, and the old path would hide every tool in it.
#[cfg(unix)]
fn kept_path(file: &Path) -> Option<OsString> {
    use std::os::unix::ffi::OsStringExt;
    let text = fs::read(file).ok()?;
    let mut lines = text
        .split(|byte| *byte == b'\n')
        .map(|line| OsString::from_vec(line.to_vec()));
    let path = lines.next().filter(|path| !path.is_empty())?;
    let mut folders = lines.peekable();
    folders.peek()?;
    folders.all(|dir| Path::new(&dir).is_dir()).then_some(path)
}

#[cfg(unix)]
fn read_login_path(shell: &Path, timeout: Duration) -> Option<OsString> {
    use std::io::{BufRead, BufReader};
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::process::CommandExt;

    // The files of the shell may print something too. `env` prints PATH the same way whatever
    // the shell is, and only an interactive shell reads .zshrc or .bashrc.
    const MARK: &str = "__dingo_environment__";
    let mut command = Command::new(shell);
    command
        .args(["-l", "-i", "-c"])
        .arg(format!("echo {MARK}; /usr/bin/env; echo {MARK}"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // SAFETY: `setsid` is async-signal-safe. Without a terminal of its own, an interactive
    // shell cannot take over or wait for the one that started the app.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = command.spawn().ok()?;
    let stdout = child.stdout.take()?;
    let (sender, receiver) = std::sync::mpsc::channel();
    // On its own thread: what the shell leaves running can keep the pipe open.
    thread::spawn(move || {
        let mut lines = BufReader::new(stdout).split(b'\n').map_while(Result::ok);
        if lines.any(|line| line.ends_with(MARK.as_bytes())) {
            let environment = lines.take_while(|line| line != MARK.as_bytes());
            let mut paths =
                environment.filter_map(|line| Some(line.strip_prefix(b"PATH=")?.to_vec()));
            let _ = sender.send(paths.next());
        }
    });
    let path = receiver.recv_timeout(timeout).ok().flatten();
    if let Ok(pid) = i32::try_from(child.id()) {
        // SAFETY: the child is not reaped yet, so its process group is still its own.
        unsafe { libc::kill(-pid, libc::SIGKILL) };
    }
    let _ = child.kill();
    let _ = child.wait();
    path.filter(|path| !path.is_empty()).map(OsString::from_vec)
}

/// The folders of `current` and of the login shell. The order of the shell counts when it has
/// all of `current`. An app started in a terminal can have more, such as a Python environment.
fn with_login_path(current: Option<&OsStr>, login: Option<&OsStr>) -> Vec<PathBuf> {
    let split = |path: Option<&OsStr>| -> Vec<PathBuf> {
        path.map_or_else(Vec::new, |path| env::split_paths(path).collect())
    };
    let (current, login) = (split(current), split(login));
    if current.iter().all(|dir| login.contains(dir)) {
        login
    } else {
        current.into_iter().chain(login).collect()
    }
}

/// Locations that GUI-launched apps should still search even when launched by
/// Finder/Launchpad with the minimal system PATH and cwd `/`.
fn extra_path_candidates(home: Option<&Path>, exe_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut candidates = Vec::new();

    if let Some(exe_dir) = exe_dir {
        candidates.push(exe_dir.to_path_buf());
    }

    #[cfg(target_os = "macos")]
    {
        candidates.extend(
            [
                "/opt/homebrew/bin",
                "/opt/homebrew/sbin",
                "/usr/local/bin",
                "/usr/local/sbin",
                "/opt/local/bin",
                "/opt/local/sbin",
            ]
            .into_iter()
            .map(PathBuf::from),
        );
    }

    #[cfg(target_os = "linux")]
    {
        candidates.extend(
            [
                "/usr/local/bin",
                "/usr/local/sbin",
                "/home/linuxbrew/.linuxbrew/bin",
                "/snap/bin",
            ]
            .into_iter()
            .map(PathBuf::from),
        );
    }

    #[cfg(windows)]
    {
        let mut push_env_path = |var: &str, suffix: &[&str]| {
            if let Some(base) = env::var_os(var) {
                let mut path = PathBuf::from(base);
                for part in suffix {
                    path.push(part);
                }
                candidates.push(path);
            }
        };
        push_env_path("APPDATA", &["npm"]);
        push_env_path("LOCALAPPDATA", &["Programs", "Git", "cmd"]);
        push_env_path("ProgramFiles", &["Git", "cmd"]);
        push_env_path("ProgramFiles(x86)", &["Git", "cmd"]);
        push_env_path("ProgramData", &["chocolatey", "bin"]);
    }

    if let Some(home) = home {
        candidates.push(home.join(".cargo").join("bin"));
        candidates.push(home.join(".local").join("bin"));
        candidates.push(home.join(".volta").join("bin"));
        candidates.push(home.join(".bun").join("bin"));
        candidates.push(home.join("bin"));
        #[cfg(unix)]
        for dir in [
            ".local/share/mise/shims",
            ".asdf/shims",
            "Library/pnpm",
            ".local/share/pnpm",
            ".nix-profile/bin",
        ] {
            candidates.push(home.join(dir));
        }
        #[cfg(windows)]
        candidates.push(home.join("scoop").join("shims"));
        candidates.extend(node_bin_dirs(home));
    }

    candidates
}

pub fn augmented_path(
    current: Option<&OsStr>,
    login: Option<&OsStr>,
    home: Option<&Path>,
    exe_dir: Option<&Path>,
) -> OsString {
    let mut paths: Vec<PathBuf> = Vec::new();
    let mut seen: Vec<String> = Vec::new();

    let mut push = |path: PathBuf| {
        if path.as_os_str().is_empty() {
            return;
        }
        let key = path_key(&path);
        if seen.iter().any(|existing| existing == &key) {
            return;
        }
        seen.push(key);
        paths.push(path);
    };

    for path in with_login_path(current, login) {
        push(path);
    }
    for candidate in extra_path_candidates(home, exe_dir) {
        push(candidate);
    }

    if paths.is_empty() {
        return OsString::new();
    }
    env::join_paths(paths).unwrap_or_else(|_| current.unwrap_or_default().to_os_string())
}

pub fn preferred_working_dir(home: Option<&Path>, exe_dir: Option<&Path>) -> Option<PathBuf> {
    if let Some(home) = home.filter(|path| path.is_dir()) {
        return Some(home.to_path_buf());
    }
    if let Some(exe_dir) = exe_dir.filter(|path| path.is_dir()) {
        return Some(exe_dir.to_path_buf());
    }
    env::current_dir()
        .ok()
        .filter(|path| path.as_os_str() != OsStr::new("/"))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChildEnvironment {
    pub path: OsString,
    pub working_dir: Option<PathBuf>,
    pub git: Option<PathBuf>,
}

pub fn prepare_child_environment(
    current_path: Option<&OsStr>,
    login_path: Option<&OsStr>,
    home: Option<&Path>,
    exe_dir: Option<&Path>,
) -> ChildEnvironment {
    let path = augmented_path(current_path, login_path, home, exe_dir);
    let git = find_in_path("git", Some(path.as_os_str()));
    let working_dir = preferred_working_dir(home, exe_dir);
    ChildEnvironment {
        path,
        working_dir,
        git,
    }
}

pub fn find_free_port() -> io::Result<u16> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    Ok(listener.local_addr()?.port())
}

/// Picks a loopback port for `dingo web`, preferring a stable port so the
/// webview origin (and its localStorage preferences) stays the same across
/// launches.
///
/// Probes `start..start + attempts` sequentially and falls back to an
/// OS-assigned ephemeral port only when the whole range is busy.
pub fn select_web_port(start: u16, attempts: u16) -> io::Result<u16> {
    let is_free = |port| TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok();
    match first_free_port(start, attempts, is_free) {
        Some(port) => Ok(port),
        None => find_free_port(),
    }
}

fn first_free_port(start: u16, attempts: u16, is_free: impl Fn(u16) -> bool) -> Option<u16> {
    (0..attempts)
        .map_while(|offset| start.checked_add(offset))
        .find(|port| is_free(*port))
}

pub fn web_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/")
}

pub fn normalize_web_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("DINGO_WEB_URL cannot be empty.".to_owned());
    }

    let candidate = if trimmed.contains("://") {
        trimmed.to_owned()
    } else {
        format!("http://{trimmed}")
    };

    let parsed = tauri::Url::parse(&candidate)
        .map_err(|error| format!("Could not parse DINGO_WEB_URL: {error}"))?;

    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(format!(
                "DINGO_WEB_URL must be http or https (got: {other})."
            ));
        }
    }

    if parsed.host_str().is_none() {
        return Err("DINGO_WEB_URL has no host name.".to_owned());
    }

    Ok(parsed.to_string())
}

pub fn build_web_command(binary: &Path, port: u16, child_env: &ChildEnvironment) -> Command {
    let mut command = Command::new(binary);
    command
        .args(["web", "--port", &port.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if !child_env.path.is_empty() {
        command.env("PATH", &child_env.path);
    }
    if let Some(dir) = &child_env.working_dir {
        command.current_dir(dir);
    }

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }

    command
}

pub fn classify_spawn_error(error: &io::Error, binary: &Path, source: BinarySource) -> Failure {
    let raw = error.raw_os_error();
    let display = binary.display();

    let is_format_error = {
        #[cfg(unix)]
        {
            raw == Some(libc::ENOEXEC)
        }
        #[cfg(windows)]
        {
            matches!(raw, Some(193) | Some(216) | Some(11))
        }
        #[cfg(not(any(unix, windows)))]
        {
            false
        }
    };

    if is_format_error {
        return Failure::new(
            format!("Dingo CLI is damaged or not compatible with this computer: {display}"),
            "Reinstall the Dingo package built for this computer and OS. If running from \
             source, rebuild `dingo` for this machine.",
        );
    }

    match error.kind() {
        io::ErrorKind::NotFound => {
            let hint = match source {
                BinarySource::Bundled => {
                    "The bundled dingo binary is missing or was moved. Reinstall the app."
                }
                BinarySource::Override => {
                    "Check that the DINGO_BIN file exists, or unset the variable."
                }
                BinarySource::Path => "Add `dingo` to PATH, or set DINGO_BIN for development.",
            };
            Failure::new(
                format!("Could not start Dingo CLI. File not found: {display}"),
                hint,
            )
        }
        io::ErrorKind::PermissionDenied => {
            let hint = match source {
                BinarySource::Bundled => {
                    "Reinstall the app. If the problem persists, repackage it for this platform."
                }
                _ => "Check the file's execute permission or change the DINGO_BIN path.",
            };
            Failure::new(
                format!("Could not start Dingo CLI. Permission denied: {display}"),
                hint,
            )
        }
        _ => {
            let hint = match source {
                BinarySource::Bundled => {
                    "Reinstall the app. If the problem persists, save the diagnostics below \
                     and retry."
                }
                _ => "Check the DINGO_BIN path and file permissions.",
            };
            Failure::new(
                format!("Could not start Dingo CLI ({display}): {error}"),
                hint,
            )
        }
    }
}

#[derive(Debug)]
pub struct LogBuffer {
    bytes: Vec<u8>,
    capacity: usize,
}

impl LogBuffer {
    pub fn new(capacity: usize) -> Self {
        Self {
            bytes: Vec::new(),
            capacity: capacity.max(1),
        }
    }

    pub fn push(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        self.bytes.extend_from_slice(chunk);
        if self.bytes.len() > self.capacity {
            let excess = self.bytes.len() - self.capacity;
            self.bytes.drain(..excess);
        }
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).trim_end().to_owned()
    }
}

pub fn spawn_log_reader<R>(mut reader: R, log: Arc<Mutex<LogBuffer>>) -> thread::JoinHandle<()>
where
    R: Read + Send + 'static,
{
    thread::spawn(move || {
        let mut chunk = [0_u8; 2048];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    let mut guard = log.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    guard.push(&chunk[..read]);
                }
            }
        }
    })
}

#[derive(Debug, PartialEq, Eq)]
pub enum WaitOutcome {
    Ready,
    Aborted,
    TimedOut,
}

pub fn wait_until_ready<F, C>(
    timeout: Duration,
    poll_interval: Duration,
    mut probe: F,
    mut is_alive: C,
) -> WaitOutcome
where
    F: FnMut() -> bool,
    C: FnMut() -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        if probe() {
            return WaitOutcome::Ready;
        }
        if !is_alive() {
            return WaitOutcome::Aborted;
        }
        let now = Instant::now();
        if now >= deadline {
            return WaitOutcome::TimedOut;
        }
        thread::sleep(poll_interval.min(deadline.saturating_duration_since(now)));
    }
}

/// Whether the sidecar's own output says that it bound `port`.
///
/// Only the sidecar can write to this pipe. An HTTP answer on the port could
/// come from another local process that took it first, and that process would
/// then receive the access key.
pub fn reports_listening(output: &str, port: u16) -> bool {
    output.contains(&format!("listening on {}", web_url(port)))
}

pub fn describe_exit_status(status: &ExitStatus) -> String {
    if let Some(code) = status.code() {
        return format!("exit code {code}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return format!("signal {signal}");
        }
    }
    "unknown status".to_owned()
}

#[cfg(unix)]
static ACTIVE_CHILD_PROCESS_GROUP: AtomicI32 = AtomicI32::new(0);

#[cfg(unix)]
fn forget_child_process_group(pgid: i32) {
    let _ =
        ACTIVE_CHILD_PROCESS_GROUP.compare_exchange(pgid, 0, Ordering::SeqCst, Ordering::SeqCst);
}

/// Terminates the bundled sidecar if the OS terminates the desktop process
/// directly (for example SIGTERM during logout), then exits the app.
#[cfg(unix)]
pub extern "C" fn handle_termination_signal(_signal: libc::c_int) {
    let pgid = ACTIVE_CHILD_PROCESS_GROUP.load(Ordering::SeqCst);
    if pgid > 0 {
        let _ = unsafe { libc::kill(-pgid, libc::SIGTERM) };
    }
    unsafe { libc::_exit(0) };
}

#[cfg(unix)]
pub fn install_termination_signal_handlers() {
    unsafe {
        let handler = handle_termination_signal as *const () as libc::sighandler_t;
        libc::signal(libc::SIGTERM, handler);
        libc::signal(libc::SIGINT, handler);
        libc::signal(libc::SIGHUP, handler);
    }
}

pub struct ChildGuard {
    child: Child,
}

impl ChildGuard {
    pub fn new(child: Child) -> Self {
        #[cfg(unix)]
        ACTIVE_CHILD_PROCESS_GROUP.store(child.id() as i32, Ordering::SeqCst);
        Self { child }
    }

    pub fn child_mut(&mut self) -> &mut Child {
        &mut self.child
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        let status = self.child.try_wait()?;
        #[cfg(unix)]
        if status.is_some() {
            forget_child_process_group(self.child.id() as i32);
        }
        Ok(status)
    }

    pub fn terminate(&mut self) {
        #[cfg(unix)]
        {
            let pid = self.child.id() as i32;
            let mut exited = matches!(self.child.try_wait(), Ok(Some(_)));
            if !exited {
                let process_group = -pid;
                let _ = unsafe { libc::kill(process_group, libc::SIGTERM) };

                let deadline = Instant::now() + Duration::from_secs(2);
                loop {
                    match self.child.try_wait() {
                        Ok(Some(_)) => {
                            exited = true;
                            break;
                        }
                        Ok(None) if Instant::now() < deadline => {
                            thread::sleep(Duration::from_millis(25));
                        }
                        _ => break,
                    }
                }

                if !exited {
                    let _ = unsafe { libc::kill(process_group, libc::SIGKILL) };
                    let _ = self.child.wait();
                }
            }
            forget_child_process_group(pid);
        }

        #[cfg(windows)]
        {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }

            let pid = self.child.id().to_string();
            let _ = Command::new("taskkill")
                .args(["/PID", pid.as_str(), "/T", "/F"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let _ = self.child.kill();
            let _ = self.child.wait();
        }

        #[cfg(not(any(unix, windows)))]
        {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.terminate();
    }
}

/// The program that opens `url` in the browser of the user. Only web pages: a link in the answer
/// of a model must not start a program.
fn browser_command(url: &str) -> Option<Command> {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return None;
    }
    let mut command = if cfg!(target_os = "macos") {
        Command::new("/usr/bin/open")
    } else if cfg!(windows) {
        // Not `cmd /c start`, which reads `&` in an address as the next command.
        let mut command = Command::new("rundll32");
        command.arg("url.dll,FileProtocolHandler");
        command
    } else {
        Command::new("xdg-open")
    };
    command.arg(url);
    Some(command)
}

pub fn open_in_browser(url: &str) {
    if let Some(mut command) = browser_command(url) {
        let _ = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn the_path_of_the_last_start_counts_while_its_folders_exist() {
        let dir = env::temp_dir().join(format!("dingo-kept-path-{}", std::process::id()));
        let (tools, file) = (dir.join("node-1/bin"), dir.join("login-path"));
        fs::create_dir_all(&tools).unwrap();
        assert_eq!(kept_path(&file), None);
        let path = env::join_paths([tools.as_path(), Path::new("/no/such/folder")]).unwrap();
        keep_path(&file, &path);
        assert_eq!(kept_path(&file), Some(path));
        fs::remove_dir_all(dir.join("node-1")).unwrap();
        assert_eq!(kept_path(&file), None);
        fs::write(&file, "").unwrap();
        assert_eq!(kept_path(&file), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_web_pages_open_in_the_browser() {
        let command = browser_command("https://example.com/?a=1&b=2").expect("a web page");
        assert_eq!(
            command.get_args().last().unwrap(),
            "https://example.com/?a=1&b=2"
        );
        for other in [
            "file:///Applications/Calculator.app",
            "javascript:alert(1)",
            "ssh://x",
            "-a Calculator",
        ] {
            assert!(browser_command(other).is_none(), "{other}");
        }
    }
    use std::ffi::OsString;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!(
            "dingo-desktop-{tag}-{}-{nanos}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_executable(path: &Path) {
        fs::write(path, b"#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = fs::metadata(path).unwrap().permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(path, permissions).unwrap();
        }
    }

    #[test]
    fn free_port_is_nonzero() {
        let port = find_free_port().unwrap();
        assert_ne!(port, 0);
    }

    #[test]
    fn web_port_prefers_first_free_candidate() {
        // Real ports would race with the other tests, which also take free ones.
        let attempts = WEB_PORT_SCAN_ATTEMPTS;
        assert_eq!(first_free_port(7878, attempts, |_| true), Some(7878));
        assert_eq!(first_free_port(7878, attempts, |p| p >= 7880), Some(7880));
        assert_eq!(first_free_port(7878, attempts, |p| p >= 7894), None);
        assert_eq!(first_free_port(u16::MAX, attempts, |_| false), None);
    }

    #[test]
    fn web_port_skips_busy_port_and_falls_back_when_range_is_full() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let busy = listener.local_addr().unwrap().port();

        let next = select_web_port(busy, WEB_PORT_SCAN_ATTEMPTS).unwrap();
        assert_ne!(next, busy);

        let fallback = select_web_port(busy, 1).unwrap();
        assert_ne!(fallback, 0);
        assert_ne!(fallback, busy);
    }

    #[test]
    fn web_url_is_loopback() {
        assert_eq!(web_url(7878), "http://127.0.0.1:7878/");
    }

    #[test]
    fn web_url_normalizes_missing_scheme_and_trims() {
        assert_eq!(
            normalize_web_url("localhost:9000").unwrap(),
            "http://localhost:9000/"
        );
        assert_eq!(
            normalize_web_url(" http://127.0.0.1:7878 ").unwrap(),
            "http://127.0.0.1:7878/"
        );
        assert_eq!(
            normalize_web_url("https://example.com/app").unwrap(),
            "https://example.com/app"
        );
    }

    #[test]
    fn web_url_rejects_empty_and_non_http_urls() {
        assert!(normalize_web_url("   ").is_err());
        assert!(normalize_web_url("ftp://example.com").is_err());
        assert!(normalize_web_url("javascript:alert(1)").is_err());
    }

    #[test]
    fn web_command_uses_web_subcommand_and_port() {
        let child_env = ChildEnvironment {
            path: OsString::new(),
            working_dir: None,
            git: None,
        };
        let command = build_web_command(Path::new("dingo"), 7878, &child_env);
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, ["web", "--port", "7878"]);
    }

    #[test]
    fn web_command_handles_spaces_and_sets_environment() {
        let dir = temp_dir("space dir");
        let binary = dir.join("Dingo App").join("dingo binary");
        fs::create_dir_all(binary.parent().unwrap()).unwrap();
        let path_env = OsString::from("/usr/bin:/bin:/custom dir/bin");
        let child_env = ChildEnvironment {
            path: path_env.clone(),
            working_dir: Some(dir.join("home dir")),
            git: None,
        };

        let command = build_web_command(&binary, 9012, &child_env);
        assert_eq!(command.get_program(), binary.as_os_str());
        let envs: Vec<(OsString, Option<OsString>)> = command
            .get_envs()
            .map(|(key, value)| (key.to_os_string(), value.map(OsStr::to_os_string)))
            .collect();
        assert!(envs
            .iter()
            .any(|(key, value)| key == "PATH" && value.as_deref() == Some(path_env.as_os_str())));
        assert_eq!(
            command.get_current_dir(),
            Some(dir.join("home dir").as_path())
        );
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, ["web", "--port", "9012"]);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn binary_prefers_explicit_override() {
        let dir = temp_dir("override");
        let custom = dir.join("dingo-custom");
        write_executable(&custom);

        let sibling = dir.join("sibling");
        fs::create_dir_all(&sibling).unwrap();
        write_executable(&sibling.join(binary_name()));

        let found = resolve_binary(
            Some(&sibling),
            Some(custom.as_os_str()),
            Some(OsStr::new("")),
        )
        .unwrap();
        assert_eq!(found.path, custom);
        assert_eq!(found.source, BinarySource::Override);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn binary_falls_back_to_bundled_then_path() {
        let dir = temp_dir("sibling");
        let sibling = dir.join(binary_name());
        write_executable(&sibling);

        let bundled = resolve_binary(Some(&dir), None, None).unwrap();
        assert_eq!(bundled.path, sibling);
        assert_eq!(bundled.source, BinarySource::Bundled);

        let empty = dir.join("empty");
        fs::create_dir_all(&empty).unwrap();
        let path_env = env::join_paths([&empty]).unwrap();
        assert!(resolve_binary(Some(&empty), None, Some(path_env.as_os_str())).is_err());

        let path_env = env::join_paths([&empty, &dir]).unwrap();
        let from_path = resolve_binary(Some(&empty), None, Some(path_env.as_os_str())).unwrap();
        assert_eq!(from_path.path, sibling);
        assert_eq!(from_path.source, BinarySource::Path);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn bundled_binary_with_spaces_wins_over_path() {
        let dir = temp_dir("bundled space");
        let app_dir = dir.join("Dingo App.app");
        fs::create_dir_all(&app_dir).unwrap();
        let bundled = app_dir.join(binary_name());
        write_executable(&bundled);

        let path_dir = dir.join("path dir");
        fs::create_dir_all(&path_dir).unwrap();
        write_executable(&path_dir.join(binary_name()));
        let path_env = env::join_paths([&path_dir]).unwrap();

        let found = resolve_binary(Some(&app_dir), None, Some(path_env.as_os_str())).unwrap();
        assert_eq!(found.path, bundled);
        assert_eq!(found.source, BinarySource::Bundled);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn debug_placeholder_is_skipped_for_a_real_cli_on_path() {
        let dir = temp_dir("placeholder");
        let app_dir = dir.join("app");
        fs::create_dir_all(&app_dir).unwrap();
        let bundled = app_dir.join(binary_name());
        fs::write(
            &bundled,
            b"#!/bin/sh\n# DINGO_SIDECAR_PLACEHOLDER\nexit 127\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&bundled, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path_dir = dir.join("path");
        fs::create_dir_all(&path_dir).unwrap();
        let real = path_dir.join(binary_name());
        write_executable(&real);
        let path_env = env::join_paths([&path_dir]).unwrap();

        let found = resolve_binary(Some(&app_dir), None, Some(path_env.as_os_str())).unwrap();
        assert_eq!(found.path, real);
        assert_eq!(found.source, BinarySource::Path);

        let error = resolve_binary(Some(&app_dir), None, Some(OsStr::new(""))).unwrap_err();
        assert!(error.message.contains("placeholder"));
        assert!(error.hint.contains("DINGO_BIN"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn missing_override_is_rejected_with_actionable_hint() {
        let dir = temp_dir("missing");
        let missing = dir.join("nope");
        let error = resolve_binary(Some(&dir), Some(missing.as_os_str()), None).unwrap_err();
        assert!(error.message.contains("DINGO_BIN"));
        assert!(error.hint.contains("DINGO_BIN"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn missing_binary_reports_bundled_location_and_action() {
        let dir = temp_dir("notfound");
        let empty_path = OsString::new();
        let error = resolve_binary(Some(&dir), None, Some(empty_path.as_os_str())).unwrap_err();
        assert!(error.message.contains("not found"));
        assert!(error
            .message
            .contains(&dir.join(binary_name()).display().to_string()));
        assert!(error.hint.contains("Reinstall"));
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn spawn_error_for_wrong_architecture_is_actionable() {
        let binary = Path::new("/Applications/Dingo.app/Contents/MacOS/dingo");
        let error = io::Error::from_raw_os_error(8);
        let failure = classify_spawn_error(&error, binary, BinarySource::Bundled);
        assert!(failure.message.contains("not compatible"));
        assert!(failure.hint.contains("Reinstall"));
    }

    #[cfg(windows)]
    #[test]
    fn spawn_error_for_wrong_architecture_is_actionable_on_windows() {
        let binary = Path::new(r"C:\Program Files\Dingo\dingo.exe");
        let error = io::Error::from_raw_os_error(193);
        let failure = classify_spawn_error(&error, binary, BinarySource::Bundled);
        assert!(failure.message.contains("not compatible"));
        assert!(failure.hint.contains("Reinstall"));
    }

    #[test]
    fn spawn_error_for_missing_bundled_cli_recommends_reinstall() {
        let binary = Path::new("/Applications/Dingo.app/Contents/MacOS/dingo");
        let error = io::Error::new(io::ErrorKind::NotFound, "not found");
        let failure = classify_spawn_error(&error, binary, BinarySource::Bundled);
        assert!(failure.message.contains("not found"));
        assert!(failure.hint.contains("Reinstall"));
    }

    #[test]
    fn augmented_path_keeps_existing_and_adds_gui_locations() {
        let home = temp_dir("home");
        fs::create_dir_all(home.join(".nvm/versions/node/v22.23.3/bin")).unwrap();
        fs::create_dir_all(home.join(".nvm/versions/node/v20.11.0/bin")).unwrap();
        let exe_dir = temp_dir("exe");
        let current = env::join_paths([Path::new("/usr/bin"), Path::new("/bin")]).unwrap();

        let augmented =
            augmented_path(Some(current.as_os_str()), None, Some(&home), Some(&exe_dir));
        let entries: Vec<PathBuf> = env::split_paths(&augmented).collect();

        assert_eq!(entries[0], PathBuf::from("/usr/bin"));
        assert_eq!(entries[1], PathBuf::from("/bin"));
        assert!(entries.contains(&exe_dir));
        assert!(entries.contains(&home.join(".cargo/bin")));
        assert!(entries.contains(&home.join(".nvm/versions/node/v20.11.0/bin")));
        assert!(entries.contains(&home.join(".nvm/versions/node/v22.23.3/bin")));
        #[cfg(target_os = "macos")]
        {
            assert!(entries.contains(&PathBuf::from("/opt/homebrew/bin")));
            assert!(entries.contains(&PathBuf::from("/usr/local/bin")));
        }
        let count = entries.len();
        let unique: std::collections::HashSet<_> = entries.iter().collect();
        assert_eq!(count, unique.len());
        let _ = fs::remove_dir_all(home);
        let _ = fs::remove_dir_all(exe_dir);
    }

    #[test]
    fn node_versions_sort_as_numbers_newest_first() {
        let home = temp_dir("node");
        for version in ["v9.11.2", "v22.1.0", "v22.10.0", "v18.20.4", "system"] {
            fs::create_dir_all(home.join(".nvm/versions/node").join(version).join("bin")).unwrap();
        }
        let fnm = home.join(".local/share/fnm/node-versions/v8.0.0/installation/bin");
        fs::create_dir_all(&fnm).unwrap();
        let dirs = node_bin_dirs(&home);
        assert_eq!(dirs.last(), Some(&fnm));
        let nvm = dirs[..5]
            .iter()
            .map(|dir| dir.parent().unwrap().file_name().unwrap());
        let nvm: Vec<_> = nvm.map(|name| name.to_str().unwrap()).collect();
        assert_eq!(
            nvm,
            ["v22.10.0", "v22.1.0", "v18.20.4", "v9.11.2", "system"]
        );
        let _ = fs::remove_dir_all(home);
    }

    #[cfg(unix)]
    #[test]
    fn login_path_comes_from_the_shell_and_never_holds_up_the_start() {
        let dir = temp_dir("shell");
        let shell = |name: &str, body: &str| {
            let path = dir.join(name);
            fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        let long = Duration::from_secs(10);
        // Like a shell whose files greet the user, change PATH and leave something running.
        let good = shell(
            "good",
            "echo PATH=/greeting; PATH=/mise/shims:$PATH; sleep 30 & eval \"$4\"",
        );
        let started = Instant::now();
        let path = read_login_path(&good, long).expect("a PATH");
        assert!(
            path.to_str().unwrap().starts_with("/mise/shims:"),
            "{path:?}"
        );
        assert!(started.elapsed() < long);

        assert_eq!(read_login_path(&shell("broken", "exit 1"), long), None);
        assert_eq!(read_login_path(&dir.join("missing"), long), None);
        let started = Instant::now();
        let slow = shell("slow", "sleep 30");
        assert_eq!(read_login_path(&slow, Duration::from_millis(200)), None);
        assert!(started.elapsed() < long);
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn the_shell_decides_the_order_unless_a_terminal_added_folders() {
        let paths = |current: &str, login: &str| -> Vec<String> {
            let dirs = with_login_path(Some(OsStr::new(current)), Some(OsStr::new(login)));
            dirs.iter().map(|dir| dir.display().to_string()).collect()
        };
        assert_eq!(
            paths("/usr/bin:/bin", "/mise:/usr/bin:/bin"),
            ["/mise", "/usr/bin", "/bin"]
        );
        assert_eq!(paths("/venv:/bin", "/mise:/bin")[..2], ["/venv", "/bin"]);
        assert_eq!(
            with_login_path(Some(OsStr::new("/bin")), None),
            [PathBuf::from("/bin")]
        );
    }

    #[test]
    fn child_environment_finds_git_and_prefers_home_working_dir() {
        let home = temp_dir("home-git");
        let exe_dir = temp_dir("exe-git");
        let bin_dir = temp_dir("bin-git");
        write_executable(&bin_dir.join(executable_name("git")));
        let path_env = env::join_paths([&bin_dir]).unwrap();

        let child_env = prepare_child_environment(
            Some(path_env.as_os_str()),
            None,
            Some(&home),
            Some(&exe_dir),
        );
        assert_eq!(child_env.working_dir.as_deref(), Some(home.as_path()));
        assert_eq!(child_env.git, Some(bin_dir.join(executable_name("git"))));
        let _ = fs::remove_dir_all(home);
        let _ = fs::remove_dir_all(exe_dir);
        let _ = fs::remove_dir_all(bin_dir);
    }

    #[test]
    fn preferred_working_dir_falls_back_when_home_missing() {
        let missing = PathBuf::from("/definitely/not/a/dingo/home");
        let exe_dir = temp_dir("fallback-exe");
        assert_eq!(
            preferred_working_dir(Some(&missing), Some(&exe_dir)),
            Some(exe_dir.clone())
        );
        let _ = fs::remove_dir_all(exe_dir);
    }

    #[test]
    fn log_buffer_keeps_only_tail() {
        let mut log = LogBuffer::new(10);
        log.push(b"123456");
        log.push(b"7890abc");
        assert_eq!(log.text(), "4567890abc");
        log.push(b"X");
        assert_eq!(log.text(), "567890abcX");
        log.push(b"\n");
        assert_eq!(log.text(), "67890abcX");
    }

    #[test]
    fn log_reader_collects_output() {
        let log = Arc::new(Mutex::new(LogBuffer::new(1024)));
        let handle = spawn_log_reader(io::Cursor::new(b"hello\nworld".to_vec()), log.clone());
        handle.join().unwrap();
        let text = log.lock().unwrap().text();
        assert_eq!(text, "hello\nworld");
    }

    #[test]
    fn only_the_sidecars_own_report_makes_a_port_ready() {
        let report = "Dingo web UI listening on http://127.0.0.1:7878/ (Ctrl-C to stop)";
        assert!(reports_listening(report, 7878));
        assert!(!reports_listening(report, 787));
        // Another process took the port between the scan and the sidecar's bind.
        let bind_error = "error: cannot bind 127.0.0.1:7878: Address already in use";
        assert!(!reports_listening(bind_error, 7878));
        assert!(!reports_listening("", 7878));
    }

    #[test]
    fn wait_until_ready_succeeds_after_probe_turns_true() {
        let mut attempts = 0;
        let outcome = wait_until_ready(
            Duration::from_secs(1),
            Duration::from_millis(1),
            || {
                attempts += 1;
                attempts >= 3
            },
            || true,
        );
        assert_eq!(outcome, WaitOutcome::Ready);
    }

    #[test]
    fn wait_until_ready_aborts_when_process_stops() {
        let mut checks = 0;
        let outcome = wait_until_ready(
            Duration::from_secs(1),
            Duration::from_millis(1),
            || false,
            || {
                checks += 1;
                checks < 3
            },
        );
        assert_eq!(outcome, WaitOutcome::Aborted);
    }

    #[test]
    fn wait_until_ready_times_out() {
        let outcome = wait_until_ready(Duration::ZERO, Duration::from_millis(1), || false, || true);
        assert_eq!(outcome, WaitOutcome::TimedOut);
    }

    #[cfg(unix)]
    #[test]
    fn child_guard_terminates_spawned_process_group() {
        use std::os::unix::process::CommandExt;

        let mut command = Command::new("sleep");
        command.arg("30").process_group(0);
        let guard = ChildGuard::new(command.spawn().unwrap());
        let pid = guard.child.id() as i32;

        drop(guard);

        let alive = unsafe { libc::kill(pid, 0) } == 0;
        assert!(!alive, "child process {pid} should be terminated");
        // Another test can have a child of its own by now.
        assert_ne!(ACTIVE_CHILD_PROCESS_GROUP.load(Ordering::SeqCst), pid);
    }

    #[cfg(unix)]
    #[test]
    fn built_command_spawns_in_spaced_path_with_enriched_environment() {
        let root = temp_dir("spawn space");
        let bin_dir = root.join("bin dir");
        let work_dir = root.join("work dir");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(&work_dir).unwrap();
        let script = bin_dir.join("dingo");
        let capture = root.join("capture.txt");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$PWD\" \"$PATH\" \"$@\" > '{}'\n",
                capture.display()
            ),
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let child_env = ChildEnvironment {
            path: OsString::from("/usr/bin:/bin"),
            working_dir: Some(work_dir.clone()),
            git: None,
        };
        let mut child = build_web_command(&script, 7879, &child_env)
            .spawn()
            .unwrap();
        let status = child.wait().unwrap();
        assert!(status.success());
        let captured = fs::read_to_string(&capture).unwrap();
        let lines: Vec<&str> = captured.lines().collect();
        assert_eq!(
            fs::canonicalize(lines[0]).unwrap(),
            fs::canonicalize(&work_dir).unwrap()
        );
        assert_eq!(lines[1], "/usr/bin:/bin");
        assert_eq!(&lines[2..], ["web", "--port", "7879"]);
        let _ = fs::remove_dir_all(root);
    }
}
