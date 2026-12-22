//! Process, environment and binary-resolution helpers for the Dingo desktop shell.
//!
//! These helpers are deliberately independent from Tauri so they can be unit
//! tested without a window or webview.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
#[cfg(unix)]
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub const WAIT_TIMEOUT: Duration = Duration::from_secs(15);
pub const POLL_INTERVAL: Duration = Duration::from_millis(120);
pub const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_millis(250);
pub const HTTP_IO_TIMEOUT: Duration = Duration::from_millis(500);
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
            Self::Bundled => "uygulamaya gömülü",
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
    if !metadata.is_file() {
        return false;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }

    #[cfg(not(unix))]
    {
        true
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
            "Dingo CLI geliştirme yer tutucusu henüz gerçek ikiliyle değiştirilmedi: {}",
            path.display()
        ),
        "Geliştirme için DINGO_BIN ayarlayın veya `cargo run --manifest-path \
         desktop/scripts/prepare-sidecar/Cargo.toml` çalıştırıp yeniden deneyin. Paketlenmiş \
         uygulamada bu dosya gerçek dingo ikilisi olmalıdır.",
    )
}

fn override_failure(message: impl Into<String>) -> Failure {
    Failure::new(
        message,
        "DINGO_BIN değişkenini kaldırın veya geçerli bir `dingo` ikilisi yoluna ayarlayın.",
    )
}

fn missing_binary_failure(bundled_path: Option<&Path>) -> Failure {
    let expected = bundled_path
        .map(|path| format!(" Beklenen paket konumu: {}", path.display()))
        .unwrap_or_default();
    Failure::new(
        format!("Dingo CLI (dingo) bulunamadı.{expected}"),
        "Uygulama paketi eksik veya bozuk olabilir; uygulamayı yeniden yükleyin. Kaynaktan \
         çalıştırıyorsanız `dingo` ikilisini PATH'e ekleyin veya DINGO_BIN ile tam yolunu belirtin.",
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
            return Err(override_failure("DINGO_BIN boş olamaz."));
        }
        let path = PathBuf::from(trimmed);
        if is_executable_file(&path) {
            if is_placeholder_file(&path) {
                return Err(placeholder_failure(&path));
            }
            return Ok(ResolvedBinary::new(path, BinarySource::Override));
        }
        return Err(override_failure(format!(
            "DINGO_BIN ile verilen dosya bulunamadı veya çalıştırılamıyor: {}",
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

fn node_bin_dirs(home: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();

    let nvm_versions = home.join(".nvm").join("versions").join("node");
    if let Ok(entries) = fs::read_dir(nvm_versions) {
        let mut versions: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path().join("bin"))
            .filter(|bin| bin.is_dir())
            .collect();
        versions.sort();
        dirs.extend(versions);
    }

    let fnm_versions = home
        .join(".local")
        .join("share")
        .join("fnm")
        .join("node-versions");
    if let Ok(entries) = fs::read_dir(fnm_versions) {
        let mut versions: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path().join("installation").join("bin"))
            .filter(|bin| bin.is_dir())
            .collect();
        versions.sort();
        dirs.extend(versions);
    }

    dirs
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
        #[cfg(windows)]
        candidates.push(home.join("scoop").join("shims"));
        candidates.extend(node_bin_dirs(home));
    }

    candidates
}

pub fn augmented_path(
    current: Option<&OsStr>,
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

    if let Some(current) = current {
        for path in env::split_paths(current) {
            push(path);
        }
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
    home: Option<&Path>,
    exe_dir: Option<&Path>,
) -> ChildEnvironment {
    let path = augmented_path(current_path, home, exe_dir);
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
    for offset in 0..attempts {
        let Some(port) = start.checked_add(offset) else {
            break;
        };
        if let Ok(listener) = TcpListener::bind((Ipv4Addr::LOCALHOST, port)) {
            drop(listener);
            return Ok(port);
        }
    }
    find_free_port()
}

pub fn web_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/")
}

pub fn normalize_web_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("DINGO_WEB_URL boş olamaz.".to_owned());
    }

    let candidate = if trimmed.contains("://") {
        trimmed.to_owned()
    } else {
        format!("http://{trimmed}")
    };

    let parsed = tauri::Url::parse(&candidate)
        .map_err(|error| format!("DINGO_WEB_URL ayrıştırılamadı: {error}"))?;

    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(format!(
                "DINGO_WEB_URL yalnızca http veya https olabilir (verilen: {other})."
            ));
        }
    }

    if parsed.host_str().is_none() {
        return Err("DINGO_WEB_URL bir sunucu adı içermiyor.".to_owned());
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
            format!("Dingo CLI bu bilgisayarın mimarisiyle uyumlu değil veya bozuk: {display}"),
            "Bu bilgisayar ve işletim sistemi için doğru Dingo paketini yeniden yükleyin. \
             Kaynaktan çalıştırıyorsanız `dingo` ikilisini bu makine için yeniden derleyin.",
        );
    }

    match error.kind() {
        io::ErrorKind::NotFound => {
            let hint = match source {
                BinarySource::Bundled => {
                    "Uygulama paketindeki dingo ikilisi eksik veya taşınmış. Uygulamayı \
                     yeniden yükleyin."
                }
                BinarySource::Override => {
                    "DINGO_BIN ile verilen dosyanın var olduğunu kontrol edin veya değişkeni \
                     kaldırın."
                }
                BinarySource::Path => {
                    "`dingo` ikilisini PATH'e ekleyin veya geliştirme için DINGO_BIN ayarlayın."
                }
            };
            Failure::new(
                format!("Dingo CLI başlatılamadı; dosya bulunamadı: {display}"),
                hint,
            )
        }
        io::ErrorKind::PermissionDenied => {
            let hint = match source {
                BinarySource::Bundled => {
                    "Uygulama paketini yeniden yükleyin. Sorun sürerse uygulamayı bu platform \
                     için yeniden paketleyin."
                }
                _ => "Dosyanın çalıştırma iznini kontrol edin veya DINGO_BIN yolunu değiştirin.",
            };
            Failure::new(
                format!("Dingo CLI başlatılamadı; çalıştırma izni yok: {display}"),
                hint,
            )
        }
        _ => {
            let hint = match source {
                BinarySource::Bundled => {
                    "Uygulamayı yeniden yükleyin. Sorun sürerse aşağıdaki tanılama bilgilerini \
                     kaydedip yeniden deneyin."
                }
                _ => "DINGO_BIN yolunu ve dosya izinlerini kontrol edin.",
            };
            Failure::new(
                format!("Dingo CLI başlatılamadı ({display}): {error}"),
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

pub fn is_http_ready(port: u16) -> bool {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let Ok(mut stream) = TcpStream::connect_timeout(&address, HTTP_CONNECT_TIMEOUT) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(HTTP_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HTTP_IO_TIMEOUT));

    let request = format!("GET / HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n");
    if stream.write_all(request.as_bytes()).is_err() {
        return false;
    }

    let mut buffer = [0_u8; 64];
    match stream.read(&mut buffer) {
        Ok(read) if read > 0 => buffer[..read].starts_with(b"HTTP/"),
        _ => false,
    }
}

pub fn describe_exit_status(status: &ExitStatus) -> String {
    if let Some(code) = status.code() {
        return format!("çıkış kodu {code}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return format!("sinyal {signal}");
        }
    }
    "bilinmeyen durum".to_owned()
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

#[cfg(test)]
mod tests {
    use super::*;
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
        let port = find_free_port().unwrap();
        assert_eq!(select_web_port(port, WEB_PORT_SCAN_ATTEMPTS).unwrap(), port);
    }

    #[test]
    fn web_port_skips_busy_port_and_falls_back_when_range_is_full() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let busy = listener.local_addr().unwrap().port();

        let next = select_web_port(busy, WEB_PORT_SCAN_ATTEMPTS).unwrap();
        assert_ne!(next, busy);
        TcpListener::bind((Ipv4Addr::LOCALHOST, next)).unwrap();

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
        assert!(error.message.contains("yer tutucusu"));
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
        assert!(error.message.contains("bulunamadı"));
        assert!(error
            .message
            .contains(&dir.join(binary_name()).display().to_string()));
        assert!(error.hint.contains("yeniden yükleyin"));
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn spawn_error_for_wrong_architecture_is_actionable() {
        let binary = Path::new("/Applications/Dingo.app/Contents/MacOS/dingo");
        let error = io::Error::from_raw_os_error(8);
        let failure = classify_spawn_error(&error, binary, BinarySource::Bundled);
        assert!(failure.message.contains("uyumlu değil"));
        assert!(failure.hint.contains("yeniden yükleyin"));
    }

    #[cfg(windows)]
    #[test]
    fn spawn_error_for_wrong_architecture_is_actionable_on_windows() {
        let binary = Path::new(r"C:\Program Files\Dingo\dingo.exe");
        let error = io::Error::from_raw_os_error(193);
        let failure = classify_spawn_error(&error, binary, BinarySource::Bundled);
        assert!(failure.message.contains("uyumlu değil"));
        assert!(failure.hint.contains("yeniden yükleyin"));
    }

    #[test]
    fn spawn_error_for_missing_bundled_cli_recommends_reinstall() {
        let binary = Path::new("/Applications/Dingo.app/Contents/MacOS/dingo");
        let error = io::Error::new(io::ErrorKind::NotFound, "not found");
        let failure = classify_spawn_error(&error, binary, BinarySource::Bundled);
        assert!(failure.message.contains("bulunamadı"));
        assert!(failure.hint.contains("yeniden yükleyin"));
    }

    #[test]
    fn augmented_path_keeps_existing_and_adds_gui_locations() {
        let home = temp_dir("home");
        fs::create_dir_all(home.join(".nvm/versions/node/v22.23.3/bin")).unwrap();
        fs::create_dir_all(home.join(".nvm/versions/node/v20.11.0/bin")).unwrap();
        let exe_dir = temp_dir("exe");
        let current = env::join_paths([Path::new("/usr/bin"), Path::new("/bin")]).unwrap();

        let augmented = augmented_path(Some(current.as_os_str()), Some(&home), Some(&exe_dir));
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
    fn child_environment_finds_git_and_prefers_home_working_dir() {
        let home = temp_dir("home-git");
        let exe_dir = temp_dir("exe-git");
        let bin_dir = temp_dir("bin-git");
        write_executable(&bin_dir.join(executable_name("git")));
        let path_env = env::join_paths([&bin_dir]).unwrap();

        let child_env =
            prepare_child_environment(Some(path_env.as_os_str()), Some(&home), Some(&exe_dir));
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
    fn http_probe_rejects_closed_port() {
        let port = find_free_port().unwrap();
        assert!(!is_http_ready(port));
    }

    #[test]
    fn http_probe_accepts_http_response() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buffer = [0_u8; 512];
                let _ = stream.read(&mut buffer);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        assert!(is_http_ready(port));
        server.join().unwrap();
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
        assert_eq!(ACTIVE_CHILD_PROCESS_GROUP.load(Ordering::SeqCst), 0);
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
