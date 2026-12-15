use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use tauri::Manager;

const WAIT_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(120);
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_millis(250);
const HTTP_IO_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Starting,
    Ready,
    Error,
}

struct Inner {
    phase: Phase,
    message: String,
    generation: u64,
    child: Option<ChildGuard>,
}

impl Default for Inner {
    fn default() -> Self {
        Self {
            phase: Phase::Starting,
            message: String::new(),
            generation: 0,
            child: None,
        }
    }
}

type Shared = Arc<Mutex<Inner>>;

struct ChildGuard {
    child: Child,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self { child }
    }

    fn child_mut(&mut self) -> &mut Child {
        &mut self.child
    }

    fn terminate(&mut self) {
        #[cfg(unix)]
        {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }

            let process_group = -(self.child.id() as i32);
            let _ = unsafe { libc::kill(process_group, libc::SIGTERM) };

            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                match self.child.try_wait() {
                    Ok(Some(_)) => return,
                    Ok(None) if Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(25));
                    }
                    _ => break,
                }
            }

            let _ = unsafe { libc::kill(process_group, libc::SIGKILL) };
            let _ = self.child.wait();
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

#[derive(Debug, PartialEq, Eq)]
enum WaitOutcome {
    Ready,
    Aborted,
    TimedOut,
}

fn find_free_port() -> io::Result<u16> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    Ok(listener.local_addr()?.port())
}

fn web_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/")
}

fn env_web_url() -> Option<String> {
    env::var("DINGO_WEB_URL")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn normalize_web_url(raw: &str) -> Result<String, String> {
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

fn binary_name() -> &'static str {
    if cfg!(windows) {
        "dingo.exe"
    } else {
        "dingo"
    }
}

fn is_executable_file(path: &Path) -> bool {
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

fn dingo_binary(
    exe_dir: Option<&Path>,
    bin_override: Option<&OsStr>,
    path_env: Option<&OsStr>,
) -> Result<PathBuf, String> {
    if let Some(raw) = bin_override {
        let trimmed = raw.to_string_lossy();
        let trimmed = trimmed.trim();
        if trimmed.is_empty() {
            return Err("DINGO_BIN boş olamaz. `dingo` ikilisinin tam yolunu belirtin.".to_owned());
        }
        let path = PathBuf::from(trimmed);
        if is_executable_file(&path) {
            return Ok(path);
        }
        return Err(format!(
            "DINGO_BIN ile verilen dosya bulunamadı veya çalıştırılamıyor: {}",
            path.display()
        ));
    }

    if let Some(dir) = exe_dir {
        let sibling = dir.join(binary_name());
        if is_executable_file(&sibling) {
            return Ok(sibling);
        }
    }

    if let Some(path_env) = path_env {
        if let Some(found) = env::split_paths(path_env)
            .map(|dir| dir.join(binary_name()))
            .find(|candidate| is_executable_file(candidate))
        {
            return Ok(found);
        }
    }

    Err(format!(
        "`{}` bulunamadı. Dingo ikilisini bu uygulamanın yanına koyun, PATH'e ekleyin veya \
         DINGO_BIN ile tam yolunu belirtin.",
        binary_name()
    ))
}

fn find_dingo_binary() -> Result<PathBuf, String> {
    let override_value = env::var_os("DINGO_BIN");
    let current_exe = env::current_exe().ok();
    let path_env = env::var_os("PATH");

    dingo_binary(
        current_exe.as_deref().and_then(Path::parent),
        override_value.as_deref(),
        path_env.as_deref(),
    )
}

fn build_web_command(binary: &Path, port: u16) -> Command {
    let mut command = Command::new(binary);
    command
        .args(["web", "--port", &port.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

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

fn is_http_ready(port: u16) -> bool {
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

fn wait_until_ready<F, C>(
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

fn lock_inner(shared: &Shared) -> MutexGuard<'_, Inner> {
    shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn stop_child(shared: &Shared) {
    let child = {
        let mut inner = lock_inner(shared);
        inner.generation = inner.generation.wrapping_add(1);
        inner.child.take()
    };
    if let Some(mut child) = child {
        child.terminate();
    }
}

fn status_json(shared: &Shared) -> String {
    let inner = lock_inner(shared);
    let state = match inner.phase {
        Phase::Starting => "starting",
        Phase::Ready => "ready",
        Phase::Error => "error",
    };
    serde_json::json!({ "state": state, "message": inner.message }).to_string()
}

fn spawn_attempt(app: tauri::AppHandle, shared: Shared) {
    let (generation, old_child) = {
        let mut inner = lock_inner(&shared);
        inner.generation = inner.generation.wrapping_add(1);
        inner.phase = Phase::Starting;
        inner.message.clear();
        (inner.generation, inner.child.take())
    };
    if let Some(mut child) = old_child {
        child.terminate();
    }

    let thread_shared = Arc::clone(&shared);
    thread::spawn(move || run_attempt(app, thread_shared, generation));
}

fn run_attempt(app: tauri::AppHandle, shared: Shared, generation: u64) {
    if let Err(error) = launch(&app, &shared, generation) {
        let child = {
            let mut inner = lock_inner(&shared);
            if inner.generation != generation {
                None
            } else {
                inner.phase = Phase::Error;
                inner.message = error;
                inner.child.take()
            }
        };
        if let Some(mut child) = child {
            child.terminate();
        }
    }
}

fn launch(app: &tauri::AppHandle, shared: &Shared, generation: u64) -> Result<(), String> {
    if let Some(raw_url) = env_web_url() {
        let url = normalize_web_url(&raw_url)?;
        navigate_to(app, &url)?;
        let mut inner = lock_inner(shared);
        if inner.generation == generation {
            inner.phase = Phase::Ready;
            inner.message.clear();
        }
        return Ok(());
    }

    let port =
        find_free_port().map_err(|error| format!("Boş bir loopback portu bulunamadı: {error}"))?;
    let binary = find_dingo_binary()?;
    let child = build_web_command(&binary, port).spawn().map_err(|error| {
        format!(
            "Dingo web sunucusu başlatılamadı ({}): {error}",
            binary.display()
        )
    })?;
    let mut guard = ChildGuard::new(child);

    {
        let mut inner = lock_inner(shared);
        if inner.generation != generation {
            drop(inner);
            guard.terminate();
            return Ok(());
        }
        inner.child = Some(guard);
    }

    let outcome = wait_until_ready(
        WAIT_TIMEOUT,
        POLL_INTERVAL,
        || is_http_ready(port),
        || {
            let mut inner = lock_inner(shared);
            if inner.generation != generation {
                return false;
            }
            match inner.child.as_mut() {
                Some(child) => matches!(child.child_mut().try_wait(), Ok(None)),
                None => false,
            }
        },
    );

    match outcome {
        WaitOutcome::Ready => {
            let url = web_url(port);
            navigate_to(app, &url)?;
            let mut inner = lock_inner(shared);
            if inner.generation == generation {
                inner.phase = Phase::Ready;
                inner.message.clear();
            }
            Ok(())
        }
        WaitOutcome::Aborted => {
            let inner = lock_inner(shared);
            if inner.generation != generation {
                Ok(())
            } else {
                Err(format!(
                    "Dingo web sunucusu http://127.0.0.1:{port}/ adresinde başlamadan kapandı."
                ))
            }
        }
        WaitOutcome::TimedOut => Err(format!(
            "Dingo web sunucusu {} saniye içinde http://127.0.0.1:{port}/ adresinde yanıt vermedi.",
            WAIT_TIMEOUT.as_secs()
        )),
    }
}

fn navigate_to(app: &tauri::AppHandle, url: &str) -> Result<(), String> {
    let parsed = tauri::Url::parse(url)
        .map_err(|error| format!("Açılacak adres ayrıştırılamadı ({url}): {error}"))?;
    let window = app
        .get_webview_window("main")
        .ok_or_else(|| "Ana Dingo penceresi bulunamadı.".to_owned())?;
    window
        .navigate(parsed)
        .map_err(|error| format!("Dingo arayüzü açılamadı: {error}"))
}

#[tauri::command]
fn startup_status(state: tauri::State<'_, Shared>) -> String {
    status_json(&state)
}

#[tauri::command]
fn retry_start(app: tauri::AppHandle) -> Result<(), String> {
    let shared = app.state::<Shared>().inner().clone();
    spawn_attempt(app, shared);
    Ok(())
}

fn main() {
    let shared: Shared = Arc::new(Mutex::new(Inner::default()));
    let setup_shared = Arc::clone(&shared);
    let window_shared = Arc::clone(&shared);
    let run_shared = Arc::clone(&shared);

    let app = tauri::Builder::default()
        .manage(shared)
        .invoke_handler(tauri::generate_handler![startup_status, retry_start])
        .setup(move |app| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.set_theme(Some(tauri::Theme::Dark));
                let _ = window.set_background_color(Some(tauri::window::Color(15, 17, 21, 255)));
            }
            spawn_attempt(app.handle().clone(), Arc::clone(&setup_shared));
            Ok(())
        })
        .on_window_event(move |window, event| {
            if window.label() == "main" && matches!(event, tauri::WindowEvent::Destroyed) {
                stop_child(&window_shared);
            }
        })
        .build(tauri::generate_context!())
        .expect("Dingo masaüstü uygulaması oluşturulamadı");

    app.run(move |_app_handle, event| {
        if matches!(event, tauri::RunEvent::Exit) {
            stop_child(&run_shared);
        }
    });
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
        let command = build_web_command(Path::new("dingo"), 7878);
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, ["web", "--port", "7878"]);
    }

    #[test]
    fn binary_prefers_explicit_override() {
        let dir = temp_dir("override");
        let custom = dir.join("dingo-custom");
        write_executable(&custom);

        let sibling = dir.join("sibling");
        fs::create_dir_all(&sibling).unwrap();
        write_executable(&sibling.join(binary_name()));

        let found = dingo_binary(
            Some(&sibling),
            Some(custom.as_os_str()),
            Some(OsStr::new("")),
        )
        .unwrap();
        assert_eq!(found, custom);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn binary_falls_back_to_sibling_then_path() {
        let dir = temp_dir("sibling");
        let sibling = dir.join(binary_name());
        write_executable(&sibling);

        assert_eq!(dingo_binary(Some(&dir), None, None).unwrap(), sibling);

        let empty = dir.join("empty");
        fs::create_dir_all(&empty).unwrap();
        let path_env = env::join_paths([&empty]).unwrap();
        assert!(dingo_binary(Some(&empty), None, Some(path_env.as_os_str())).is_err());

        let path_env = env::join_paths([&dir, &empty]).unwrap();
        assert_eq!(
            dingo_binary(Some(&empty), None, Some(path_env.as_os_str())).unwrap(),
            sibling
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn missing_override_is_rejected() {
        let dir = temp_dir("missing");
        let missing = dir.join("nope");
        let error = dingo_binary(Some(&dir), Some(missing.as_os_str()), None).unwrap_err();
        assert!(error.contains("DINGO_BIN"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn missing_binary_reports_actionable_error() {
        let dir = temp_dir("notfound");
        let empty_path: OsString = OsString::new();
        let error = dingo_binary(Some(&dir), None, Some(empty_path.as_os_str())).unwrap_err();
        assert!(error.contains("bulunamadı"));
        assert!(error.contains("DINGO_BIN"));
        let _ = fs::remove_dir_all(dir);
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

    #[test]
    fn status_json_reports_phase_and_message() {
        let shared: Shared = Arc::new(Mutex::new(Inner::default()));
        let starting = status_json(&shared);
        assert!(starting.contains("\"starting\""));

        {
            let mut inner = lock_inner(&shared);
            inner.phase = Phase::Error;
            inner.message = "boom".to_owned();
        }
        let failed = status_json(&shared);
        assert!(failed.contains("\"error\""));
        assert!(failed.contains("boom"));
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
    }
}
