#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod runtime;

use std::env;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;

use runtime::{
    binary_name, build_web_command, bundled_binary_path, classify_spawn_error, login_shell_path,
    normalize_web_url, prepare_child_environment, reports_listening, resolve_binary,
    select_web_port, spawn_log_reader, wait_until_ready, web_url, ChildEnvironment, ChildGuard,
    Failure, LogBuffer, ResolvedBinary, WaitOutcome, DEFAULT_WEB_PORT, LOG_CAPACITY, POLL_INTERVAL,
    WAIT_TIMEOUT, WEB_PORT_SCAN_ATTEMPTS,
};
use tauri::webview::{NewWindowResponse, PermissionKind, PermissionResponse};
use tauri::{Manager, WebviewWindowBuilder};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Starting,
    Ready,
    Error,
}

struct Inner {
    phase: Phase,
    stage: String,
    message: String,
    hint: String,
    generation: u64,
    child: Option<ChildGuard>,
    log: Arc<Mutex<LogBuffer>>,
    binary: Option<ResolvedBinary>,
    working_dir: Option<PathBuf>,
    git: Option<PathBuf>,
    path_env: Option<OsString>,
    port: Option<u16>,
    web_url: Option<String>,
    /// What the start page opens, with the access key. Not for the diagnostics.
    interface_url: Option<String>,
}

impl Default for Inner {
    fn default() -> Self {
        Self {
            phase: Phase::Starting,
            stage: "locating".to_owned(),
            message: String::new(),
            hint: String::new(),
            generation: 0,
            child: None,
            log: Arc::new(Mutex::new(LogBuffer::new(LOG_CAPACITY))),
            binary: None,
            working_dir: None,
            git: None,
            path_env: None,
            port: None,
            web_url: None,
            interface_url: None,
        }
    }
}

type Shared = Arc<Mutex<Inner>>;

fn lock_inner(shared: &Shared) -> MutexGuard<'_, Inner> {
    shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn log_text(log: &Arc<Mutex<LogBuffer>>) -> String {
    log.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .text()
}

fn expected_bundled_path() -> Option<PathBuf> {
    let exe = env::current_exe().ok()?;
    let dir = exe.parent()?;
    Some(bundled_binary_path(dir))
}

fn diagnostics_lines(inner: &Inner) -> Vec<String> {
    let mut lines = vec![format!(
        "Version: {} ({}/{})",
        env!("CARGO_PKG_VERSION"),
        env::consts::OS,
        env::consts::ARCH
    )];

    match &inner.binary {
        Some(binary) => lines.push(format!(
            "Dingo CLI: {} ({})",
            binary.path.display(),
            binary.source.label()
        )),
        None => {
            let expected = expected_bundled_path()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| format!("{} next to the app", binary_name()));
            lines.push(format!("Dingo CLI: not found yet (expected: {expected})"));
        }
    }

    if let Some(url) = &inner.web_url {
        lines.push(format!("Opened URL: {url}"));
    } else if let Some(port) = inner.port {
        lines.push(format!("Server URL: {}", web_url(port)));
    }

    if let Some(dir) = &inner.working_dir {
        lines.push(format!("Working directory: {}", dir.display()));
    }

    match &inner.git {
        Some(git) => lines.push(format!("Git: {}", git.display())),
        None if inner.path_env.is_some() => {
            lines.push("Git: not found in PATH".to_owned());
        }
        None => {}
    }

    if let Some(path_env) = &inner.path_env {
        lines.push(format!("PATH: {}", path_env.to_string_lossy()));
    }

    lines
}

fn status_json(shared: &Shared) -> String {
    let inner = lock_inner(shared);
    let state = match inner.phase {
        Phase::Starting => "starting",
        Phase::Ready => "ready",
        Phase::Error => "error",
    };
    serde_json::json!({
        "state": state,
        "stage": inner.stage,
        "url": inner.interface_url,
        "message": inner.message,
        "hint": inner.hint,
        "diagnostics": diagnostics_lines(&inner),
        "log": log_text(&inner.log),
    })
    .to_string()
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

fn update_attempt(shared: &Shared, generation: u64, update: impl FnOnce(&mut Inner)) {
    let mut inner = lock_inner(shared);
    if inner.generation == generation {
        update(&mut inner);
    }
}

fn set_stage(shared: &Shared, generation: u64, stage: &str) {
    update_attempt(shared, generation, |inner| {
        if inner.phase == Phase::Starting {
            inner.stage = stage.to_owned();
        }
    });
}

fn spawn_attempt(app: tauri::AppHandle, shared: Shared) {
    let log = Arc::new(Mutex::new(LogBuffer::new(LOG_CAPACITY)));
    let (generation, old_child) = {
        let mut inner = lock_inner(&shared);
        inner.generation = inner.generation.wrapping_add(1);
        inner.phase = Phase::Starting;
        inner.stage = "locating".to_owned();
        inner.message.clear();
        inner.hint.clear();
        inner.binary = None;
        inner.working_dir = None;
        inner.git = None;
        inner.path_env = None;
        inner.port = None;
        inner.web_url = None;
        inner.interface_url = None;
        inner.log = Arc::clone(&log);
        (inner.generation, inner.child.take())
    };
    if let Some(mut child) = old_child {
        child.terminate();
    }

    let thread_shared = Arc::clone(&shared);
    thread::spawn(move || run_attempt(app, thread_shared, generation, log));
}

fn run_attempt(app: tauri::AppHandle, shared: Shared, generation: u64, log: Arc<Mutex<LogBuffer>>) {
    if let Err(failure) = launch(&app, &shared, generation, &log) {
        let child = {
            let mut inner = lock_inner(&shared);
            if inner.generation != generation {
                None
            } else {
                inner.phase = Phase::Error;
                inner.stage = "error".to_owned();
                inner.message = failure.message;
                inner.hint = failure.hint;
                inner.child.take()
            }
        };
        if let Some(mut child) = child {
            child.terminate();
        }
    }
}

fn tauri_home(app: &tauri::AppHandle) -> Option<PathBuf> {
    app.path().home_dir().ok()
}

fn launch(
    app: &tauri::AppHandle,
    shared: &Shared,
    generation: u64,
    log: &Arc<Mutex<LogBuffer>>,
) -> Result<(), Failure> {
    if let Some(raw_url) = env::var("DINGO_WEB_URL")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    {
        set_stage(shared, generation, "opening");
        let url = normalize_web_url(&raw_url).map_err(|error| {
            Failure::new(error, "Check DINGO_WEB_URL, or unset it for development.")
        })?;
        update_attempt(shared, generation, |inner| {
            // The fragment can hold the access key, and diagnostics are meant to be shared.
            inner.web_url = url.split('#').next().map(str::to_owned);
        });
        if !attempt_is_current(shared, generation) {
            return Ok(());
        }
        hand_over(shared, generation, url);
        return Ok(());
    }

    let current_exe = env::current_exe().ok();
    let exe_dir = current_exe.as_deref().and_then(Path::parent);
    let home = tauri_home(app);
    let bin_override = env::var_os("DINGO_BIN");
    let path_env = env::var_os("PATH");

    let binary = resolve_binary(exe_dir, bin_override.as_deref(), path_env.as_deref())?;
    let child_env: ChildEnvironment = prepare_child_environment(
        path_env.as_deref(),
        login_shell_path().as_deref(),
        home.as_deref(),
        exe_dir,
    );

    update_attempt(shared, generation, |inner| {
        inner.binary = Some(binary.clone());
        inner.working_dir = child_env.working_dir.clone();
        inner.git = child_env.git.clone();
        inner.path_env = Some(child_env.path.clone());
    });
    set_stage(shared, generation, "starting");

    let port = select_web_port(DEFAULT_WEB_PORT, WEB_PORT_SCAN_ATTEMPTS).map_err(|error| {
        Failure::new(
            format!("No free local port found: {error}"),
            "Close other apps and retry.",
        )
    })?;
    update_attempt(shared, generation, |inner| {
        inner.port = Some(port);
    });

    let command = build_web_command(&binary.path, port, &child_env);
    let (mut guard, key) = start_sidecar(command, &binary, log)?;

    {
        let mut inner = lock_inner(shared);
        if inner.generation != generation {
            drop(inner);
            guard.terminate();
            return Ok(());
        }
        inner.child = Some(guard);
        inner.stage = "waiting".to_owned();
    }

    match wait_for_sidecar(shared, generation, log, port) {
        WaitOutcome::Ready => {
            if !attempt_is_current(shared, generation) {
                return Ok(());
            }
            let url = format!("{}#bot-editor={key}", web_url(port));
            hand_over(shared, generation, url);
            Ok(())
        }
        WaitOutcome::Aborted => {
            let (current, exit_description): (bool, Option<String>) = {
                let mut inner = lock_inner(shared);
                if inner.generation != generation {
                    (false, None)
                } else {
                    let description = inner
                        .child
                        .as_mut()
                        .and_then(|child| child.try_wait().ok().flatten())
                        .map(|status| runtime::describe_exit_status(&status));
                    (true, description)
                }
            };
            if !current {
                return Ok(());
            }
            let reason = exit_description
                .map(|value| format!(" ({value})"))
                .unwrap_or_default();
            Err(Failure::new(
                format!("Dingo web server exited before it was ready{reason}."),
                "Check the server output in Technical details. If the problem persists, restart \
                 Dingo or run `dingo doctor`.",
            ))
        }
        WaitOutcome::TimedOut => Err(Failure::new(
            format!(
                "Dingo web server did not respond at http://127.0.0.1:{port}/ within {} seconds.",
                WAIT_TIMEOUT.as_secs()
            ),
            "Retry. If the problem persists, close other Dingo processes and share the \
             technical details.",
        )),
    }
}

/// Starts `dingo web` with a new access key. The key goes over a private pipe,
/// never in argv or logs, because other accounts can read those.
fn start_sidecar(
    mut command: Command,
    binary: &ResolvedBinary,
    log: &Arc<Mutex<LogBuffer>>,
) -> Result<(ChildGuard, uuid::Uuid), Failure> {
    let key = uuid::Uuid::new_v4();
    let child = command
        .env("DINGO_EDITOR_STDIN", "desktop")
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|error| classify_spawn_error(&error, &binary.path, binary.source))?;
    let mut guard = ChildGuard::new(child);

    if let Some(mut pipe) = guard.child_mut().stdin.take() {
        writeln!(pipe, "{key}").map_err(|_| {
            Failure::new(
                "Could not start the bot editing session.".to_owned(),
                "Check your Dingo version.".to_owned(),
            )
        })?;
    }
    if let Some(stdout) = guard.child_mut().stdout.take() {
        let _ = spawn_log_reader(stdout, Arc::clone(log));
    }
    if let Some(stderr) = guard.child_mut().stderr.take() {
        let _ = spawn_log_reader(stderr, Arc::clone(log));
    }
    Ok((guard, key))
}

/// Waits until the running sidecar reports that it owns `port`.
fn wait_for_sidecar(
    shared: &Shared,
    generation: u64,
    log: &Arc<Mutex<LogBuffer>>,
    port: u16,
) -> WaitOutcome {
    wait_until_ready(
        WAIT_TIMEOUT,
        POLL_INTERVAL,
        || reports_listening(&log_text(log), port),
        || {
            let mut inner = lock_inner(shared);
            if inner.generation != generation {
                return false;
            }
            match inner.child.as_mut() {
                Some(child) => matches!(child.try_wait(), Ok(None)),
                None => false,
            }
        },
    )
}

fn attempt_is_current(shared: &Shared, generation: u64) -> bool {
    let inner = lock_inner(shared);
    inner.generation == generation && inner.phase == Phase::Starting
}

/// The start page opens `url` as soon as it sees it, see `desktop/dist/index.html`. It replaces
/// itself, so that the back button of a mouse does not return to a page with nothing to wait for.
fn hand_over(shared: &Shared, generation: u64, url: String) {
    update_attempt(shared, generation, |inner| {
        inner.phase = Phase::Ready;
        inner.stage = "ready".to_owned();
        inner.message.clear();
        inner.hint.clear();
        inner.interface_url = Some(url);
    });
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

/// WebKitGTK hides `navigator.mediaDevices` from pages until this setting is on. It belongs to the
/// window, so the pages that replace the start page have it too. WebRTC stays off.
#[cfg(target_os = "linux")]
fn turn_on_microphone(window: &tauri::WebviewWindow) -> tauri::Result<()> {
    use webkit2gtk::{SettingsExt, WebViewExt};
    window.with_webview(|webview| {
        if let Some(settings) = webview.inner().settings() {
            settings.set_enable_media_stream(true);
        }
    })
}

/// WebKitGTK lets PulseAudio choose how much sound comes at once. That can be two seconds, of which
/// the page then hears half a second. PipeWire is not affected.
#[cfg(target_os = "linux")]
fn ask_for_sound_in_small_pieces() {
    const NAME: &str = "PULSE_LATENCY_MSEC";
    if env::var_os(NAME).is_none() {
        env::set_var(NAME, "60");
    }
}

fn main() {
    #[cfg(target_os = "linux")]
    ask_for_sound_in_small_pieces();
    #[cfg(unix)]
    runtime::install_termination_signal_handlers();
    let shared: Shared = Arc::new(Mutex::new(Inner::default()));
    let setup_shared = Arc::clone(&shared);
    let window_shared = Arc::clone(&shared);
    let run_shared = Arc::clone(&shared);

    let app = tauri::Builder::default()
        .manage(shared)
        .invoke_handler(tauri::generate_handler![startup_status, retry_start])
        .on_permission_request(|_, kind| match kind {
            // The window shows only Dingo's own page, which asks for the microphone when you
            // press the dictation button. macOS and Windows still apply their own privacy
            // setting. The web view would ask a second time, on macOS after every start, and on
            // Windows its question can stay unseen and leave the button waiting. On Linux it
            // would not ask at all, but refuse.
            PermissionKind::Microphone => PermissionResponse::Allow,
            _ => PermissionResponse::Default,
        })
        .setup(move |app| {
            // Built here, not from the configuration, to say what a link to a web page does.
            // Without a handler nothing happens on macOS.
            let config = &app.config().app.windows[0];
            #[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
            let window = WebviewWindowBuilder::from_config(app.handle(), config)?
                .on_new_window(|url, _| {
                    runtime::open_in_browser(url.as_str());
                    NewWindowResponse::Deny
                })
                .build()?;
            #[cfg(target_os = "linux")]
            turn_on_microphone(&window)?;
            spawn_attempt(app.handle().clone(), Arc::clone(&setup_shared));
            Ok(())
        })
        .on_window_event(move |window, event| {
            if window.label() == "main" && matches!(event, tauri::WindowEvent::Destroyed) {
                stop_child(&window_shared);
            }
        })
        .build(tauri::generate_context!())
        .expect("failed to build the Dingo desktop app");

    app.run(move |_app_handle, event| {
        if matches!(
            event,
            tauri::RunEvent::ExitRequested { .. } | tauri::RunEvent::Exit
        ) {
            stop_child(&run_shared);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use runtime::BinarySource;

    #[test]
    fn status_json_reports_phase_stage_and_diagnostics() {
        let shared: Shared = Arc::new(Mutex::new(Inner::default()));
        let starting = status_json(&shared);
        assert!(starting.contains("\"starting\""));
        assert!(starting.contains("\"stage\":\"locating\""));
        assert!(starting.contains("\"diagnostics\""));
        assert!(starting.contains("Version:"));

        {
            let mut inner = lock_inner(&shared);
            inner.phase = Phase::Error;
            inner.stage = "error".to_owned();
            inner.message = "boom".to_owned();
            inner.hint = "try again".to_owned();
            inner.binary = Some(ResolvedBinary::new(
                PathBuf::from("/Applications/Dingo.app/Contents/MacOS/dingo"),
                BinarySource::Bundled,
            ));
            inner
                .log
                .lock()
                .unwrap()
                .push(b"sqlite error: disk full\n".as_slice());
        }
        let failed = status_json(&shared);
        assert!(failed.contains("\"error\""));
        assert!(failed.contains("\"stage\":\"error\""));
        assert!(failed.contains("boom"));
        assert!(failed.contains("try again"));
        assert!(failed.contains("sqlite error: disk full"));
        assert!(failed.contains("bundled with the app"));
    }

    /// A sidecar that runs `script` in place of the real `dingo web --port <port>`.
    /// Returns how the wait for it ended, its output and the key it was given.
    #[cfg(unix)]
    fn start_fake_sidecar(name: &str, script: &str, port: u16) -> (WaitOutcome, String, String) {
        let dir = env::temp_dir().join(format!("dingo-sidecar-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // `sh web --port <port>` reads this file from the working directory.
        std::fs::write(dir.join("web"), script).unwrap();
        let binary = ResolvedBinary::new(PathBuf::from("/bin/sh"), BinarySource::Bundled);
        let child_env = ChildEnvironment {
            path: OsString::from("/usr/bin:/bin"),
            working_dir: Some(dir.clone()),
            git: None,
        };

        let log = Arc::new(Mutex::new(LogBuffer::new(LOG_CAPACITY)));
        let command = build_web_command(&binary.path, port, &child_env);
        let (guard, key) = start_sidecar(command, &binary, &log).unwrap();
        let shared: Shared = Arc::new(Mutex::new(Inner::default()));
        lock_inner(&shared).child = Some(guard);
        let outcome = wait_for_sidecar(&shared, 0, &log, port);

        stop_child(&shared);
        let _ = std::fs::remove_dir_all(dir);
        let output = log_text(&log);
        (outcome, output, key.to_string())
    }

    /// Between the port scan and the sidecar's bind, another account can take the
    /// port. The window must then not open, because its URL carries the key.
    #[cfg(unix)]
    #[test]
    fn a_stranger_who_answers_on_the_port_does_not_make_the_sidecar_ready() {
        use std::io::Read;
        use std::sync::atomic::{AtomicUsize, Ordering};
        static CONTACTS: AtomicUsize = AtomicUsize::new(0);
        let stranger = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = stranger.local_addr().unwrap().port();
        thread::spawn(move || {
            for mut client in stranger.incoming().flatten() {
                CONTACTS.fetch_add(1, Ordering::SeqCst);
                let _ = client.read(&mut [0; 1024]);
                let _ = client.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
            }
        });

        let (outcome, output, _) = start_fake_sidecar(
            "refused",
            "echo \"error: cannot bind 127.0.0.1:$2: Address already in use\" >&2\n\
             sleep 0.5\nexit 1\n",
            port,
        );

        assert_eq!(outcome, WaitOutcome::Aborted, "{output}");
        assert_eq!(CONTACTS.load(Ordering::SeqCst), 0, "the stranger was asked");
    }

    #[cfg(unix)]
    #[test]
    fn the_sidecar_gets_its_key_on_stdin_and_reports_its_own_port() {
        let (outcome, output, key) = start_fake_sidecar(
            "ready",
            "read -r key\necho \"key=$key argv=$* parent=$DINGO_EDITOR_STDIN\"\n\
             echo \"Dingo web UI listening on http://127.0.0.1:$2/ (Ctrl-C to stop)\"\n\
             exec sleep 30\n",
            7878,
        );

        assert_eq!(outcome, WaitOutcome::Ready, "{output}");
        let first = output.lines().next().unwrap();
        assert_eq!(first, format!("key={key} argv=--port 7878 parent=desktop"));
    }

    #[test]
    fn the_start_page_gets_the_private_link_and_the_diagnostics_do_not() {
        let shared: Shared = Arc::new(Mutex::new(Inner::default()));
        let link = "http://127.0.0.1:7878/#bot-editor=secret";
        hand_over(&shared, 7, link.to_owned());
        assert!(!status_json(&shared).contains("secret"), "an old attempt");

        hand_over(&shared, 0, link.to_owned());
        let status: serde_json::Value = serde_json::from_str(&status_json(&shared)).unwrap();
        assert_eq!(status["state"], "ready");
        assert_eq!(status["url"], link);
        assert!(!status["diagnostics"].to_string().contains("secret"));
    }

    #[test]
    fn stop_child_invalidates_in_flight_attempt() {
        let shared: Shared = Arc::new(Mutex::new(Inner::default()));
        {
            let mut inner = lock_inner(&shared);
            inner.generation = 4;
            inner.phase = Phase::Starting;
        }
        stop_child(&shared);
        let inner = lock_inner(&shared);
        assert_eq!(inner.generation, 5);
        assert!(inner.child.is_none());
    }
}
