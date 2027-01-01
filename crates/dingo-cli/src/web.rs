//! Local full-featured web UI for Dingo orchestration (`dingo web` / `/web`).
//!
//! Serves a single embedded 3-column Dingo application plus REST JSON endpoints
//! over a loopback-only `TcpListener`. Read endpoints query SQLite directly for
//! low latency; mutating endpoints bridge to the Dingo daemon over `dingo.sock`
//! (auto-starting the daemon when needed).

mod access;
mod browser;
mod dictation;
mod dictation_live;
mod handover;
mod meetings;
mod page_run;
mod private_sessions;
mod rooms;
mod sound;
mod tts;
mod voice_packs;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use dingo_core::adapter::{AgentEvent, ProviderId};
use dingo_core::clock::now_ms;
use dingo_core::config::{discover_roles, EffortLevel, ProjectConfig};
use dingo_core::cost::{build_cost_dashboard, estimate_run_cost, PricingSource};
use dingo_core::diff_review::{
    load_diff_review, parse_unified_diff, save_diff_review, summarize_review, DiffFile,
    DiffReviewState, ReviewDecision,
};
use dingo_core::engine::RunStatus;
use dingo_core::inbox::{enqueue_from_user, load_inbox, pending_lane_counts};
use dingo_core::maintenance::{
    compute_maintenance_status, load_approved_maintenance_config, load_maintenance_config,
    load_maintenance_history, maintenance_config_path, record_maintenance_result,
    run_maintenance_check, save_maintenance_config, MaintenanceCategory, MaintenanceConfig,
};
use dingo_core::mcp::{
    discover_mcp_servers, is_repo_server_trusted, list_project_servers, remove_global_server,
    set_global_server_enabled, test_project_server, write_global_server, McpError, McpServerConfig,
};
use dingo_core::model_catalog::{self, ModelInfo};
use dingo_core::perf_score::build_perf_report;
use dingo_core::permissions::{ApprovalRequest, PermissionMode};
use dingo_core::private_chat::{self, UserText};
use dingo_core::private_view::{is_private, View};
use dingo_core::providers::{Facts, Provider, SignIn};
use dingo_core::retrospective::{
    format_retrospective_memory, generate_retrospective, RetrospectiveProposal,
};
use dingo_core::schedule::START_UNCONFIRMED;
use dingo_core::server::{
    is_daemon_running, load_persisted_role_overrides, socket_path, ClientEnvelope, ClientRequest,
    ServerEnvelope, ServerMessage, TakeBack, PROTOCOL_VERSION,
};
use dingo_core::skill_learning::{
    load_skill_candidates, run_manual_explore_with_options, save_skill_candidates, SkillCandidate,
};
use dingo_core::skill_recommend::recommend_skills;
use dingo_core::skills::{
    discover_skills, format_prioritized_skills_prompt, load_project_skill_preferences,
    resolve_skill_groups, save_project_skill_preferences, skill_scope, SkillPreferences,
};
use dingo_core::store::{
    MemoryEntry, MemoryKind, RunRecord, RuntimeRequestStatus, SqliteStore, StoredEvent,
};
#[cfg(test)]
use dingo_core::transport::LocalListener;
use dingo_core::transport::LocalStream;
use dingo_core::workflows::{self, WorkflowSpec};
use dingo_core::workspace::{
    self, branch_file_stats, diff_worktree_branch, resolve_diff_base, DiffBase, DiffBaseError,
    WorkspaceError,
};

pub(crate) use access::KEY_STDIN_ENV;
use access::{AccessKey, WebAccess, WebHost};

use crate::attach::{save_image_bytes, PasteImageError, MAX_IMAGE_BYTES};

/// Default loopback TCP port for the web UI.
pub const DEFAULT_PORT: u16 = 7878;

/// Upper bound on the request head (request line + headers) we accept per request.
const MAX_HEADER_BYTES: usize = 16 * 1024;

/// Upper bound on a JSON POST body (1 MiB).
const MAX_BODY_BYTES: usize = 1024 * 1024;

/// Extra slack on attachment bodies so a slightly oversized image reaches the
/// handler and gets a `413` instead of a dropped connection.
const ATTACHMENT_BODY_OVERHEAD: usize = 1024;

/// Upper bound on a raw attachment POST body.
const MAX_ATTACHMENT_BODY_BYTES: usize = MAX_IMAGE_BYTES + ATTACHMENT_BODY_OVERHEAD;

/// Read timeout applied to every HTTP connection so slow clients cannot pin threads forever.
const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// Upper bound on concurrent HTTP handler threads so a local burst cannot exhaust OS threads.
const MAX_CONCURRENT_WEB_REQUESTS: usize = 64;

/// Upper bound on full diff payload returned by `/api/runs/<id>/diff` (4 MiB).
const MAX_DIFF_BYTES: usize = 4 * 1024 * 1024;

/// Upper bound on events returned in a single `/api/runs/<id>/events` response.
const MAX_EVENTS_PER_RESPONSE: usize = 2000;

/// Default number of runs returned by `/api/runs` (the newest page).
const RUN_LIMIT_DEFAULT: usize = 500;

/// Upper bound on `limit` accepted by `/api/runs`, so "load older" can reach the whole history.
const RUN_LIMIT_MAX: usize = 2000;

/// Default number of run ids returned by `/api/runs/search`.
const SEARCH_LIMIT_DEFAULT: usize = 200;

/// Upper bound on `limit` accepted by `/api/runs/search`.
const SEARCH_LIMIT_MAX: usize = 500;

/// How many recent runs `/api/status` scans when counting active work.
const ACTIVE_RUN_SCAN_LIMIT: usize = 10_000;

/// Embedded single-page Dingo Web UI (plain JS, no external CDN).
static INDEX_HTML: &str = include_str!("web/index.html");

static WEB_REQ_COUNTER: AtomicU64 = AtomicU64::new(1);

fn next_web_req_id() -> String {
    let n = WEB_REQ_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("web-{n}")
}

/// Binds a listener on the loopback interface only, returning the OS-assigned
/// port via [`TcpListener::local_addr`] when `port` is `0`.
pub fn bind_listener(port: u16) -> std::io::Result<TcpListener> {
    TcpListener::bind(("127.0.0.1", port))
}

/// Takes the port for `dingo web`, from the process that Reload replaced or from
/// the system. Call it first: clients wait from here on, and no thread or child
/// process exists yet that could inherit the socket.
pub fn claim_port(port: u16) -> Result<TcpListener, String> {
    handover::inherited_listener(port)
        .map_or_else(|| bind_listener(port), Ok)
        .map_err(|e| format!("cannot bind 127.0.0.1:{port}: {e}"))
}

/// Serves the Dingo web UI until the process is stopped.
pub fn run_web(data_dir: &Path, listener: TcpListener) -> Result<(), String> {
    let local = listener.local_addr().map_err(|e| e.to_string())?;
    let access = WebAccess::for_command(local)?;
    // Not before the page is served: a daemon can need half a minute on a slow computer, and the
    // desktop app gives up earlier.
    {
        let data_dir = data_dir.to_path_buf();
        let _ = thread::Builder::new()
            .name("dingo-daemon-start".into())
            .spawn(move || {
                if is_daemon_running(&data_dir) {
                    let _ = crate::ensure_current_daemon(&data_dir);
                }
                let has_routines = crate::open_store(&data_dir)
                    .is_ok_and(|db| db.has_enabled_routines().unwrap_or(false));
                if has_routines {
                    if let Err(e) = ensure_daemon(&data_dir) {
                        eprintln!("Routine scheduler unavailable: {e}");
                    }
                }
            });
    }
    // Pre-warm the CLI/provider discovery cache on startup so the first UI load
    // immediately lists every installed CLI without a "Checking connections…" delay.
    {
        let warm_dir = data_dir.to_path_buf();
        let _ = thread::Builder::new()
            .name("dingo-provider-warm".into())
            .spawn(move || {
                let payload = probe_providers_catalog(&warm_dir);
                if let Ok(mut guard) = provider_cache().lock() {
                    *guard = Some((Instant::now(), payload));
                }
            });
    }
    serve_with_stop(listener, data_dir, None, access);
    Ok(())
}

/// A background web server bound in this process, with the flag its accept
/// loop polls so `/web stop` can retire it.
struct BgWeb {
    key: AccessKey,
    data_dir: PathBuf,
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    /// Signalled once the accept loop has exited and the listener is dropped.
    done: std::sync::mpsc::Receiver<()>,
}

/// How long `/web stop` waits for the old listener to release its port.
const STOP_WAIT: Duration = Duration::from_secs(2);

static BG_WEB: OnceLock<Mutex<Option<BgWeb>>> = OnceLock::new();

fn bg_web_slot() -> &'static Mutex<Option<BgWeb>> {
    BG_WEB.get_or_init(|| Mutex::new(None))
}

/// Ensures the embedded web UI server is running in a background thread for
/// the current process (used by the TUI `/web` slash command).
///
/// Returns `(bound_addr, started_now)`. If already running in this process and
/// `port` is `None` (or matches the running port), reuses the existing server.
/// A running server on a different requested port is stopped first. When
/// `port` is `None` and [`DEFAULT_PORT`] is busy, falls back to an
/// OS-assigned ephemeral loopback port.
pub fn ensure_background_server(
    data_dir: &Path,
    port: Option<u16>,
) -> Result<(SocketAddr, bool), String> {
    let existing = {
        let guard = bg_web_slot()
            .lock()
            .map_err(|_| "web server state lock poisoned".to_owned())?;
        guard.as_ref().map(|bg| bg.addr)
    };
    if let Some(addr) = existing {
        if port.is_none() || port == Some(addr.port()) {
            return Ok((addr, false));
        }
        stop_background_server()?;
    }

    let listener = match port {
        Some(p) => bind_listener(p).map_err(|e| format!("cannot bind 127.0.0.1:{p}: {e}"))?,
        None => bind_listener(DEFAULT_PORT)
            .or_else(|_| bind_listener(0))
            .map_err(|e| format!("cannot bind local web server: {e}"))?,
    };
    let local = listener.local_addr().map_err(|e| e.to_string())?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_for_loop = Arc::clone(&stop);
    let dir = data_dir.to_path_buf();
    let access = WebAccess::new(WebHost::Tui);
    let (done_tx, done) = std::sync::mpsc::channel();
    thread::spawn(move || {
        serve_with_stop(listener, &dir, Some(stop_for_loop), access);
        let _ = done_tx.send(());
    });

    let mut guard = bg_web_slot()
        .lock()
        .map_err(|_| "web server state lock poisoned".to_owned())?;
    *guard = Some(BgWeb {
        addr: local,
        key: access.key,
        data_dir: data_dir.to_path_buf(),
        stop,
        done,
    });
    Ok((local, true))
}

/// Stops the background web server started by [`ensure_background_server`].
///
/// Returns `Ok(true)` when a server was running and got signalled to stop,
/// `Ok(false)` when none was running. The accept loop only wakes on a new
/// connection, so a dummy loopback connect is made to unblock it.
pub fn stop_background_server() -> Result<bool, String> {
    let server = {
        let mut guard = bg_web_slot()
            .lock()
            .map_err(|_| "web server state lock poisoned".to_owned())?;
        guard.take()
    };
    let Some(server) = server else {
        return Ok(false);
    };
    server.stop.store(true, Ordering::SeqCst);
    access::forget_browser_link(&server.data_dir);
    let _ = TcpStream::connect_timeout(&server.addr, Duration::from_millis(500));
    // Wait until the accept loop has dropped the listener, so an immediate
    // `/web` on the same port does not race the old socket.
    let _ = server.done.recv_timeout(STOP_WAIT);
    Ok(true)
}

/// The private link of the background server, or `None` when it is not running.
pub fn background_link() -> Option<String> {
    let slot = bg_web_slot().lock().ok()?;
    slot.as_ref().map(|bg| bg.key.private_link(bg.addr))
}

/// Opens the background server's private link in the default browser.
pub fn open_background_link(data_dir: &Path) -> Result<(), String> {
    let link = background_link().ok_or("web server is not running")?;
    access::open_in_browser(data_dir, &link).map_err(|e| format!("cannot open the browser: {e}"))
}

struct WebConnGuard {
    active: Arc<AtomicUsize>,
}

impl Drop for WebConnGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

/// How long Reload waits for requests that are still being answered.
const RELOAD_WAIT: Duration = Duration::from_secs(2);

/// Accept loop. It ends when `stop` is set (background server), or when Reload
/// replaces the process.
fn serve_with_stop(
    listener: TcpListener,
    data_dir: &Path,
    stop: Option<Arc<AtomicBool>>,
    access: WebAccess,
) {
    let port = listener
        .local_addr()
        .map(|a| a.port())
        .unwrap_or(DEFAULT_PORT);
    access::running_binary();
    let left_over = dingo_core::browser::preview::left_over(data_dir);
    thread::spawn(|| left_over.end());
    let active = Arc::new(AtomicUsize::new(0));
    let reload = Arc::new(AtomicBool::new(false));
    for incoming in listener.incoming() {
        if stop
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
        {
            break;
        }
        if let Ok(stream) = incoming {
            start_handler(stream, data_dir, port, access, &active, &reload);
        }
        // Checked after the accepted connection has its handler, so no request is
        // lost. Later ones wait in the listener's queue for the next process.
        if reload.swap(false, Ordering::SeqCst) {
            let deadline = Instant::now() + RELOAD_WAIT;
            while active.load(Ordering::Acquire) > 0 && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            let err = access.restart(&listener, data_dir);
            eprintln!("Dingo web UI could not restart: {err}");
        }
    }
}

/// Asks the web interface something from inside this process, so that the terminal shows the same
/// data and follows the same rules without a second implementation.
///
/// The port is open only until this one request has arrived, and it needs a key nobody else has.
pub(crate) fn local_request(
    data_dir: &Path,
    method: &str,
    path: &str,
    body: Option<&serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let (status, value) = local_request_raw(data_dir, method, path, body)?;
    let ok = (200..300).contains(&status);
    match value.get("error").and_then(serde_json::Value::as_str) {
        Some(error) => Err(error.to_owned()),
        None if ok => Ok(value),
        None => Err("Dingo could not do that".to_owned()),
    }
}

pub(crate) fn local_request_raw(
    data_dir: &Path,
    method: &str,
    path: &str,
    body: Option<&serde_json::Value>,
) -> Result<(u16, serde_json::Value), String> {
    let failed = |err: std::io::Error| format!("Dingo cannot ask itself: {err}");
    let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(failed)?;
    let addr = listener.local_addr().map_err(failed)?;
    let mut client = TcpStream::connect(addr).map_err(failed)?;
    let own = client.local_addr().map_err(failed)?;
    let stream = loop {
        let (stream, peer) = listener.accept().map_err(failed)?;
        if peer == own {
            break stream;
        }
    };
    drop(listener);
    let access = WebAccess::new(WebHost::Terminal);
    let dir = data_dir.to_path_buf();
    thread::spawn(move || {
        let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
        handle_connection(stream, &dir, addr.port(), access, &AtomicBool::new(false));
    });
    let body = body.map(ToString::to_string).unwrap_or_default();
    write!(
        client,
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nX-Dingo-Editor: {}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        access.key.header(),
        body.len()
    )
    .map_err(failed)?;
    let mut answer = String::new();
    client.read_to_string(&mut answer).map_err(failed)?;
    let (head, body) = answer
        .split_once("\r\n\r\n")
        .ok_or("Dingo gave no answer")?;
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    let value: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
    Ok((status, value))
}

/// Answers one connection on its own thread, or refuses it when too many are open.
fn start_handler(
    mut stream: TcpStream,
    data_dir: &Path,
    port: u16,
    access: WebAccess,
    active: &Arc<AtomicUsize>,
    reload: &Arc<AtomicBool>,
) {
    let prev = active.fetch_add(1, Ordering::AcqRel);
    if prev >= MAX_CONCURRENT_WEB_REQUESTS {
        active.fetch_sub(1, Ordering::AcqRel);
        respond_json(
            &mut stream,
            503,
            &json_error("web server busy; retry shortly"),
        );
        return;
    }
    let guard = WebConnGuard {
        active: Arc::clone(active),
    };
    let data_dir = data_dir.to_path_buf();
    let reload = Arc::clone(reload);
    thread::spawn(move || {
        let _guard = guard;
        let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
        handle_connection(stream, &data_dir, port, access, &reload);
    });
}

fn handle_connection(
    mut stream: TcpStream,
    data_dir: &Path,
    port: u16,
    access: WebAccess,
    reload: &AtomicBool,
) {
    let (mut request, content_length) = match read_request_head(&mut stream) {
        Ok(head) => head,
        Err(ReadError::Malformed) => {
            respond_json(&mut stream, 400, &json_error("malformed HTTP request"));
            return;
        }
        Err(ReadError::Closed) => return,
    };
    let route = route(&request.path);

    // The body is read only after these checks, so that another account cannot
    // make the server buffer uploads or wait for them.
    if let Some((status, message)) = refusal(&request, &route, port, access) {
        respond_json(&mut stream, status, &json_error(message));
        if content_length > request.body_bytes.len() {
            discard_body(&mut stream);
        }
        return;
    }
    if content_length > body_limit_for(&route) {
        respond_json(
            &mut stream,
            413,
            &json_error("request payload exceeds maximum allowed size"),
        );
        return;
    }
    if read_request_body(&mut stream, &mut request, content_length).is_err() {
        return;
    }

    if !matches!(request.method.as_str(), "GET" | "POST" | "PUT" | "DELETE") {
        respond(
            &mut stream,
            405,
            "Method Not Allowed",
            "text/plain; charset=utf-8",
            "method not allowed",
        );
        return;
    }

    match (request.method.as_str(), route) {
        ("GET", Route::Index) => {
            respond(
                &mut stream,
                200,
                "OK",
                "text/html; charset=utf-8",
                INDEX_HTML,
            );
        }
        ("GET", Route::MicScript) => {
            respond(
                &mut stream,
                200,
                "OK",
                "text/javascript; charset=utf-8",
                include_str!("web/mic.js"),
            );
        }
        ("GET", Route::UiScript) => {
            respond(
                &mut stream,
                200,
                "OK",
                "text/javascript; charset=utf-8",
                include_str!("web/ui.js"),
            );
        }
        ("GET", Route::Status) => {
            respond_json(&mut stream, 200, &api_status(data_dir, access.host));
        }
        ("GET", Route::Config) => {
            respond_json(&mut stream, 200, &api_config(data_dir, &request.query));
        }
        ("GET", Route::Runs) => {
            respond_json(&mut stream, 200, &api_runs(data_dir, &request.query));
        }
        ("GET", Route::RunsSearch) => {
            respond_json(&mut stream, 200, &api_runs_search(data_dir, &request.query));
        }
        ("POST", Route::Runs) => {
            let (status, body) = api_start_run(data_dir, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("GET", Route::Events(run_id)) => {
            let body = api_events(
                data_dir,
                &run_id,
                parse_after(&request.query),
                parse_before(&request.query),
                events_limit(&request.query),
            );
            respond_json(&mut stream, 200, &body);
        }
        ("GET", Route::Diff(run_id)) => {
            let summary = query_param(&request.query, "summary").as_deref() == Some("1");
            let body = api_diff(data_dir, &run_id, summary);
            respond_json(&mut stream, 200, &body);
        }
        ("GET", Route::MergeQueue) => {
            let (status, body) = api_merge_queue_preview(data_dir);
            respond_json(&mut stream, status, &body);
        }
        ("GET", Route::Details(run_id)) => {
            let body = api_details(data_dir, &run_id);
            respond_json(&mut stream, 200, &body);
        }
        ("GET", Route::RunWorkflow(run_id)) => {
            let body = api_run_workflow_graph(data_dir, &run_id);
            respond_json(&mut stream, 200, &body);
        }
        ("POST", Route::Follow(run_id)) => {
            let (status, body) = api_follow_run(data_dir, &run_id, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::Cancel(run_id)) => {
            let (status, body) = api_cancel_run(data_dir, &run_id);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::Merge(run_id)) => {
            let (status, body) = api_merge_run(data_dir, &run_id, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::BringResults(run_id)) => {
            let (status, body) = api_bring_results(data_dir, &run_id);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::Compact(run_id)) => {
            let (status, body) = api_compact_run(data_dir, &run_id);
            respond_json(&mut stream, status, &body);
        }
        ("GET", Route::ChangedFiles(run_id)) => {
            let (status, body) = api_changed_files(data_dir, &run_id, &request.query);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::TakeBack(run_id)) => {
            let (status, body) = api_take_back(data_dir, &run_id, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::BringBack(run_id)) => {
            let (status, body) = api_bring_back(data_dir, &run_id, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::Rewind(run_id)) => {
            let (status, body) = api_rewind_run(data_dir, &run_id, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::Fork(run_id)) => {
            let (status, body) = api_fork_run(data_dir, &run_id);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::Rename(run_id)) => {
            let (status, body) = api_rename_run(data_dir, &run_id, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::Delete(run_id)) => {
            let (status, body) = api_delete_run(data_dir, &run_id, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("GET", Route::Inbox(run_id)) => {
            let (status, body) = api_inbox(data_dir, &run_id);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::Steer(run_id)) => {
            let (status, body) = api_steer(data_dir, &run_id, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::MergeQueue) => {
            let (status, body) = api_merge_queue(data_dir, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::WorkflowDetail(name)) if name == "run" => {
            let (status, body) = api_run_workflow(data_dir, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("GET", Route::WorkflowDetail(name)) => {
            let (status, body) = api_workflow_detail(data_dir, &name, &request.query);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::WorkflowEdit(name, action)) => {
            let (status, body) = api_edit_workflow(data_dir, &name, action, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::GoalRun) => {
            let (status, body) = api_run_goal(data_dir, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::Approve(req_id)) => {
            let (status, body) = api_approve(data_dir, &req_id, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("GET", Route::RunFiles(id)) => {
            let listed = session_files_store(data_dir, &id)
                .and_then(|(store, run)| Ok((crate::preview::list(&store, &run)?, run)))
                .map(|(files, run)| View::of(data_dir, &run.project_root).all(files))
                .map(|files| files.on_screen());
            respond_result(&mut stream, listed);
        }
        ("GET" | "POST", Route::RunFile(id)) => {
            let edit = (request.method == "POST").then_some(request.body.as_str());
            respond_result(
                &mut stream,
                api_run_file(data_dir, &id, &request.query, edit),
            );
        }
        ("GET", Route::RunFileRaw(id)) => {
            let bytes = run_file(data_dir, &id, &request.query).and_then(|(run, path)| {
                if query_param(&request.query, "before").is_some() {
                    crate::preview::before(&run, &path)
                } else {
                    crate::preview::media(&path)
                }
            });
            match bytes {
                Ok((content_type, bytes)) => {
                    respond_bytes(&mut stream, 200, "OK", content_type, &bytes)
                }
                Err(err) => respond_json(&mut stream, 400, &json_error(&err)),
            }
        }
        ("POST", Route::RunFileReveal(id)) => {
            let shown = run_file(data_dir, &id, &request.query)
                .and_then(|(_, path)| meetings::show_file(&path));
            respond_result(
                &mut stream,
                shown.map(|()| serde_json::json!({ "ok": true })),
            );
        }
        ("POST", Route::RunFileOpen(id)) => {
            let opened = run_page(data_dir, &id, &request.query)
                .and_then(|(run, path)| open_page(data_dir, &run, &path));
            respond_result(
                &mut stream,
                opened.map(|()| serde_json::json!({ "ok": true })),
            );
        }
        ("POST", Route::RunFileRun(id)) => match run_page(data_dir, &id, &request.query) {
            Ok((run, path)) => {
                let folders = crate::preview::roots(&run);
                page_run::run(&mut stream, data_dir, &run, &path, &folders, &request.query);
            }
            Err(err) => respond_json(&mut stream, 400, &json_error(&err)),
        },
        ("POST", Route::RunPage(id, page)) => {
            let (status, body) = page_run::input(&id, &page, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("GET" | "POST", Route::Themes) => {
            let home = dingo_core::config::user_home_dir().unwrap_or_default();
            let found = if request.method == "POST" {
                crate::vscode_themes::from_text(&request.body)
            } else if let Some(label) = query_param(&request.query, "label") {
                crate::vscode_themes::read(&home, &label)
            } else {
                Ok(crate::vscode_themes::list(&home))
            };
            respond_result(&mut stream, found);
        }
        ("GET", Route::Load) => respond_result(&mut stream, crate::load::read()),
        ("GET", Route::SkillsUsage) => {
            respond_result(&mut stream, api_skills_usage(data_dir, &request.query));
        }
        ("GET", Route::Decisions) => {
            let (status, body) = api_decisions(data_dir, &request.query);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::Decision(id)) => {
            let (status, body) = api_reply_decision(data_dir, id, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::Looking) => {
            let looking = request.body.contains("true");
            let noted = dingo_core::notify::note_looking(data_dir, looking, now_ms());
            respond_result(
                &mut stream,
                noted
                    .map(|()| serde_json::json!({ "ok": true }))
                    .map_err(|e| e.to_string()),
            );
        }
        ("GET" | "POST", Route::Features) => {
            let change = (request.method == "POST").then_some(request.body.as_str());
            let (status, body) = api_features(data_dir, &request.query, change);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::Attachments(run_id)) => {
            let (status, body) = api_run_attachment(data_dir, &run_id, &request.body_bytes);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::PrivatePrepare) => {
            let (status, body) = private_sessions::prepare(data_dir, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::PrivateHeaders) => {
            let (status, body) = private_sessions::confirm_headers(data_dir, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::PrivateColumns) => {
            let (status, body) = private_sessions::answer_columns(data_dir, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::PrivateHidden) => {
            let (status, body) = private_sessions::leave_hidden(data_dir, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::PrivateNames) => {
            let (status, body) = private_sessions::answer_names(data_dir, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::PrivateDelete) => {
            let (status, body) = private_sessions::delete(data_dir, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::PrivateAdded) => {
            let (status, body) = private_sessions::added(data_dir, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("GET", Route::Dictation) => {
            respond_json(
                &mut stream,
                200,
                &serde_json::json!({"available": dictation::bundled(), "ready": dictation::ready(), "can_quiet": sound::SUPPORTED}).to_string(),
            );
        }
        ("POST", Route::DictationQuiet) => {
            let on = serde_json::from_str::<serde_json::Value>(&request.body)
                .is_ok_and(|body| body["on"] == true);
            let quiet = dictation::set_quiet(on);
            let body = serde_json::json!({ "quiet": quiet }).to_string();
            respond_json(&mut stream, 200, &body);
        }
        ("POST", Route::DictationLive) => {
            let body = dictation_live::piece(&request.query, &request.body_bytes);
            respond_json(&mut stream, 200, &body);
        }
        ("POST", Route::Dictation) => {
            let (status, body) = dictation::transcribe(&request.body_bytes);
            respond_json(&mut stream, status, &body);
        }
        ("GET", Route::Tts) => {
            let available = tts::available();
            respond_json(
                &mut stream,
                200,
                &serde_json::json!({
                    "available": available,
                    "engine": if available { Some("supertonic-3") } else { None },
                    "voices": tts::VOICES,
                })
                .to_string(),
            );
        }
        ("POST", Route::Tts) => match tts::synthesize(&request.body) {
            Ok(wav) => respond_bytes(&mut stream, 200, "OK", "audio/wav", &wav),
            Err((status, body)) => respond_json(&mut stream, status, &body),
        },
        ("GET", Route::VoicePacks) => {
            respond_json(&mut stream, 200, &voice_packs::list_packs());
        }
        ("POST", Route::VoicePackInstall) => {
            let (status, body) = voice_packs::start_install(&request.body);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::VoicePackRemove) => {
            let (status, body) = voice_packs::remove_pack(&request.body);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::VoicePackWords) => {
            let (status, body) = voice_packs::save_custom_words_api(&request.body);
            respond_json(&mut stream, status, &body);
        }
        ("GET", Route::Meetings) => {
            respond_json(
                &mut stream,
                200,
                &meetings::status(data_dir, &request.query),
            );
        }
        ("GET", Route::MeetingFile) => {
            let (status, body) = meetings::read_file(data_dir, &request.query);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::MeetingStart) => {
            let (status, body) = meetings::start(data_dir, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::MeetingStop) => {
            let (status, body) = meetings::stop(data_dir);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::MeetingSettings) => {
            let (status, body) = meetings::update_settings(data_dir, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::PickProject) => {
            let (status, body) = meetings::pick_project(&request.body);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::MeetingPickFolder) => {
            let (status, body) = meetings::pick_folder(data_dir);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::MeetingReveal) => {
            let (status, body) = meetings::reveal(data_dir, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::MeetingRename) => {
            let (status, body) = meetings::rename_meeting(data_dir, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::MeetingDelete) => {
            let (status, body) = meetings::delete_meeting(data_dir, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::MeetingRenameSpeaker) => {
            let (status, body) = meetings::rename_speaker(data_dir, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::MeetingBookmark) => {
            let (status, body) = meetings::add_bookmark(data_dir, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("GET", Route::Caffeinate) => {
            respond_json(&mut stream, 200, &api_caffeinate_status());
        }
        ("POST", Route::Caffeinate) => {
            let (status, body) = api_caffeinate_set(&request.body);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::DraftAttachment) => {
            let (status, body) =
                api_draft_attachment(data_dir, &request.query, &request.body_bytes);
            respond_json(&mut stream, status, &body);
        }
        ("GET", Route::BrowserSettings) => {
            respond_json(&mut stream, 200, &browser::settings(data_dir));
        }
        ("POST", Route::BrowserSettings) => {
            let (status, body) = browser::change_settings(data_dir, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("GET", Route::Browser(run_id)) => browser::watch(&mut stream, data_dir, &run_id),
        ("POST", Route::Browser(run_id)) => {
            let (status, body) = browser::stop(data_dir, &run_id);
            respond_json(&mut stream, status, &body);
        }
        ("GET", Route::AttachmentFile(bucket, file)) => {
            api_get_attachment_file(&mut stream, data_dir, &bucket, &file);
        }
        ("POST", Route::Settings) => {
            let (status, body) = api_settings(data_dir, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("GET", Route::Memory) => {
            respond_json(&mut stream, 200, &api_list_memory(data_dir, &request.query));
        }
        ("POST", Route::Memory) => {
            let (status, body) = api_add_memory(data_dir, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("GET", Route::MemoryDetail(id)) => {
            let (status, body) = api_get_memory(data_dir, id);
            respond_json(&mut stream, status, &body);
        }
        ("PUT", Route::MemoryDetail(id)) | ("POST", Route::MemoryUpdate(id)) => {
            let (status, body) = api_update_memory(data_dir, id, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("DELETE", Route::MemoryDetail(id)) | ("POST", Route::MemoryDelete(id)) => {
            let (status, body) = api_delete_memory(data_dir, id);
            respond_json(&mut stream, status, &body);
        }
        ("GET", Route::Keys) => {
            respond_json(&mut stream, 200, &api_list_keys());
        }
        ("GET", Route::Files) => {
            respond_json(&mut stream, 200, &api_list_files(data_dir, &request.query));
        }
        ("POST", Route::Reload) => {
            if access.host.can_restart() {
                respond_json(&mut stream, 200, r#"{"ok":true,"reloading":true}"#);
                drop(stream);
                reload.store(true, Ordering::SeqCst);
                // The accept loop sees the flag at its next connection.
                let _ = TcpStream::connect(("127.0.0.1", port));
            } else {
                respond_json(
                    &mut stream,
                    409,
                    &json_error("Restart Dingo itself to load the new build"),
                );
            }
        }
        ("POST", Route::Keys) => {
            let (status, body) = api_set_key(&request.body);
            respond_json(&mut stream, status, &body);
        }
        ("GET" | "POST", Route::Endpoints) => {
            let (code, body) = api_endpoints(
                data_dir,
                (request.method == "POST").then_some(request.body.as_str()),
            );
            respond_json(&mut stream, code, &body);
        }
        ("GET" | "POST", Route::Routines) => {
            let result = (|| -> Result<_, String> {
                let db = crate::open_store(data_dir)?;
                if request.method == "POST" {
                    let action = serde_json::from_str(&request.body).map_err(|e| e.to_string())?;
                    ensure_daemon(data_dir)?;
                    db.routine_action(action).map_err(|e| e.to_string())?;
                }
                let time = |name| query_param(&request.query, name).and_then(|v| v.parse().ok());
                db.routines(time("from").zip(time("to")))
                    .map_err(|e| e.to_string())
            })();
            match result {
                Ok(v) => respond_json(&mut stream, 200, &v.to_string()),
                Err(e) => respond_json(&mut stream, 400, &json_error(&e)),
            }
        }
        ("GET" | "POST", Route::Rooms) => {
            match rooms::api(
                data_dir,
                &request.query,
                (request.method == "POST").then_some(request.body.as_str()),
            ) {
                Ok(v) => respond_json(&mut stream, 200, &v.to_string()),
                Err(e) => respond_json(&mut stream, 400, &json_error(&e)),
            }
        }
        ("GET" | "POST", Route::Board) => {
            let result = (|| -> Result<_, String> {
                let id = query_param(&request.query, "run_id").ok_or("Select a session")?;
                let note = if request.method == "POST" {
                    Some(serde_json::from_str(&request.body).map_err(|e| e.to_string())?)
                } else {
                    None
                };
                crate::open_store(data_dir)?
                    .editor_board(&id, note, parse_before(&request.query))
                    .map_err(|e| e.to_string())
            })();
            match result {
                Ok(data) => respond_json(&mut stream, 200, &data.to_string()),
                Err(e) => respond_json(&mut stream, 400, &json_error(&e)),
            }
        }
        ("GET" | "POST", Route::Bots) => {
            let (status, body) = api_bots(
                data_dir,
                &request.query,
                (request.method == "POST").then_some(request.body.as_str()),
            );
            respond_json(&mut stream, status, &body);
        }
        ("GET", Route::AgentCommands) => {
            let project_root = query_param(&request.query, "project_root");
            let project_root = project_root.map_or_else(current_cwd, PathBuf::from);
            let known = dingo_core::agent_commands::known(data_dir, &project_root);
            respond_json(&mut stream, 200, &serde_json::json!(known).to_string());
        }
        ("GET", Route::Skills) => {
            respond_json(&mut stream, 200, &api_list_skills(data_dir, &request.query));
        }
        ("POST", Route::Skills) => {
            let (status, body) = api_save_skills(data_dir, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::SkillsDelete) => {
            let (status, body) = api_delete_skill(data_dir, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("GET", Route::SkillsRecommend) => {
            let (status, body) = api_recommend_skills(data_dir, &request.query, "");
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::SkillsRecommend) => {
            let (status, body) = api_recommend_skills(data_dir, &request.query, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("GET", Route::SkillsCandidates) => {
            let body = api_skill_candidates(data_dir, &request.query);
            respond_json(&mut stream, 200, &body);
        }
        ("POST", Route::SkillsCandidatesApprove) => {
            let (status, body) = api_skill_candidate_approve(data_dir, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::SkillsCandidatesReject) => {
            let (status, body) = api_skill_candidate_reject(data_dir, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::SkillsExplore) => {
            let (status, body) = api_skill_explore(data_dir, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("GET", Route::Maintenance) => {
            respond_json(
                &mut stream,
                200,
                &api_get_maintenance(data_dir, &request.query),
            );
        }
        ("POST", Route::MaintenanceRun) => {
            let (status, body) = api_run_maintenance(data_dir, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::MaintenanceConfig) => {
            let (status, body) = api_save_maintenance_config(data_dir, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("GET", Route::Providers) => {
            respond_json(&mut stream, 200, &api_providers(data_dir, &request.query));
        }
        ("POST", Route::ProvidersVerify) => {
            let (status, body) = api_verify_provider(data_dir, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::ProvidersLogin) => {
            let (status, body) = api_provider_login(data_dir, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("GET", Route::Quota) => {
            respond_json(&mut stream, 200, &api_quota(data_dir, &request.query));
        }
        ("GET", Route::Backlog) => {
            respond_json(&mut stream, 200, &api_backlog(data_dir, &request.query));
        }
        ("GET", Route::Mcp) => {
            respond_json(&mut stream, 200, &api_mcp_list(data_dir, &request.query));
        }
        ("POST", Route::Mcp) => {
            let (status, body) = api_mcp_action(data_dir, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::McpTest) => {
            let body = api_mcp_test(data_dir, &request.body);
            respond_json(&mut stream, 200, &body);
        }
        ("GET", Route::Onboarding) => {
            respond_json(&mut stream, 200, &api_get_onboarding(data_dir));
        }
        ("POST", Route::Onboarding) => {
            let (status, body) = api_post_onboarding(data_dir, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("GET", Route::Update) => {
            respond_json(&mut stream, 200, &api_update(data_dir, &request.query));
        }
        ("GET", Route::Costs) => {
            let (status, body) = api_costs(data_dir, &request.query);
            respond_json(&mut stream, status, &body);
        }
        ("GET", Route::Performance) => {
            let (status, body) = api_performance(data_dir, &request.query);
            respond_json(&mut stream, status, &body);
        }
        ("GET", Route::DiffReview(run_id)) => {
            let (status, body) = api_get_diff_review(data_dir, &run_id);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::DiffReview(run_id)) => {
            let (status, body) = api_post_diff_review(data_dir, &run_id, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("GET", Route::Retrospective(run_id)) => {
            let (status, body) = api_get_retrospective(data_dir, &run_id);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::RetrospectiveSave(run_id)) => {
            let (status, body) = api_save_retrospective(data_dir, &run_id, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::WorkflowValidate) => {
            let (status, body) = api_validate_workflow(&request.body);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::WorkflowPreflight) => {
            let (status, body) = api_preflight_workflow(data_dir, &request.body);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::WorkflowRetryStep) => {
            let (status, body) = api_retry_workflow_step(data_dir, &request.body);
            respond_json(&mut stream, status, &body);
        }
        (_, Route::NotFound) => {
            respond(
                &mut stream,
                404,
                "Not Found",
                "text/plain; charset=utf-8",
                "not found",
            );
        }
        _ => {
            respond(
                &mut stream,
                405,
                "Method Not Allowed",
                "text/plain; charset=utf-8",
                "method not allowed",
            );
        }
    }
}

fn respond_json(stream: &mut TcpStream, status: u16, body: &str) {
    let reason = match status {
        200 => "OK",
        201 => "Created",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "OK",
    };
    respond(
        stream,
        status,
        reason,
        "application/json; charset=utf-8",
        body,
    );
}

/// Writes a full HTTP/1.1 response with raw bytes and closes the connection.
fn respond_bytes(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
) {
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Referrer-Policy: no-referrer\r\n\
         Content-Security-Policy: default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; media-src 'self' blob:; connect-src 'self'; base-uri 'none'; frame-ancestors 'none'\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\
         \r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

/// Why the head of a request already rules it out, as a status and a message.
fn refusal(
    request: &Request,
    route: &Route,
    port: u16,
    access: WebAccess,
) -> Option<(u16, &'static str)> {
    // DNS-rebinding protection: only our own loopback host may address this server.
    if !host_is_allowed(request.host.as_deref().unwrap_or(""), port) {
        return Some((403, "forbidden"));
    }
    // CSRF protection for mutating requests: if Origin is present, it must match our loopback origin.
    if matches!(request.method.as_str(), "POST" | "PUT" | "DELETE")
        && request
            .origin
            .as_deref()
            .is_some_and(|origin| !origin_is_allowed(origin, port))
    {
        return Some((403, "cross-origin request blocked"));
    }
    let has_key = request
        .access_key
        .is_some_and(|key| access.key.matches(key));
    if !has_key && !is_public(route) {
        return Some((401, "Open Dingo from its private link"));
    }
    None
}

/// Reads on for a moment after refusing a request. Closing the connection with
/// unread data resets it, and the client could then lose the answer.
fn discard_body(stream: &mut TcpStream) {
    let _ = stream.shutdown(std::net::Shutdown::Write);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
    let mut chunk = [0u8; 8 * 1024];
    for _ in 0..16 {
        if !matches!(stream.read(&mut chunk), Ok(n) if n > 0) {
            return;
        }
    }
}

/// Writes a full HTTP/1.1 response and closes the connection.
fn respond(stream: &mut TcpStream, status: u16, reason: &str, content_type: &str, body: &str) {
    respond_bytes(stream, status, reason, content_type, body.as_bytes());
}

enum ReadError {
    Malformed,
    Closed,
}

struct Request {
    access_key: Option<AccessKey>,
    method: String,
    /// Path component with the query string stripped.
    path: String,
    /// Raw query string (without the leading `?`).
    query: String,
    host: Option<String>,
    origin: Option<String>,
    /// Raw request body bytes (binary attachment uploads included).
    body_bytes: Vec<u8>,
    /// UTF-8 view of the body; empty when the body is not valid UTF-8.
    body: String,
}

/// Reads an HTTP/1.1 request head. Returns it with the announced body length;
/// `body_bytes` holds only the part of the body that arrived with the head.
fn read_request_head(stream: &mut TcpStream) -> Result<(Request, usize), ReadError> {
    let mut buf: Vec<u8> = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    let header_end = loop {
        if buf.len() > MAX_HEADER_BYTES {
            return Err(ReadError::Malformed);
        }
        match stream.read(&mut chunk) {
            Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
            _ => return Err(ReadError::Closed),
        }
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };

    let (mut request, content_length) = std::str::from_utf8(&buf[..header_end])
        .ok()
        .and_then(parse_request_head)
        .ok_or(ReadError::Malformed)?;
    request.body_bytes = buf.split_off(header_end);
    Ok((request, content_length))
}

/// Reads the rest of the body that [`read_request_head`] announced.
fn read_request_body(
    stream: &mut TcpStream,
    request: &mut Request,
    content_length: usize,
) -> std::io::Result<()> {
    let body = &mut request.body_bytes;
    let missing = content_length.saturating_sub(body.len()) as u64;
    stream.take(missing).read_to_end(body)?;
    body.truncate(content_length);
    request.body = std::str::from_utf8(body)
        .map(str::to_owned)
        .unwrap_or_default();
    Ok(())
}

/// Attachment and file routes accept bodies up to 10 MiB; everything else is JSON-sized.
/// The routes that need no key take no body, so nobody can make the server wait for one.
fn body_limit_for(route: &Route) -> usize {
    match route {
        Route::Attachments(_) | Route::DraftAttachment | Route::RunFile(_) => {
            MAX_ATTACHMENT_BODY_BYTES
        }
        public if is_public(public) => 0,
        _ => MAX_BODY_BYTES,
    }
}

fn parse_request_head(head: &str) -> Option<(Request, usize)> {
    let mut lines = head.lines();
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let target = parts.next()?.to_owned();

    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_owned(), q.to_owned()),
        None => (target, String::new()),
    };

    let mut access_key = None;
    let mut host = None;
    let mut origin = None;
    let mut content_length = 0usize;
    let mut saw_content_length = false;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim();
            let value = value.trim();
            if name.eq_ignore_ascii_case("host") {
                if host.is_some() {
                    return None;
                }
                host = Some(value.to_owned());
            } else if name.eq_ignore_ascii_case("x-dingo-editor") {
                if access_key.is_some() {
                    return None;
                }
                access_key = Some(AccessKey::parse(value)?);
            } else if name.eq_ignore_ascii_case("origin") {
                if origin.is_some() {
                    return None;
                }
                origin = Some(value.to_owned());
            } else if name.eq_ignore_ascii_case("content-length") {
                if saw_content_length {
                    return None;
                }
                saw_content_length = true;
                content_length = value.parse::<usize>().ok()?;
            }
        }
    }

    Some((
        Request {
            access_key,
            method,
            path,
            query,
            host,
            origin,
            body_bytes: Vec::new(),
            body: String::new(),
        },
        content_length,
    ))
}

/// Returns `true` only for the exact loopback host this server is bound to.
fn host_is_allowed(host: &str, port: u16) -> bool {
    host.eq_ignore_ascii_case(&format!("127.0.0.1:{port}"))
        || host.eq_ignore_ascii_case(&format!("localhost:{port}"))
}

/// Returns `true` only for the exact loopback origin this server is bound to.
fn origin_is_allowed(origin: &str, port: u16) -> bool {
    origin.eq_ignore_ascii_case(&format!("http://127.0.0.1:{port}"))
        || origin.eq_ignore_ascii_case(&format!("http://localhost:{port}"))
}

enum WorkflowAction {
    Save,
    Revert,
}

enum Route {
    Index,
    Status,
    Config,
    Runs,
    RunsSearch,
    Events(String),
    Diff(String),
    Details(String),
    RunWorkflow(String),
    Follow(String),
    Browser(String),
    BrowserSettings,
    Cancel(String),
    Merge(String),
    Compact(String),
    BringResults(String),
    Rewind(String),
    ChangedFiles(String),
    TakeBack(String),
    BringBack(String),
    Fork(String),
    Rename(String),
    Delete(String),
    Inbox(String),
    Steer(String),
    MergeQueue,
    WorkflowDetail(String),
    WorkflowEdit(String, WorkflowAction),
    WorkflowPreflight,
    WorkflowRetryStep,
    GoalRun,
    Approve(String),
    Attachments(String),
    PrivatePrepare,
    PrivateHeaders,
    PrivateColumns,
    PrivateHidden,
    PrivateNames,
    PrivateDelete,
    PrivateAdded,
    MicScript,
    UiScript,
    Dictation,
    DictationQuiet,
    DictationLive,
    Tts,
    VoicePacks,
    VoicePackInstall,
    VoicePackRemove,
    VoicePackWords,
    Meetings,
    MeetingFile,
    MeetingStart,
    MeetingStop,
    MeetingSettings,
    MeetingPickFolder,
    PickProject,
    MeetingReveal,
    MeetingRename,
    MeetingDelete,
    MeetingRenameSpeaker,
    MeetingBookmark,
    Caffeinate,
    DraftAttachment,
    AttachmentFile(String, String),
    Settings,
    Memory,
    MemoryDetail(i64),
    MemoryUpdate(i64),
    MemoryDelete(i64),
    Keys,
    Files,
    AgentCommands,
    Reload,
    Skills,
    Endpoints,
    Bots,
    Board,
    Decisions,
    Decision(i64),
    RunFiles(String),
    RunFile(String),
    RunFileRaw(String),
    RunFileReveal(String),
    /// Opens a page in the user's own browser.
    RunFileOpen(String),
    /// Runs a page and shows it.
    RunFileRun(String),
    /// What the user does in a page that runs: the session, then the page.
    RunPage(String, String),
    Features,
    Looking,
    Load,
    Themes,
    Rooms,
    Routines,
    SkillsDelete,
    SkillsRecommend,
    SkillsUsage,
    SkillsCandidates,
    SkillsCandidatesApprove,
    SkillsCandidatesReject,
    SkillsExplore,
    Maintenance,
    MaintenanceRun,
    MaintenanceConfig,
    Providers,
    ProvidersVerify,
    ProvidersLogin,
    Quota,
    Backlog,
    Mcp,
    McpTest,
    Onboarding,
    Update,
    Costs,
    Performance,
    DiffReview(String),
    Retrospective(String),
    RetrospectiveSave(String),
    WorkflowValidate,
    NotFound,
}

/// Builds a route from the `:param` segments of its path pattern; `None` when
/// a parameter is not valid for that route.
type RouteBuilder = fn(&[&str]) -> Option<Route>;

/// Every path the server answers. The first match wins, so fixed paths come
/// before patterns that would also match them.
static ROUTES: &[(&str, RouteBuilder)] = &[
    ("/", |_| Some(Route::Index)),
    ("/mic.js", |_| Some(Route::MicScript)),
    ("/ui.js", |_| Some(Route::UiScript)),
    ("/api/status", |_| Some(Route::Status)),
    ("/api/config", |_| Some(Route::Config)),
    ("/api/runs", |_| Some(Route::Runs)),
    ("/api/runs/search", |_| Some(Route::RunsSearch)),
    ("/api/merge-queue", |_| Some(Route::MergeQueue)),
    ("/api/goal", |_| Some(Route::GoalRun)),
    ("/api/settings", |_| Some(Route::Settings)),
    ("/api/memory", |_| Some(Route::Memory)),
    ("/api/keys", |_| Some(Route::Keys)),
    ("/api/files", |_| Some(Route::Files)),
    ("/api/agent-commands", |_| Some(Route::AgentCommands)),
    ("/api/reload", |_| Some(Route::Reload)),
    ("/api/skills", |_| Some(Route::Skills)),
    ("/api/endpoints", |_| Some(Route::Endpoints)),
    ("/api/bots", |_| Some(Route::Bots)),
    ("/api/routines", |_| Some(Route::Routines)),
    ("/api/rooms", |_| Some(Route::Rooms)),
    ("/api/board", |_| Some(Route::Board)),
    ("/api/decisions", |_| Some(Route::Decisions)),
    ("/api/decisions/:id", |p| {
        p[0].parse().ok().map(Route::Decision)
    }),
    ("/api/features", |_| Some(Route::Features)),
    ("/api/looking", |_| Some(Route::Looking)),
    ("/api/themes", |_| Some(Route::Themes)),
    ("/api/load", |_| Some(Route::Load)),
    ("/api/skills/delete", |_| Some(Route::SkillsDelete)),
    ("/api/skills/recommend", |_| Some(Route::SkillsRecommend)),
    ("/api/skills/usage", |_| Some(Route::SkillsUsage)),
    ("/api/skills/candidates", |_| Some(Route::SkillsCandidates)),
    ("/api/skills/candidates/approve", |_| {
        Some(Route::SkillsCandidatesApprove)
    }),
    ("/api/skills/candidates/reject", |_| {
        Some(Route::SkillsCandidatesReject)
    }),
    ("/api/skills/explore", |_| Some(Route::SkillsExplore)),
    ("/api/maintenance", |_| Some(Route::Maintenance)),
    ("/api/maintenance/run", |_| Some(Route::MaintenanceRun)),
    ("/api/maintenance/config", |_| {
        Some(Route::MaintenanceConfig)
    }),
    ("/api/providers", |_| Some(Route::Providers)),
    ("/api/providers/verify", |_| Some(Route::ProvidersVerify)),
    ("/api/providers/login", |_| Some(Route::ProvidersLogin)),
    ("/api/quota", |_| Some(Route::Quota)),
    ("/api/backlog", |_| Some(Route::Backlog)),
    ("/api/mcp", |_| Some(Route::Mcp)),
    ("/api/mcp/test", |_| Some(Route::McpTest)),
    ("/api/onboarding", |_| Some(Route::Onboarding)),
    ("/api/update", |_| Some(Route::Update)),
    ("/api/costs", |_| Some(Route::Costs)),
    ("/api/performance", |_| Some(Route::Performance)),
    ("/api/workflows/validate", |_| Some(Route::WorkflowValidate)),
    ("/api/workflows/preflight", |_| {
        Some(Route::WorkflowPreflight)
    }),
    ("/api/workflows/retry-step", |_| {
        Some(Route::WorkflowRetryStep)
    }),
    ("/api/dictation", |_| Some(Route::Dictation)),
    ("/api/dictation/quiet", |_| Some(Route::DictationQuiet)),
    ("/api/dictation/live", |_| Some(Route::DictationLive)),
    ("/api/tts", |_| Some(Route::Tts)),
    ("/api/voice-packs", |_| Some(Route::VoicePacks)),
    ("/api/voice-packs/install", |_| {
        Some(Route::VoicePackInstall)
    }),
    ("/api/voice-packs/remove", |_| Some(Route::VoicePackRemove)),
    ("/api/voice-packs/words", |_| Some(Route::VoicePackWords)),
    ("/api/meetings", |_| Some(Route::Meetings)),
    ("/api/meetings/file", |_| Some(Route::MeetingFile)),
    ("/api/meetings/start", |_| Some(Route::MeetingStart)),
    ("/api/meetings/stop", |_| Some(Route::MeetingStop)),
    ("/api/meetings/settings", |_| Some(Route::MeetingSettings)),
    ("/api/projects/pick", |_| Some(Route::PickProject)),
    ("/api/meetings/pick-folder", |_| {
        Some(Route::MeetingPickFolder)
    }),
    ("/api/meetings/reveal", |_| Some(Route::MeetingReveal)),
    ("/api/meetings/rename", |_| Some(Route::MeetingRename)),
    ("/api/meetings/delete", |_| Some(Route::MeetingDelete)),
    ("/api/meetings/rename-speaker", |_| {
        Some(Route::MeetingRenameSpeaker)
    }),
    ("/api/meetings/bookmark", |_| Some(Route::MeetingBookmark)),
    ("/api/caffeinate", |_| Some(Route::Caffeinate)),
    ("/api/attachments", |_| Some(Route::DraftAttachment)),
    ("/api/private/prepare", |_| Some(Route::PrivatePrepare)),
    ("/api/private/headers", |_| Some(Route::PrivateHeaders)),
    ("/api/private/columns", |_| Some(Route::PrivateColumns)),
    ("/api/private/hidden", |_| Some(Route::PrivateHidden)),
    ("/api/private/names", |_| Some(Route::PrivateNames)),
    ("/api/private/delete", |_| Some(Route::PrivateDelete)),
    ("/api/private/added", |_| Some(Route::PrivateAdded)),
    ("/api/memory/:id", |p| {
        Some(Route::MemoryDetail(p[0].parse().ok()?))
    }),
    ("/api/memory/:id/update", |p| {
        Some(Route::MemoryUpdate(p[0].parse().ok()?))
    }),
    ("/api/memory/:id/delete", |p| {
        Some(Route::MemoryDelete(p[0].parse().ok()?))
    }),
    ("/api/attachments/:bucket/:file", |p| {
        Some(Route::AttachmentFile(p[0].to_owned(), p[1].to_owned()))
    }),
    ("/api/workflows/:name", |p| {
        Some(Route::WorkflowDetail(workflow_name(p[0])?))
    }),
    ("/api/workflows/:name/save", |p| {
        Some(Route::WorkflowEdit(
            workflow_name(p[0])?,
            WorkflowAction::Save,
        ))
    }),
    ("/api/workflows/:name/revert", |p| {
        Some(Route::WorkflowEdit(
            workflow_name(p[0])?,
            WorkflowAction::Revert,
        ))
    }),
    ("/api/runs/:id/attachments", |p| {
        Some(Route::Attachments(p[0].to_owned()))
    }),
    ("/api/runs/:id/events", |p| {
        Some(Route::Events(p[0].to_owned()))
    }),
    ("/api/runs/:id/diff-review", |p| {
        Some(Route::DiffReview(p[0].to_owned()))
    }),
    ("/api/runs/:id/diff", |p| Some(Route::Diff(p[0].to_owned()))),
    ("/api/runs/:id/retrospective/save", |p| {
        Some(Route::RetrospectiveSave(p[0].to_owned()))
    }),
    ("/api/runs/:id/retrospective", |p| {
        Some(Route::Retrospective(p[0].to_owned()))
    }),
    ("/api/runs/:id/details", |p| {
        Some(Route::Details(p[0].to_owned()))
    }),
    ("/api/runs/:id/workflow", |p| {
        Some(Route::RunWorkflow(p[0].to_owned()))
    }),
    ("/api/browser", |_| Some(Route::BrowserSettings)),
    ("/api/runs/:id/browser", |p| {
        Some(Route::Browser(p[0].to_owned()))
    }),
    ("/api/runs/:id/follow", |p| {
        Some(Route::Follow(p[0].to_owned()))
    }),
    ("/api/runs/:id/cancel", |p| {
        Some(Route::Cancel(p[0].to_owned()))
    }),
    ("/api/runs/:id/merge", |p| {
        Some(Route::Merge(p[0].to_owned()))
    }),
    ("/api/runs/:id/results", |p| {
        Some(Route::BringResults(p[0].to_owned()))
    }),
    ("/api/runs/:id/compact", |p| {
        Some(Route::Compact(p[0].to_owned()))
    }),
    ("/api/runs/:id/changed-files", |p| {
        Some(Route::ChangedFiles(p[0].to_owned()))
    }),
    ("/api/runs/:id/take-back", |p| {
        Some(Route::TakeBack(p[0].to_owned()))
    }),
    ("/api/runs/:id/bring-back", |p| {
        Some(Route::BringBack(p[0].to_owned()))
    }),
    ("/api/runs/:id/rewind", |p| {
        Some(Route::Rewind(p[0].to_owned()))
    }),
    ("/api/runs/:id/fork", |p| Some(Route::Fork(p[0].to_owned()))),
    ("/api/runs/:id/rename", |p| {
        Some(Route::Rename(p[0].to_owned()))
    }),
    ("/api/runs/:id/delete", |p| {
        Some(Route::Delete(p[0].to_owned()))
    }),
    ("/api/runs/:id/files", |p| {
        Some(Route::RunFiles(p[0].to_owned()))
    }),
    ("/api/runs/:id/file", |p| {
        Some(Route::RunFile(p[0].to_owned()))
    }),
    ("/api/runs/:id/file/raw", |p| {
        Some(Route::RunFileRaw(p[0].to_owned()))
    }),
    ("/api/runs/:id/file/reveal", |p| {
        Some(Route::RunFileReveal(p[0].to_owned()))
    }),
    ("/api/runs/:id/file/open", |p| {
        Some(Route::RunFileOpen(p[0].to_owned()))
    }),
    ("/api/runs/:id/file/run", |p| {
        Some(Route::RunFileRun(p[0].to_owned()))
    }),
    ("/api/runs/:id/page/:page", |p| {
        Some(Route::RunPage(p[0].to_owned(), p[1].to_owned()))
    }),
    ("/api/runs/:id/inbox", |p| {
        Some(Route::Inbox(p[0].to_owned()))
    }),
    ("/api/runs/:id/steer", |p| {
        Some(Route::Steer(p[0].to_owned()))
    }),
    ("/api/approvals/:id", |p| {
        Some(Route::Approve(p[0].to_owned()))
    }),
];

/// The only routes that answer without the access key. They serve fixed files,
/// because the browser cannot attach the key to a page or script load.
fn is_public(route: &Route) -> bool {
    matches!(route, Route::Index | Route::MicScript | Route::UiScript)
}

fn route(path: &str) -> Route {
    ROUTES
        .iter()
        .find_map(|(pattern, build)| build(&path_params(pattern, path)?))
        .unwrap_or(Route::NotFound)
}

/// Matches `path` against `pattern` and returns its `:param` segments.
fn path_params<'p>(pattern: &str, path: &'p str) -> Option<Vec<&'p str>> {
    let mut params = Vec::new();
    let mut segments = path.split('/');
    for expected in pattern.split('/') {
        let segment = segments.next()?;
        if !expected.starts_with(':') {
            if segment != expected {
                return None;
            }
        } else if segment.is_empty() {
            return None;
        } else {
            params.push(segment);
        }
    }
    segments.next().is_none().then_some(params)
}

fn workflow_name(name: &str) -> Option<String> {
    dingo_core::config::validate_role_name(name).ok()?;
    Some(name.to_owned())
}

/// Decodes a basic percent-encoded query value (`+` -> space, `%XX` -> byte).
fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
            out.push(bytes[i]);
            i += 1;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query_param(query: &str, name: &str) -> Option<String> {
    for pair in query.split('&') {
        if let Some((key, value)) = pair.split_once('=') {
            if key == name {
                return Some(percent_decode(value));
            }
        }
    }
    None
}

/// Extracts the `after=<i64>` parameter from a query string, if present and valid.
fn parse_after(query: &str) -> Option<i64> {
    query_param(query, "after").and_then(|v| v.parse::<i64>().ok())
}

/// Extracts the `before=<i64>` parameter from a query string, if present and valid.
fn parse_before(query: &str) -> Option<i64> {
    query_param(query, "before").and_then(|v| v.parse::<i64>().ok())
}

/// Parses and clamps the `limit` parameter of `/api/runs/<id>/events`.
fn events_limit(query: &str) -> usize {
    query_param(query, "limit")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(MAX_EVENTS_PER_RESPONSE)
        .clamp(1, MAX_EVENTS_PER_RESPONSE)
}

fn current_cwd() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// `not_sent` tells the page that Dingo refused the text of the user, so that it did not arrive.
fn json_error(message: &str) -> String {
    match message.find(private_chat::NOT_SENT) {
        Some(at) => serde_json::json!({ "error": &message[at..], "not_sent": true }),
        None => serde_json::json!({ "error": message }),
    }
    .to_string()
}

// ---------------------------------------------------------------------------
// Daemon IPC Bridge
// ---------------------------------------------------------------------------

fn write_daemon_envelope(
    stream: &mut LocalStream,
    req_id: Option<String>,
    request: ClientRequest,
) -> Result<(), String> {
    let envelope = ClientEnvelope {
        req_id,
        protocol_version: Some(PROTOCOL_VERSION),
        request,
    };
    let line = serde_json::to_string(&envelope).map_err(|e| e.to_string())?;
    writeln!(stream, "{line}").map_err(|e| format!("daemon write failed: {e}"))?;
    stream
        .flush()
        .map_err(|e| format!("daemon flush failed: {e}"))
}

fn decode_daemon_line(line: &str) -> Option<(Option<String>, ServerMessage)> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(env) = serde_json::from_str::<ServerEnvelope>(trimmed) {
        return Some((env.req_id, env.message));
    }
    serde_json::from_str::<ServerMessage>(trimmed)
        .ok()
        .map(|m| (None, m))
}

fn ensure_daemon(data_dir: &Path) -> Result<(), String> {
    if is_daemon_running(data_dir) {
        return Ok(());
    }
    crate::spawn_daemon(data_dir)
}

fn encode_daemon_envelope(
    req_id: Option<String>,
    request: ClientRequest,
) -> Result<String, String> {
    let envelope = ClientEnvelope {
        req_id,
        protocol_version: Some(PROTOCOL_VERSION),
        request,
    };
    serde_json::to_string(&envelope).map_err(|e| e.to_string())
}

fn is_transient_socket_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::NotConnected
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::UnexpectedEof
    )
}

/// What is known about a request to the daemon when no answer came.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CallOutcome {
    /// The request never reached a daemon.
    NotSent,
    /// The daemon answered that it did not start it.
    Rejected,
    /// The daemon may have the request, so it must not be sent a second time.
    Unconfirmed,
}

struct CallFailure {
    outcome: CallOutcome,
    retry: bool,
    message: String,
}

impl CallFailure {
    fn new(outcome: CallOutcome, retry: bool, message: String) -> Self {
        Self {
            outcome,
            retry,
            message,
        }
    }
}

fn daemon_call_once(
    data_dir: &Path,
    req_id: &str,
    ping_id: &str,
    payload: &[u8],
    timeout: Duration,
) -> Result<Vec<ServerMessage>, CallFailure> {
    let mut stream = LocalStream::connect(socket_path(data_dir)).map_err(|e| {
        CallFailure::new(
            CallOutcome::NotSent,
            is_transient_socket_error(&e),
            format!("cannot connect to dingo daemon: {e}"),
        )
    })?;
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    stream.write_all(payload).map_err(|e| {
        CallFailure::new(
            CallOutcome::Unconfirmed,
            is_transient_socket_error(&e),
            format!("daemon write failed: {e}"),
        )
    })?;
    stream.flush().map_err(|e| {
        CallFailure::new(
            CallOutcome::Unconfirmed,
            is_transient_socket_error(&e),
            format!("daemon flush failed: {e}"),
        )
    })?;

    let deadline = Instant::now() + timeout;
    let mut reader = BufReader::new(stream);
    let mut collected = Vec::new();
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        if remaining.is_zero() {
            break;
        }
        let _ = reader.get_ref().set_read_timeout(Some(remaining));
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => {
                if collected.is_empty() {
                    return Err(CallFailure::new(
                        CallOutcome::Unconfirmed,
                        true,
                        "daemon closed socket before replying".into(),
                    ));
                }
                break;
            }
            Ok(_) => {
                let Some((rid, msg)) = decode_daemon_line(&line) else {
                    continue;
                };
                if matches!(msg, ServerMessage::Pong) && rid.as_deref() == Some(ping_id) {
                    return Ok(collected);
                }
                if let ServerMessage::Error { message } = &msg {
                    if rid.as_deref() == Some(req_id) {
                        let outcome = if message.starts_with(START_UNCONFIRMED) {
                            CallOutcome::Unconfirmed
                        } else {
                            CallOutcome::Rejected
                        };
                        return Err(CallFailure::new(outcome, false, message.clone()));
                    }
                    // Ignore unrelated broadcast errors from concurrent runs.
                    continue;
                }
                if rid.as_deref() == Some(req_id) || rid.is_none() {
                    collected.push(msg);
                }
            }
            Err(_) => break,
        }
    }
    Err(CallFailure::new(
        CallOutcome::Unconfirmed,
        false,
        "Daemon did not confirm the request. Check the session before resending.".into(),
    ))
}

/// Sends a request to the daemon followed by a `Ping` barrier on the same
/// socket, collecting matching replies until `Pong` (or deadline).
/// Retries once after re-ensuring the daemon if the socket broke before any reply.
fn daemon_call(
    data_dir: &Path,
    request: ClientRequest,
    timeout: Duration,
) -> Result<Vec<ServerMessage>, String> {
    let req_id = next_web_req_id();
    let ping_id = next_web_req_id();
    let req_line = encode_daemon_envelope(Some(req_id.clone()), request)?;
    let ping_line = encode_daemon_envelope(Some(ping_id.clone()), ClientRequest::Ping)?;
    let payload = format!("{req_line}\n{ping_line}\n");

    ensure_daemon(data_dir)?;
    match daemon_call_once(data_dir, &req_id, &ping_id, payload.as_bytes(), timeout) {
        Ok(msgs) => Ok(msgs),
        Err(failure) if failure.retry => {
            ensure_daemon(data_dir)?;
            daemon_call_once(data_dir, &req_id, &ping_id, payload.as_bytes(), timeout)
                .map_err(|failure| failure.message)
        }
        Err(failure) => Err(failure.message),
    }
}

/// Sends a private start once and never again on its own. The reply tells a clear refusal from a
/// lost or unclear answer, so that only a definite no frees the copy.
fn daemon_call_private(
    data_dir: &Path,
    request: ClientRequest,
    timeout: Duration,
) -> Result<Vec<ServerMessage>, CallFailure> {
    let req_id = next_web_req_id();
    let ping_id = next_web_req_id();
    let not_sent = |message: String| CallFailure::new(CallOutcome::NotSent, false, message);
    let req_line = encode_daemon_envelope(Some(req_id.clone()), request).map_err(not_sent)?;
    let ping_line =
        encode_daemon_envelope(Some(ping_id.clone()), ClientRequest::Ping).map_err(not_sent)?;
    let payload = format!("{req_line}\n{ping_line}\n");

    ensure_daemon(data_dir).map_err(not_sent)?;
    daemon_call_once(data_dir, &req_id, &ping_id, payload.as_bytes(), timeout)
}

/// Collects currently pending permission approval requests from the running daemon.
fn fetch_pending_approvals(
    data_dir: &Path,
) -> (bool, Vec<ApprovalRequest>, Option<PermissionMode>) {
    if !is_daemon_running(data_dir) {
        return (false, Vec::new(), None);
    }
    let Ok(mut stream) = LocalStream::connect(socket_path(data_dir)) else {
        return (false, Vec::new(), None);
    };
    let timeout = Duration::from_millis(800);
    let _ = stream.set_write_timeout(Some(timeout));
    let ping_id = next_web_req_id();
    if write_daemon_envelope(&mut stream, Some(ping_id.clone()), ClientRequest::Ping).is_err() {
        return (false, Vec::new(), None);
    }
    let deadline = Instant::now() + timeout;
    let mut reader = BufReader::new(stream);
    let mut approvals = Vec::new();
    let mut active_mode = None;
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        if remaining.is_zero() {
            break;
        }
        let _ = reader.get_ref().set_read_timeout(Some(remaining));
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let Some((rid, msg)) = decode_daemon_line(&line) else {
                    continue;
                };
                match msg {
                    ServerMessage::PermissionModeChanged { mode } => active_mode = Some(mode),
                    ServerMessage::ApprovalRequested { request } => approvals.push(request),
                    ServerMessage::Pong if rid.as_deref() == Some(ping_id.as_str()) => break,
                    _ => {}
                }
            }
        }
    }
    (true, approvals, active_mode)
}

// ---------------------------------------------------------------------------
// Read Endpoints
// ---------------------------------------------------------------------------

/// Counts runs that still occupy the daemon: queued work and anything mid-flight.
fn count_active_runs(data_dir: &Path) -> usize {
    let Ok(store) = crate::open_store(data_dir) else {
        return 0;
    };
    let Ok(runs) = store.list_runs(ACTIVE_RUN_SCAN_LIMIT) else {
        return 0;
    };
    runs.iter()
        .filter(|run| {
            matches!(
                run.status,
                RunStatus::Queued
                    | RunStatus::Running
                    | RunStatus::Verifying
                    | RunStatus::Reviewing
            )
        })
        .count()
}

/// A request of an agent, with the session it comes from.
fn with_owner(data_dir: &Path, run_id: &str, mut item: serde_json::Value) -> serde_json::Value {
    let Ok(run) = resolve_run(data_dir, run_id) else {
        return item;
    };
    item["owner"] = serde_json::json!({
        "name": run.display_name(), "project_root": run.project_root,
        "role": run.role_name, "provider": run.provider.name()
    });
    View::of(data_dir, &run.project_root).all(item).on_screen()
}

fn api_status(data_dir: &Path, host: WebHost) -> String {
    let (daemon_running, pending_approvals, active_mode) = fetch_pending_approvals(data_dir);
    let pending_approvals: Vec<_> = pending_approvals
        .into_iter()
        .map(|req| with_owner(data_dir, &req.run_id, serde_json::json!(req)))
        .collect();
    let expired_approvals: Vec<_> = crate::open_store(data_dir)
        .and_then(|store| {
            store
                .list_runtime_requests(None, true)
                .map_err(|e| e.to_string())
        })
        .map(|requests| {
            requests
                .into_iter()
                .filter(|req| req.status == RuntimeRequestStatus::Expired)
                .take(50)
                .map(|req| with_owner(data_dir, &req.run_id, serde_json::json!(req)))
                .collect()
        })
        .unwrap_or_default();
    let cwd = current_cwd();
    let daemon_stale = daemon_running && crate::is_daemon_stale(data_dir);
    let update_available = host.update_available() || daemon_stale;
    let active_runs = count_active_runs(data_dir);
    serde_json::json!({
        "daemon_running": daemon_running,
        "daemon_stale": daemon_stale,
        "permission_mode": active_mode.unwrap_or_else(||dingo_core::permissions::load_permission_policy(&cwd, data_dir).mode),
        "cwd_is_home": is_home(&cwd),
        "cwd": cwd,
        "git_hash": env!("DINGO_GIT_HASH"),
        "update_available": update_available,
        "can_reload": host.can_restart(),
        "active_runs": active_runs,
        "pending_approvals": pending_approvals,
        "background_runs": dingo_core::adapter::kept::working_in_the_background(data_dir),
        "expired_approvals": expired_approvals,
        "waiting_decisions": read_decisions(data_dir, "").unwrap_or_default(),
    })
    .to_string()
}

fn api_config(data_dir: &Path, query: &str) -> String {
    let project_root = query_param(query, "project_root")
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(current_cwd);

    let cfg = ProjectConfig::load_from_dir(&project_root)
        .ok()
        .flatten()
        .unwrap_or_default();

    let roles: Vec<serde_json::Value> = discover_roles(&project_root)
        .into_iter()
        .map(|r| {
            serde_json::json!({
                "name": r.name,
                "description": r.description,
                "provider": r.provider.map(|w| w.name()),
                "model": r.model,
            })
        })
        .collect();

    let workflows: Vec<serde_json::Value> = workflows::workflow_catalog(&project_root)
        .map(|(spec, w)| {
            serde_json::json!({
                "name": w.name,
                "description": w.description,
                "steps": w.steps,
                "source": w.source,
                "dependencies": spec.steps.into_iter().map(|step| serde_json::json!({
                    "id": step.id, "role": step.role, "needs": step.depends_on
                })).collect::<Vec<_>>(),
            })
        })
        .collect();

    let providers = dingo_core::providers::all();
    let provider_ids: Vec<&str> = providers.iter().map(|p| p.id.name()).collect();
    let provider_names: Vec<serde_json::Value> = providers
        .iter()
        .map(|p| {
            serde_json::json!({
                "id": p.id,
                "name": p.name,
                "label": p.label,
                "env_var": p.key_env(),
                "same_as": same_account(p),
            })
        })
        .collect();

    let skills: Vec<serde_json::Value> = dingo_core::skills::discover_skills(&project_root)
        .into_iter()
        .map(|s| {
            serde_json::json!({
                "name": s.name,
                "description": s.description,
            })
        })
        .collect();

    let persisted_overrides = load_persisted_role_overrides(data_dir);
    let mut role_routing = serde_json::Map::new();
    for role_name in ["alpha", "hunter", "watchdog", "scout", "learner"] {
        let (rw, rm) = dingo_core::config::resolve_role_with_overrides(
            &cfg,
            &project_root,
            &persisted_overrides,
            role_name,
        );
        let eff = dingo_core::config::resolve_effort_with_overrides(
            &cfg,
            &persisted_overrides,
            None,
            role_name,
        );
        role_routing.insert(
            role_name.to_owned(),
            serde_json::json!({
                "provider": rw.name(),
                "model": rm,
                "effort": eff,
            }),
        );
    }
    let (default_provider, default_model) = cfg.resolve_role_with_file(&project_root, "alpha");
    let cached_providers = cached_providers_snapshot();

    let souls = dingo_core::souls::discover_souls(&project_root);

    let recommended_provider = cached_providers
        .as_ref()
        .and_then(|snap| snap.get("recommended_provider"))
        .and_then(|v| v.as_str())
        .map(str::to_owned);

    serde_json::json!({
        "cwd_is_home": is_home(&project_root),
        "cwd": project_root,
        "daemon_running": is_daemon_running(data_dir),
        "default_provider": default_provider.name(),
        "recommended_provider": recommended_provider,
        "default_model": default_model,
        "role_routing": role_routing,
        "providers": cached_providers,
        "default_workflow": cfg.default_workflow_name(),
        "provider_ids": provider_ids,
        "roles": roles,
        "workflows": workflows,
        "skills": skills,
        "souls": souls,
        "permission_modes": ["auto", "ask", "read-only"],
        "provider_names": provider_names,
        "provider_modes": dingo_core::providers::modes::overview(data_dir),
        "effort_levels": ["low", "medium", "high", "xhigh"],
        "key_store": key_store(),
    })
    .to_string()
}

const PROVIDER_CACHE_TTL: Duration = Duration::from_secs(120);

fn provider_cache() -> &'static Mutex<Option<(Instant, serde_json::Value)>> {
    static CACHE: OnceLock<Mutex<Option<(Instant, serde_json::Value)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn cached_providers_snapshot() -> Option<serde_json::Value> {
    provider_cache().lock().ok().and_then(|g| {
        g.as_ref()
            .filter(|(fetched_at, _)| fetched_at.elapsed() < PROVIDER_CACHE_TTL)
            .map(|(_, v)| v.clone())
    })
}

fn invalidate_provider_cache() {
    if let Ok(mut guard) = provider_cache().lock() {
        *guard = None;
    }
}

fn binary_on_path(name: &str) -> bool {
    let resolved = dingo_core::cli_shims::resolve_cli_binary(name);
    resolved != Path::new(name)
}

fn read_codex_configured_model() -> Option<String> {
    let home = crate::home_dir()?;
    let raw = std::fs::read_to_string(home.join(".codex").join("config.toml")).ok()?;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            break;
        }
        let Some(rest) = trimmed.strip_prefix("model") else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(val) = rest.strip_prefix('=') else {
            continue;
        };
        let val = val.trim();
        let extracted = if let Some(inner) = val.strip_prefix('"') {
            inner.split('"').next()
        } else if let Some(inner) = val.strip_prefix('\'') {
            inner.split('\'').next()
        } else {
            val.split('#').next().map(str::trim)
        };
        if let Some(model) = extracted.map(str::trim).filter(|s| !s.is_empty()) {
            return Some(model.to_owned());
        }
    }
    None
}

/// Where Dingo keeps an API key on this computer, in the words of the user. `None` would mean
/// that a key has to come from an environment variable; every system has a store now.
pub(crate) fn key_store() -> Option<&'static str> {
    static NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    Some(NAME.get_or_init(dingo_core::credentials::key_store_name))
}

fn dedup_models(mut list: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    list.retain(|m| {
        let k = m.trim().to_ascii_lowercase();
        !k.is_empty() && seen.insert(k)
    });
    list
}

/// The provider that stands for the same account, when this is a second way to it.
fn same_account(provider: &Provider) -> Option<ProviderId> {
    let tool = provider.tool().filter(|_| provider.api().is_some())?;
    dingo_core::providers::of_program(tool).map(|(first, _)| first.id)
}

/// Models to offer for `provider` while it has not listed its own.
pub(crate) fn known_models(provider: &Provider) -> Vec<String> {
    let cached = match provider.facts {
        Facts::Claude => Some(model_catalog::claude_model_ids()),
        Facts::Codex => model_catalog::codex_model_ids(),
        _ => None,
    };
    cached.unwrap_or_else(|| provider.models.iter().map(|m| (*m).to_owned()).collect())
}

/// The provider that takes an API key under this name.
pub(crate) fn key_provider(name: &str) -> Result<&'static Provider, String> {
    let name = name.trim();
    let named = name.parse::<ProviderId>().ok().map(ProviderId::provider);
    named.filter(|p| p.key_env().is_some()).ok_or_else(|| {
        let known: Vec<&str> = dingo_core::providers::with_key()
            .map(|(p, _)| p.id.name())
            .collect();
        format!(
            "unknown API key provider '{name}' (supported: {})",
            known.join(", ")
        )
    })
}

fn auth_kind(provider: &Provider) -> &'static str {
    match provider.sign_in {
        SignIn::Key(_) => "api_key",
        SignIn::Server(_) => "local",
        SignIn::Command { .. } if provider.program().is_some() => "cli_oauth",
        SignIn::Command { .. } => "oauth",
    }
}

/// What the catalog says about Ollama: ready only when a model is installed.
fn ollama_state(models: Option<Vec<String>>) -> (bool, String, Vec<String>) {
    match models {
        None => (false, "Not running".to_owned(), Vec::new()),
        Some(models) if models.is_empty() => (
            false,
            "Running, but no model is installed".to_owned(),
            models,
        ),
        Some(models) => (true, "Local server running".to_owned(), models),
    }
}

/// Resolves where an API key would come from: env, keychain, both, or nothing.
fn api_key_auth_source(env_var: &str, provider: &str) -> &'static str {
    let in_env = std::env::var(env_var)
        .ok()
        .is_some_and(|v| !v.trim().is_empty());
    let in_keychain = dingo_core::credentials::read_provider_api_key(provider).is_some();
    match (in_env, in_keychain) {
        (true, true) => "env+keychain",
        (true, false) => "env",
        (false, true) => "keychain",
        (false, false) => "none",
    }
}

fn probe_providers_catalog(data_dir: &Path) -> serde_json::Value {
    provider_catalog(data_dir, true)
}

fn provider_catalog(data_dir: &Path, live: bool) -> serde_json::Value {
    let home = crate::home_dir();
    let quota = live
        .then(|| crate::open_store(data_dir).ok())
        .flatten()
        .map(|store| dingo_core::quota::collect_quota_snapshot(&store));

    let has_claude_creds = home
        .as_ref()
        .is_some_and(|h| h.join(".claude").join(".credentials.json").is_file())
        || dingo_core::credentials::claude_signed_in();
    let has_antigravity_creds = dingo_core::credentials::resolve_antigravity_token().is_ok();
    let has_codex_auth_file = home
        .as_ref()
        .is_some_and(|h| h.join(".codex").join("auth.json").is_file());
    let has_codex_auth = has_codex_auth_file
        || std::env::var("OPENAI_API_KEY")
            .ok()
            .is_some_and(|v| !v.trim().is_empty());
    let codex_cfg_model = read_codex_configured_model();

    let ollama_models = dingo_core::ollama::installed_ollama_models();
    let ollama_empty = ollama_models.as_ref().is_some_and(Vec::is_empty);

    let live_name = |provider_key: &str, model: &str| -> Option<String> {
        let status = quota.as_ref()?.provider(provider_key)?;
        let live = status.models.iter().find(|m| m.id == model)?;
        live.display_name.clone()
    };
    let live_models = |provider_key: &str| -> Vec<String> {
        quota
            .as_ref()
            .and_then(|snap| snap.provider(provider_key))
            .map(|p| p.models.iter().map(|m| m.id.clone()).collect())
            .unwrap_or_default()
    };

    let mut entries = Vec::new();
    for provider in dingo_core::providers::all() {
        let id = provider.id.name();
        let installed = provider.is_installed();
        let listed = live_models(id);
        let mut own = Vec::new();
        // Where the login comes from, or `none`.
        let mut auth_source = match (provider.id, provider.sign_in) {
            (ProviderId::CLAUDE, _) if has_claude_creds => "cli",
            (ProviderId::CLAUDE, _) => api_key_auth_source("ANTHROPIC_API_KEY", "anthropic"),
            (ProviderId::CODEX, _) if has_codex_auth_file => "cli",
            (ProviderId::CODEX, _) => api_key_auth_source("OPENAI_API_KEY", "openai"),
            (_, SignIn::Key(env)) => api_key_auth_source(env, id),
            (_, SignIn::Command { .. }) if provider.program().is_some() && installed => "cli",
            (_, SignIn::Command { .. }) => "none",
            (_, SignIn::Server(_)) => "local",
        };
        let (mut available, mut status) = match (provider.id, provider.sign_in) {
            (ProviderId::OLLAMA, _) => {
                let (ok, status, models) = ollama_state(ollama_models.clone());
                own = models;
                (ok, status)
            }
            (_, SignIn::Key(_)) => {
                let ok = auth_source != "none";
                (
                    ok,
                    if ok { "API key set" } else { "API key missing" }.to_owned(),
                )
            }
            (_, SignIn::Server(_)) => {
                let probe = provider.probe();
                (probe.available, probe.status)
            }
            (_, SignIn::Command { .. }) if provider.program().is_some() => {
                let signed_in = match provider.id {
                    ProviderId::CLAUDE => auth_source != "none",
                    ProviderId::CODEX => has_codex_auth,
                    ProviderId::OPENCODE => !listed.is_empty(),
                    ProviderId::AGY => !listed.is_empty() || has_antigravity_creds,
                    // Only the program knows, and says so when it starts.
                    _ => true,
                };
                let status = match (installed, signed_in) {
                    (false, _) => "Not installed".to_owned(),
                    (true, false) if provider.id == ProviderId::OPENCODE => {
                        "Installed, no models yet".to_owned()
                    }
                    (true, false) => "Installed, not signed in".to_owned(),
                    (true, true) if !listed.is_empty() => format!("Live · {} models", listed.len()),
                    (true, true) => "Logged in · CLI ready".to_owned(),
                };
                (installed && signed_in, status)
            }
            (_, SignIn::Command { .. }) => {
                let ok = match provider.id {
                    ProviderId::CLAUDE_OAUTH => has_claude_creds,
                    _ => has_antigravity_creds,
                };
                if ok {
                    auth_source = "oauth";
                }
                let status = match ok {
                    true if !listed.is_empty() => format!("Live · {} models", listed.len()),
                    true => "Logged in · OAuth".to_owned(),
                    false => "Not logged in".to_owned(),
                };
                (ok, status)
            }
        };
        if !available && matches!(provider.sign_in, SignIn::Server(_)) {
            auth_source = "none";
        }
        let mut is_live = available && (!listed.is_empty() || !own.is_empty());
        if provider.id == ProviderId::CODEX && available {
            if let Some(model) = &codex_cfg_model {
                status = format!("Logged in · {model}");
                is_live = true;
            }
        }
        let mut models = match (available, listed.is_empty(), own.is_empty()) {
            (true, false, _) => listed,
            (_, _, false) => own,
            _ => {
                let set = codex_cfg_model
                    .clone()
                    .filter(|_| provider.id == ProviderId::CODEX);
                set.into_iter().chain(known_models(provider)).collect()
            }
        };
        if provider.id == ProviderId::OPENAI {
            if let Ok(profiles) =
                crate::open_store(data_dir).and_then(|db| db.endpoints().map_err(|e| e.to_string()))
            {
                if !available
                    && profiles
                        .iter()
                        .any(|p| p.base_url.starts_with("http://") || p.key().is_some())
                {
                    available = true;
                    status = "Compatible profile configured · OpenAI API key missing".to_owned();
                    auth_source = "profile";
                    models.clear();
                }
                models.extend(profiles.iter().map(|p| p.route()));
            }
        }
        models = dedup_models(models);
        let model_info: BTreeMap<&str, ModelInfo> = models
            .iter()
            .filter_map(|model| {
                let known = model_catalog::model_info(provider.id, model);
                let name = live_name(id, model);
                if known.is_none() && name.is_none() {
                    return None;
                }
                let mut info = known.unwrap_or_default();
                info.name = info.name.or(name);
                Some((model.as_str(), info))
            })
            .collect();
        let resolved_cli = provider.tool().and_then(|bin| {
            let path = dingo_core::cli_shims::resolve_cli_binary(bin);
            (path != Path::new(bin)).then(|| path.display().to_string())
        });
        let cli_installed = provider.tool().map(|_| resolved_cli.is_some());
        // A server that runs without a model needs the model, not a second server.
        let login_command = if provider.id == ProviderId::OLLAMA && ollama_empty {
            Some(dingo_core::ollama::OLLAMA_PULL_COMMAND)
        } else {
            provider.sign_in_command()
        };
        entries.push(serde_json::json!({
            "id": id,
            "name": provider.name,
            "label": provider.label,
            "about": provider.about,
            "available": available,
            "status": status,
            "live": is_live,
            "models": models,
            "model_info": model_info,
            "auth_kind": auth_kind(provider),
            "auth_source": auth_source,
            "cli_installed": cli_installed,
            "cli_path": resolved_cli,
            "env_var": provider.key_env(),
            "login_command": login_command,
            "install_url": provider.install_url,
        }));
    }

    // The list begins with what Dingo recommends.
    let ready = entries.iter().find(|entry| entry["available"] == true);
    let recommended_provider = ready.map(|entry| entry["id"].clone());
    let ready_count = entries
        .iter()
        .filter(|entry| entry["available"].as_bool() == Some(true))
        .count();

    serde_json::json!({
        "providers": entries,
        "recommended_provider": recommended_provider,
        "ready_count": ready_count,
    })
}

fn api_providers(data_dir: &Path, query: &str) -> String {
    let force_refresh = query_param(query, "refresh").as_deref() == Some("1");
    if !force_refresh {
        if let Some(cached) = cached_providers_snapshot() {
            return cached.to_string();
        }
    }
    let payload = probe_providers_catalog(data_dir);
    if let Ok(mut guard) = provider_cache().lock() {
        *guard = Some((Instant::now(), payload.clone()));
    }
    // Runs after this response so a slow Models API never delays the page.
    thread::spawn(|| {
        if model_catalog::refresh_claude_models() {
            invalidate_provider_cache();
        }
    });
    payload.to_string()
}

/// The provider that a JSON POST body names.
fn provider_from_body(body: &str) -> Result<&'static Provider, (u16, String)> {
    let val = parse_json_body(body)?;
    let id = val
        .get("provider")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if id.is_empty() {
        return Err((400, json_error("provider is required")));
    }
    let known = id.parse::<ProviderId>().map(ProviderId::provider);
    known.map_err(|_| (400, json_error(&format!("unknown provider '{id}'"))))
}

fn provider_entry_from_catalog(
    payload: &serde_json::Value,
    provider: &str,
) -> Option<serde_json::Value> {
    payload
        .get("providers")?
        .as_array()?
        .iter()
        .find(|entry| entry.get("id").and_then(|v| v.as_str()) == Some(provider))
        .cloned()
}

/// Escapes a string for embedding in an AppleScript string literal.
fn apple_script_literal(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

/// POST /api/providers/verify — re-probes a single provider and refreshes the cache.
fn api_verify_provider(data_dir: &Path, body: &str) -> (u16, String) {
    let provider = match provider_from_body(body) {
        Ok(provider) => provider.id,
        Err(err) => return err,
    };
    // These list their models only when asked, which takes a moment.
    let live = [
        ProviderId::ANTIGRAVITY,
        ProviderId::AGY,
        ProviderId::OPENCODE,
    ]
    .contains(&provider);
    let provider = provider.name();
    let mut payload = provider_catalog(data_dir, live);
    let Some(entry) = provider_entry_from_catalog(&payload, provider) else {
        return (400, json_error("unknown provider"));
    };
    // Preserve previously discovered models for unrelated backends.
    if !live {
        if let Some(mut cached) = cached_providers_snapshot() {
            if let Some(row) = cached["providers"]
                .as_array_mut()
                .and_then(|rows| rows.iter_mut().find(|v| v["id"] == provider))
            {
                *row = entry.clone();
                payload = cached;
            }
        }
    }
    if let Ok(mut guard) = provider_cache().lock() {
        if live || guard.is_some() {
            *guard = Some((Instant::now(), payload.clone()));
        }
    }
    let providers = payload
        .get("providers")
        .cloned()
        .unwrap_or_else(|| serde_json::json!([]));
    (
        200,
        serde_json::json!({
            "ok": true,
            "provider": entry,
            "providers": providers,
        })
        .to_string(),
    )
}

/// POST /api/providers/login — launches the provider's login/start flow when possible.
fn api_provider_login(_data_dir: &Path, body: &str) -> (u16, String) {
    let provider = match provider_from_body(body) {
        Ok(provider) => provider,
        Err(err) => return err,
    };
    invalidate_provider_cache();
    let (bin, command) = match provider.sign_in {
        SignIn::Key(_) => {
            return (
                400,
                json_error("use /api/keys to set an API key for this provider"),
            );
        }
        SignIn::Server(command) => {
            return (
                200,
                serde_json::json!({
                    "ok": true,
                    "launched": false,
                    "command": command,
                    "message": "Start the app or run this command, then choose Check again.",
                })
                .to_string(),
            );
        }
        SignIn::Command { run, tool } => (tool, run),
    };
    if !binary_on_path(bin) {
        let install_url = provider.install_url;
        return (
            200,
            serde_json::json!({
                "ok": false,
                "launched": false,
                "install_url": install_url,
                "message": format!(
                    "{bin} is not installed. Install it from its official page, then sign in."
                ),
            })
            .to_string(),
        );
    }
    let launched = open_login_terminal(bin, command);
    let message = if launched {
        "A terminal opened for the sign-in. Finish it there, then choose Check again."
    } else {
        "Run this command in a terminal, then choose Check again."
    };
    (
        200,
        serde_json::json!({
            "ok": true,
            "launched": launched,
            "command": command,
            "message": message,
        })
        .to_string(),
    )
}

/// Opens a terminal window that runs `command`, a login command of [`provider_login_command`].
/// Linux has no terminal that is always there, so the user gets the command instead.
fn open_login_terminal(bin: &str, command: &str) -> bool {
    if std::env::var_os("DINGO_TEST_NO_GUI").is_some() {
        return false;
    }
    let mut cmd;
    if cfg!(target_os = "macos") {
        cmd = Command::new("osascript");
        cmd.arg("-e").arg(format!(
            "tell application \"Terminal\"\nactivate\ndo script \"{}\"\nend tell",
            apple_script_literal(command)
        ));
    } else if cfg!(windows) {
        cmd = Command::new("cmd");
        cmd.args(windows_login_args(command));
        // Dingo also finds a CLI in install folders that are not on PATH; the window has to too.
        let program = dingo_core::cli_shims::resolve_cli_binary(bin);
        let path = std::env::var_os("PATH").unwrap_or_default();
        let dirs = program
            .parent()
            .map(Path::to_path_buf)
            .into_iter()
            .chain(std::env::split_paths(&path));
        if let Ok(path) = std::env::join_paths(dirs) {
            cmd.env("PATH", path);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            // Only the login gets a window, not the `cmd` that opens it.
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
    } else {
        return false;
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// `cmd` arguments that open a new window and keep it open after `command`, so that the user
/// can read what the login said. `start` takes its first quoted argument as the title.
fn windows_login_args(command: &str) -> Vec<&str> {
    let mut args = vec!["/C", "start", "Dingo sign-in", "cmd", "/K"];
    args.extend(command.split_whitespace());
    args
}

/// A run for the page. A private one has its real names, or says why not.
fn shown_run_json(data_dir: &Path, run: &RunRecord) -> serde_json::Value {
    let view = View::of(data_dir, &run.project_root);
    let mut json = view.all(run_json(run)).on_screen();
    if view.is_private() {
        json["private"] = serde_json::json!(true);
        json["names_hidden"] = serde_json::json!(view.names_are_hidden());
        json["private_folder"] = serde_json::json!(view.folder_name());
    }
    json
}

fn run_json(run: &RunRecord) -> serde_json::Value {
    let context = run.context_used.map(|used| {
        let model = run.routing.as_ref().and_then(|r| r.model.as_deref());
        let info = model.and_then(|model| model_catalog::model_info(run.provider, model));
        serde_json::json!({ "used": used, "window": info.and_then(|i| i.context) })
    });
    serde_json::json!({
        "id": run.id,
        "parent_run_id": run.parent_run_id,
        "bot_id": run.bot_id,
        "trigger": run.trigger,
        "name": run.display_name(),
        "generated_name": run.has_generated_name(),
        "status": run.status.as_str(),
        "role": run.role_name,
        "provider": run.provider.name(),
        "routing": run.routing,
        "watchdog": run.watchdog.map(|r| r.name()),
        "project_root": run.project_root,
        "prompt": run.prompt,
        "tokens": {
            "in": run.input_tokens,
            "out": run.output_tokens,
            "cache_read": run.cache_read_tokens,
            "cache_write": run.cache_write_tokens
        },
        "context": context,
        "cost_usd": known_run_cost(run),
        "branch": run.branch_name,
        "base_branch": run.base_branch,
        "created_at_ms": run.created_at_ms,
        "updated_at_ms": run.updated_at_ms,
        "summary": run.summary,
        "error": run.error,
        "end": run.end.as_ref().map(|end| end.to_json()),
        "waits_until_ms": run.waits_until_ms,
    })
}

/// Estimated cost as `/api/costs` reports it, or `None` when only the backend's default price
/// could be applied because the model's own price is unknown.
fn known_run_cost(run: &RunRecord) -> Option<f64> {
    let cost = estimate_run_cost(run);
    let known =
        cost.pricing_source == PricingSource::ModelMatch || run.provider == ProviderId::OLLAMA;
    known.then_some(cost.estimated_usd)
}

/// Parses and clamps the `limit` parameter of `/api/runs`.
///
/// Defaults to [`RUN_LIMIT_DEFAULT`] and is clamped to `1..=RUN_LIMIT_MAX`; the
/// response shape (`{"runs":[...]}`) is unchanged so older clients keep working.
fn runs_limit(query: &str) -> usize {
    query_param(query, "limit")
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(RUN_LIMIT_DEFAULT)
        .clamp(1, RUN_LIMIT_MAX)
}

/// Newest runs first, bounded by `?limit=` (see [`runs_limit`]).
fn api_runs(data_dir: &Path, query: &str) -> String {
    let limit = runs_limit(query);
    let store = match crate::open_store(data_dir) {
        Ok(store) => store,
        Err(err) => return json_error(&err),
    };
    match store.workspace_runs(limit) {
        Ok(runs) => {
            let seats = store.workflow_seats().unwrap_or_default();
            let with_seat = |run: &RunRecord| {
                let mut json = shown_run_json(data_dir, run);
                json["workflow"] = serde_json::json!(seats.get(&run.id));
                json
            };
            let items: Vec<serde_json::Value> = runs.iter().map(with_seat).collect();
            serde_json::json!({ "runs": items }).to_string()
        }
        Err(err) => json_error(&err.to_string()),
    }
}

/// Parses and clamps the `limit` parameter of `/api/runs/search`.
fn search_limit(query: &str) -> usize {
    query_param(query, "limit")
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(SEARCH_LIMIT_DEFAULT)
        .clamp(1, SEARCH_LIMIT_MAX)
}

/// Longest `?q=` accepted by `/api/runs/search`; longer input is rejected instead of being fed
/// to FTS/LIKE, which keeps a hostile client from pushing giant patterns.
const SEARCH_QUERY_MAX_CHARS: usize = 200;

/// Runs whose id, fields, or persisted event text match `?q=` (FTS5 with LIKE fallback).
///
/// Read-only and bounded: empty queries skip the store entirely, `q` is capped at
/// [`SEARCH_QUERY_MAX_CHARS`], and `limit` defaults to [`SEARCH_LIMIT_DEFAULT`] and is clamped
/// to `1..=SEARCH_LIMIT_MAX`.
fn api_runs_search(data_dir: &Path, query: &str) -> String {
    let raw_query = query_param(query, "q").unwrap_or_default();
    let trimmed = raw_query.trim();
    if trimmed.is_empty() {
        return serde_json::json!({ "run_ids": [] }).to_string();
    }
    if trimmed.chars().count() > SEARCH_QUERY_MAX_CHARS {
        return json_error(&format!(
            "search query is too long (max {SEARCH_QUERY_MAX_CHARS} characters)"
        ));
    }
    let limit = search_limit(query);
    let store = match crate::open_store(data_dir) {
        Ok(store) => store,
        Err(err) => return json_error(&err),
    };
    match store.search_runs(trimmed, limit) {
        Ok(runs) => {
            let run_ids: Vec<String> = runs.into_iter().map(|run| run.id).collect();
            serde_json::json!({ "run_ids": run_ids }).to_string()
        }
        Err(err) => json_error(&err.to_string()),
    }
}

fn resolve_run(data_dir: &Path, run_id: &str) -> Result<RunRecord, String> {
    let store = crate::open_store(data_dir)?;
    store
        .find_run_by_prefix(run_id)
        .map_err(|err| err.to_string())?
        .ok_or_else(|| format!("run '{run_id}' not found"))
}

fn is_working(run: &RunRecord) -> bool {
    matches!(
        run.status,
        RunStatus::Queued | RunStatus::Running | RunStatus::Verifying | RunStatus::Reviewing
    )
}

/// One page of the `events` of a private run, which are all of them: a pseudonym can begin in the
/// event before the page. `run` was read before them, so that nothing is held back at its end.
fn private_events(
    view: &View,
    run: &RunRecord,
    events: Vec<StoredEvent>,
    after: Option<i64>,
    before: Option<i64>,
    limit: usize,
) -> serde_json::Value {
    let of_page = |seq: i64| match (before, after) {
        (Some(before), _) => seq < before,
        (None, Some(after)) => seq > after,
        (None, None) => true,
    };
    let seqs = events.iter().map(|event| event.seq);
    let mut page: Vec<i64> = seqs.filter(|seq| of_page(*seq)).collect();
    let truncated = page.len() > limit;
    if before.is_none() && after.is_some() {
        page.truncate(limit);
    } else {
        page.drain(..page.len().saturating_sub(limit));
    }
    let (first, last) = (page.first().copied(), page.last().copied());
    let shown = view.events(events, is_working(run), |event| {
        Some(event.seq) >= first && first.is_some() && Some(event.seq) <= last
    });
    serde_json::json!({ "run_id": run.id, "events": shown, "truncated": truncated })
}

fn api_events(
    data_dir: &Path,
    run_id: &str,
    after: Option<i64>,
    before: Option<i64>,
    limit: usize,
) -> String {
    let run = match resolve_run(data_dir, run_id) {
        Ok(run) => run,
        Err(err) => return json_error(&err),
    };
    let store = match crate::open_store(data_dir) {
        Ok(store) => store,
        Err(err) => return json_error(&err),
    };

    let view = View::of(data_dir, &run.project_root);
    if view.is_private() {
        return match store.list_events(&run.id) {
            Ok(events) => private_events(&view, &run, events, after, before, limit).to_string(),
            Err(err) => json_error(&err.to_string()),
        };
    }

    // `before` pages backwards: fetch one extra row so `truncated` tells the client that
    // even older events exist beyond the oldest row in this page.
    if let Some(seq) = before {
        return match store.list_events_before(&run.id, seq, limit.saturating_add(1)) {
            Ok(mut events) => {
                let truncated = events.len() > limit;
                if truncated {
                    events.drain(..events.len() - limit);
                }
                serde_json::json!({ "run_id": run.id, "events": events, "truncated": truncated })
                    .to_string()
            }
            Err(err) => json_error(&err.to_string()),
        };
    }

    let events = match after {
        Some(seq) => store.list_events_after(&run.id, seq),
        None => store.list_events(&run.id),
    };
    match events {
        Ok(mut events) => {
            let truncated = events.len() > limit;
            if truncated {
                if after.is_none() {
                    let drop_count = events.len() - limit;
                    events.drain(..drop_count);
                } else {
                    events.truncate(limit);
                }
            }
            serde_json::json!({ "run_id": run.id, "events": events, "truncated": truncated })
                .to_string()
        }
        Err(err) => json_error(&err.to_string()),
    }
}

fn map_inbox_io_err(err: std::io::Error) -> (u16, String) {
    let status = match err.kind() {
        std::io::ErrorKind::InvalidInput => 400,
        std::io::ErrorKind::NotFound => 404,
        _ => 500,
    };
    (status, json_error(&err.to_string()))
}

fn api_inbox(data_dir: &Path, run_id: &str) -> (u16, String) {
    let state = match load_inbox(data_dir, run_id) {
        Ok(state) => state,
        Err(err) => return map_inbox_io_err(err),
    };
    let (steer_count, queue_count) = match pending_lane_counts(data_dir, run_id) {
        Ok(counts) => counts,
        Err(err) => return map_inbox_io_err(err),
    };
    let mut messages = state.messages;
    messages.sort_by_key(|message| message.enqueued_seq);
    if let Ok(run) = resolve_run(data_dir, run_id) {
        messages = View::of(data_dir, &run.project_root)
            .all(messages)
            .on_screen();
    }
    (
        200,
        serde_json::json!({
            "run_id": state.run_id,
            "steer_count": steer_count,
            "queue_count": queue_count,
            "messages": messages,
        })
        .to_string(),
    )
}

/// When the user wrote a message that waited in the page for `waited_ms` before it was sent. The
/// page tells how long, since its clock can be another one.
fn written_ms(body: &serde_json::Value) -> i64 {
    let waited = body["waited_ms"].as_i64().unwrap_or(0);
    now_ms().saturating_sub(waited.max(0))
}

fn next_steer_message_id() -> String {
    let n = WEB_REQ_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("steer-{}-{n}", now_ms())
}

fn api_steer(data_dir: &Path, run_id: &str, body: &str) -> (u16, String) {
    let val = match parse_json_body(body) {
        Ok(val) => val,
        Err(err) => return err,
    };
    let text = match val.get("body") {
        Some(serde_json::Value::String(text)) => text.trim().to_owned(),
        Some(_) => return (400, json_error("body must be a string")),
        None => return (400, json_error("body is required")),
    };
    if text.is_empty() {
        return (400, json_error("body is required"));
    }
    let message_id = match val.get("id") {
        None | Some(serde_json::Value::Null) => next_steer_message_id(),
        Some(serde_json::Value::String(id)) if !id.trim().is_empty() => id.trim().to_owned(),
        Some(serde_json::Value::String(_)) => {
            return (400, json_error("id must not be blank"));
        }
        Some(_) => return (400, json_error("id must be a string")),
    };
    let wake_on_restart = match val.get("wake_on_restart") {
        None | Some(serde_json::Value::Null) => false,
        Some(serde_json::Value::Bool(wake)) => *wake,
        Some(_) => return (400, json_error("wake_on_restart must be a boolean")),
    };
    // The user writes to a working agent. One that has just ended gets an ordinary message.
    if val.get("only_while_working") == Some(&serde_json::Value::Bool(true)) {
        let working =
            resolve_run(data_dir, run_id).is_ok_and(|run| run.status == RunStatus::Running);
        if !working {
            return (200, r#"{"ok":true,"working":false}"#.to_owned());
        }
    }
    let text = UserText::from(text);
    let (message, left) = match enqueue_from_user(
        data_dir,
        run_id,
        &message_id,
        &text,
        wake_on_restart,
        written_ms(&val),
    ) {
        Ok(accepted) => accepted,
        Err(err) => return map_inbox_io_err(err),
    };
    let (steer_count, queue_count) = match pending_lane_counts(data_dir, run_id) {
        Ok(counts) => counts,
        Err(err) => return map_inbox_io_err(err),
    };
    (
        200,
        serde_json::json!({
            "ok": true,
            "message": message,
            "left": left,
            "steer_count": steer_count,
            "queue_count": queue_count,
        })
        .to_string(),
    )
}

fn truncate_diff_utf8(diff: String, max_bytes: usize) -> String {
    let total = diff.len();
    if total <= max_bytes {
        return diff;
    }
    let mut cut = max_bytes;
    while cut > 0 && !diff.is_char_boundary(cut) {
        cut -= 1;
    }
    if let Some(nl) = diff[..cut].rfind('\n') {
        cut = nl + 1;
    }
    let mut out = diff[..cut].to_owned();
    out.push_str(&format!(
        "\n[diff truncated: showing {cut} of {total} bytes]\n"
    ));
    out
}

/// Reads a run's changes with `read(base, branch)`. A run without its own branch has none.
/// The error is a ready JSON body.
fn read_run_changes<T: Default>(
    run: &RunRecord,
    read: impl FnOnce(&str, &str) -> Result<T, WorkspaceError>,
) -> Result<(T, Option<DiffBase>), String> {
    let (Some(recorded), Some(branch)) = (run.base_branch.as_deref(), run.branch_name.as_deref())
    else {
        return Ok((T::default(), None));
    };
    let base = resolve_diff_base(&run.project_root, recorded, branch).map_err(|err| {
        let reason = match err {
            DiffBaseError::BranchMissing(_) => "branch_missing",
            DiffBaseError::BaseMissing(_) => "base_missing",
            DiffBaseError::Workspace(_) => return json_error(&err.to_string()),
        };
        serde_json::json!({ "error": err.to_string(), "reason": reason }).to_string()
    })?;
    let changes = read(&base.name, branch).map_err(|err| json_error(&err.to_string()))?;
    Ok((changes, Some(base)))
}

/// Serializes a diff response together with the base it was computed from.
fn with_diff_base(mut body: serde_json::Value, base: Option<DiffBase>) -> String {
    if let Some(base) = base {
        body["base"] = base.name.into();
        if let Some(missing) = base.missing {
            body["base_missing"] = missing.into();
        }
    }
    body.to_string()
}

fn collect_run_diff(run: &RunRecord) -> Result<(String, Option<DiffBase>), String> {
    read_run_changes(run, |base, branch| {
        diff_worktree_branch(&run.project_root, base, branch, false)
            .map(|diff| truncate_diff_utf8(diff, MAX_DIFF_BYTES))
    })
}

fn api_diff(data_dir: &Path, run_id: &str, summary: bool) -> String {
    let run = match resolve_run(data_dir, run_id) {
        Ok(run) => run,
        Err(err) => return json_error(&err),
    };
    let body = if summary {
        read_run_changes(&run, |base, branch| {
            branch_file_stats(&run.project_root, base, branch)
        })
        .map(|(files, base)| {
            with_diff_base(
                serde_json::json!({ "run_id": run.id, "files": files }),
                base,
            )
        })
    } else {
        collect_run_diff(&run).map(|(diff, base)| {
            with_diff_base(serde_json::json!({ "run_id": run.id, "diff": diff }), base)
        })
    };
    body.unwrap_or_else(|error| error)
}

/// Tries again to bring the results of the last turn of a private session back.
fn api_bring_results(data_dir: &Path, run_id: &str) -> (u16, String) {
    let run = match resolve_run(data_dir, run_id) {
        Ok(run) => run,
        Err(err) => return (404, json_error(&err)),
    };
    let store = match crate::open_store(data_dir) {
        Ok(store) => store,
        Err(err) => return (500, json_error(&err)),
    };
    match private_chat::bring_results_again(&store, data_dir, &run.id) {
        Ok(said) => (
            200,
            serde_json::json!({ "ok": true, "message": said }).to_string(),
        ),
        Err(why) => (409, json_error(&why)),
    }
}

fn api_details(data_dir: &Path, run_id: &str) -> String {
    let run = match resolve_run(data_dir, run_id) {
        Ok(run) => run,
        Err(err) => return json_error(&err),
    };
    let store = match crate::open_store(data_dir) {
        Ok(store) => store,
        Err(err) => return json_error(&err),
    };
    let verifications = match store.list_verifications(&run.id) {
        Ok(items) => items,
        Err(err) => return json_error(&err.to_string()),
    };
    let todos = match store.get_todos(&run.id) {
        Ok(items) => items,
        Err(err) => return json_error(&err.to_string()),
    };
    let checkpoints = match store.list_checkpoints(&run.id) {
        Ok(items) => items,
        Err(err) => return json_error(&err.to_string()),
    };
    let view = View::of(data_dir, &run.project_root);
    let details = view.all(serde_json::json!({
        "run_id": run.id,
        "verifications": verifications,
        "todos": todos,
        "checkpoints": checkpoints,
    }));
    let mut details = details.on_screen();
    if view.is_private() {
        match view.turns(&run) {
            Ok(turns) => details["results"] = serde_json::json!(turns),
            Err(why) => details["results_error"] = serde_json::json!(why),
        }
    }
    details.to_string()
}

fn is_safe_attachment_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg != "."
        && seg != ".."
        && !seg.contains("..")
        && seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

fn api_get_attachment_file(stream: &mut TcpStream, data_dir: &Path, bucket: &str, file: &str) {
    if !is_safe_attachment_segment(bucket) || !is_safe_attachment_segment(file) {
        respond(
            stream,
            400,
            "Bad Request",
            "text/plain; charset=utf-8",
            "invalid attachment path",
        );
        return;
    }
    let content_type = if file.ends_with(".png") {
        "image/png"
    } else if file.ends_with(".jpg") || file.ends_with(".jpeg") {
        "image/jpeg"
    } else {
        respond(
            stream,
            404,
            "Not Found",
            "text/plain; charset=utf-8",
            "unsupported attachment type",
        );
        return;
    };
    let path = data_dir.join("attachments").join(bucket).join(file);
    let Ok(meta) = std::fs::symlink_metadata(&path) else {
        respond(
            stream,
            404,
            "Not Found",
            "text/plain; charset=utf-8",
            "attachment not found",
        );
        return;
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        respond(
            stream,
            404,
            "Not Found",
            "text/plain; charset=utf-8",
            "attachment not found",
        );
        return;
    }
    match std::fs::read(&path) {
        Ok(bytes) => respond_bytes(stream, 200, "OK", content_type, &bytes),
        Err(_) => respond(
            stream,
            404,
            "Not Found",
            "text/plain; charset=utf-8",
            "attachment not found",
        ),
    }
}

struct CaffeinateGuard {
    child: std::process::Child,
    started_at: Instant,
    duration_secs: Option<u64>,
}

fn caffeinate_slot() -> &'static Mutex<Option<CaffeinateGuard>> {
    static SLOT: OnceLock<Mutex<Option<CaffeinateGuard>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

fn caffeinate_snapshot(slot: &mut Option<CaffeinateGuard>) -> String {
    if let Some(g) = slot.as_mut() {
        if matches!(g.child.try_wait(), Ok(Some(_))) {
            *slot = None;
        }
    }
    let (active, elapsed_secs, remaining_secs) = match slot.as_ref() {
        Some(g) => {
            let elapsed = g.started_at.elapsed().as_secs();
            let remaining = g.duration_secs.map(|d| d.saturating_sub(elapsed));
            (true, elapsed, remaining)
        }
        None => (false, 0, None),
    };
    serde_json::json!({
        "active": active,
        "supported": cfg!(target_os = "macos"),
        "elapsed_secs": elapsed_secs,
        "remaining_secs": remaining_secs,
    })
    .to_string()
}

fn api_caffeinate_status() -> String {
    let mut guard = caffeinate_slot().lock().unwrap_or_else(|e| e.into_inner());
    caffeinate_snapshot(&mut guard)
}

fn api_caffeinate_set(body: &str) -> (u16, String) {
    if !cfg!(target_os = "macos") {
        return (501, json_error("Dingo can keep only a Mac awake"));
    }
    let parsed = serde_json::from_str::<serde_json::Value>(body).unwrap_or_default();
    let action = parsed["action"].as_str().unwrap_or("toggle");
    let minutes = parsed["minutes"].as_u64().filter(|&m| m > 0 && m <= 1440);

    let mut guard = caffeinate_slot().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(g) = guard.as_mut() {
        if matches!(g.child.try_wait(), Ok(Some(_))) {
            *guard = None;
        }
    }
    let should_start = match action {
        "on" => true,
        "off" => false,
        _ => guard.is_none() || minutes.is_some(),
    };

    if let Some(mut old) = guard.take() {
        let _ = old.child.kill();
        let _ = old.child.wait();
    }

    if should_start {
        let pid = std::process::id().to_string();
        let mut cmd = Command::new("/usr/bin/caffeinate");
        cmd.args(["-dimsu", "-w", &pid]);
        let duration_secs = minutes.map(|m| m * 60);
        if let Some(secs) = duration_secs {
            cmd.args(["-t", &secs.to_string()]);
        }
        match cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => {
                *guard = Some(CaffeinateGuard {
                    child,
                    started_at: Instant::now(),
                    duration_secs,
                });
            }
            Err(err) => {
                return (
                    500,
                    json_error(&format!("Could not start caffeinate: {err}")),
                );
            }
        }
    }
    (200, caffeinate_snapshot(&mut guard))
}

fn walk_plain_files(
    base: &Path,
    dir: &Path,
    depth: usize,
    q: &str,
    limit: usize,
    out: &mut Vec<String>,
) {
    if out.len() >= limit || depth > 2 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        if out.len() >= limit {
            break;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if name.starts_with('.')
            || matches!(name, "node_modules" | "target" | "dist" | "__pycache__")
        {
            continue;
        }
        if path.is_dir() {
            walk_plain_files(base, &path, depth + 1, q, limit, out);
        } else if path.is_file() {
            if let Ok(rel) = path.strip_prefix(base) {
                let rel_str = rel.to_string_lossy().into_owned();
                if q.is_empty() || rel_str.to_ascii_lowercase().contains(q) {
                    out.push(rel_str);
                }
            }
        }
    }
}

fn api_list_files(data_dir: &Path, query: &str) -> String {
    let project_root = query_param(query, "project_root")
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(current_cwd);
    let q = query_param(query, "q")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let limit = query_param(query, "limit")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(200)
        .clamp(1, 500);
    let list = ["ls-files", "--cached", "--others", "--exclude-standard"];
    let out = dingo_core::git::command(&project_root, &list).and_then(|mut git| git.output());
    let files: Vec<String> = match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
            .lines()
            .filter(|line| !line.is_empty())
            .filter(|line| q.is_empty() || line.to_ascii_lowercase().contains(&q))
            .take(limit)
            .map(str::to_owned)
            .collect(),
        _ => {
            let mut plain = Vec::new();
            walk_plain_files(&project_root, &project_root, 0, &q, limit, &mut plain);
            plain
        }
    };
    let files = View::of(data_dir, &project_root).all(files);
    serde_json::json!({ "files": files }).to_string()
}

fn api_quota(data_dir: &Path, query: &str) -> String {
    if query_param(query, "local").as_deref() == Some("1") {
        return match crate::open_store(data_dir)
            .and_then(|db| dingo_core::quota::local_snapshot(&db).map_err(|e| e.to_string()))
        {
            Ok(data) => serde_json::json!(data).to_string(),
            Err(err) => json_error(&err),
        };
    }
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<Option<(std::time::Instant, dingo_core::quota::QuotaSnapshot)>>,
    > = std::sync::OnceLock::new();
    let force_refresh = query_param(query, "refresh")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(None));
    if !force_refresh {
        if let Ok(guard) = cache.lock() {
            if let Some((at, snap)) = guard.as_ref() {
                if at.elapsed() < std::time::Duration::from_secs(60) {
                    return serde_json::to_string(snap).unwrap_or_else(|_| "{}".to_owned());
                }
            }
        }
    }
    let store = match crate::open_store(data_dir) {
        Ok(store) => store,
        Err(err) => return json_error(&err),
    };
    let snap = dingo_core::quota::collect_quota_snapshot(&store);
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((std::time::Instant::now(), snap.clone()));
    }
    serde_json::to_string(&snap).unwrap_or_else(|_| "{}".to_owned())
}

struct BacklogItem {
    section: String,
    title: String,
    detail: String,
    done: bool,
    line: usize,
}

impl BacklogItem {
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "section": self.section,
            "title": self.title,
            "detail": self.detail,
            "done": self.done,
            "line": self.line,
        })
    }
}

fn parse_backlog_markdown(content: &str) -> Vec<BacklogItem> {
    let mut items = Vec::new();
    let mut section = String::new();
    for (idx, raw_line) in content.lines().enumerate() {
        let trimmed = raw_line.trim();
        if let Some(heading) = trimmed
            .strip_prefix("### ")
            .or_else(|| trimmed.strip_prefix("## "))
        {
            section = heading.trim().to_owned();
            continue;
        }
        let (done, rest) = if let Some(r) = trimmed.strip_prefix("- [ ] ") {
            (false, r.trim())
        } else if let Some(r) = trimmed
            .strip_prefix("- [x] ")
            .or_else(|| trimmed.strip_prefix("- [X] "))
        {
            (true, r.trim())
        } else {
            continue;
        };
        let (title, detail) = if let Some(after_bold) = rest.strip_prefix("**") {
            if let Some(end_bold) = after_bold.find("**") {
                let t = after_bold[..end_bold].trim().to_owned();
                let d = after_bold[end_bold + 2..]
                    .trim_start_matches([' ', '—', '-', ':'])
                    .trim()
                    .to_owned();
                (t, d)
            } else {
                (rest.to_owned(), String::new())
            }
        } else {
            (rest.to_owned(), String::new())
        };
        if !title.is_empty() {
            items.push(BacklogItem {
                section: section.clone(),
                title,
                detail,
                done,
                line: idx + 1,
            });
        }
    }
    items
}

fn api_backlog(data_dir: &Path, query: &str) -> String {
    let project_root = query_param(query, "project_root")
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(current_cwd);
    let worktree_root = query_param(query, "run_id")
        .filter(|s| !s.trim().is_empty())
        .and_then(|rid| {
            crate::open_store(data_dir)
                .ok()?
                .find_run_by_prefix(&rid)
                .ok()?
        })
        .and_then(|run| run.worktree_path)
        .filter(|p| p.is_dir());

    let candidates = ["docs/backlog.md", ".dingo/backlog.md", "BACKLOG.md"];
    for rel in candidates {
        let proj_path = project_root.join(rel);
        let wt_path = worktree_root.as_ref().map(|wt| wt.join(rel));

        let proj_mtime = std::fs::metadata(&proj_path)
            .and_then(|m| m.modified())
            .ok();
        let wt_mtime = wt_path
            .as_ref()
            .and_then(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok());

        let (chosen_path, source) = match (proj_mtime, wt_mtime, wt_path) {
            (Some(pm), Some(wm), Some(wp)) if wm > pm => (wp, "worktree"),
            (None, Some(_), Some(wp)) => (wp, "worktree"),
            (Some(_), _, _) => (proj_path, "project"),
            _ => continue,
        };

        if let Ok(content) = std::fs::read_to_string(&chosen_path) {
            let items = parse_backlog_markdown(&content);
            let open_count = items.iter().filter(|i| !i.done).count();
            let done_count = items.iter().filter(|i| i.done).count();
            let json_items: Vec<serde_json::Value> =
                items.iter().map(BacklogItem::to_json).collect();
            return serde_json::json!({
                "exists": true,
                "path": rel,
                "source": source,
                "open_count": open_count,
                "done_count": done_count,
                "items": json_items,
            })
            .to_string();
        }
    }
    serde_json::json!({
        "exists": false,
        "path": null,
        "source": null,
        "open_count": 0,
        "done_count": 0,
        "items": [],
    })
    .to_string()
}

/// How many workflows of a session the map offers.
const MAP_WORKFLOWS: u32 = 20;

fn api_run_workflow_graph(data_dir: &Path, run_id: &str) -> String {
    let store = match crate::open_store(data_dir) {
        Ok(store) => store,
        Err(err) => return json_error(&err),
    };
    let runs = match store.workflow_runs_for_session(run_id, MAP_WORKFLOWS) {
        Ok(runs) => runs,
        Err(err) => return json_error(&err.to_string()),
    };
    let now = dingo_core::clock::now_ms();
    let workflows: Vec<serde_json::Value> =
        runs.into_iter().map(|wf| workflow_json(wf, now)).collect();
    serde_json::json!({ "workflow": workflows.first(), "workflows": workflows }).to_string()
}

fn workflow_json(wf: dingo_core::store::WorkflowRunSnapshot, now: i64) -> serde_json::Value {
    let steps: Vec<serde_json::Value> = wf
        .steps
        .into_iter()
        .map(|s| {
            let wait_ms = match s.started_at_ms {
                Some(started) => (started - s.queued_at_ms).max(0),
                None if s.status == "pending" => (now - s.queued_at_ms).max(0),
                None => s
                    .finished_at_ms
                    .map(|finished| (finished - s.queued_at_ms).max(0))
                    .unwrap_or(0),
            };
            let run_ms = match s.started_at_ms {
                Some(started) => (s.finished_at_ms.unwrap_or(now) - started).max(0),
                None => 0,
            };
            serde_json::json!({
                "step_id": s.step_id,
                "role": s.role,
                "depends_on": s.depends_on,
                "wave": s.wave,
                "ord": s.ord,
                "status": s.status,
                "run_id": s.run_id,
                "queued_at_ms": s.queued_at_ms,
                "started_at_ms": s.started_at_ms,
                "finished_at_ms": s.finished_at_ms,
                "wait_ms": wait_ms,
                "run_ms": run_ms,
                "error": s.error,
            })
        })
        .collect();
    serde_json::json!({
        "id": wf.id,
        "workflow_name": wf.workflow_name,
        "task": wf.task,
        "status": wf.status,
        "created_at_ms": wf.created_at_ms,
        "finished_at_ms": wf.finished_at_ms,
        "steps": steps,
    })
}

fn enrich_memory_json(
    store: &dingo_core::store::SqliteStore,
    entry: &MemoryEntry,
) -> serde_json::Value {
    let source_run = entry
        .run_id
        .as_deref()
        .and_then(|rid| store.find_run_by_prefix(rid).ok().flatten())
        .map(|run| {
            let prompt_preview: String = run.prompt.chars().take(120).collect();
            serde_json::json!({
                "id": run.id,
                "name": run.name,
                "role": run.role_name,
                "status": run.status,
                "prompt_preview": prompt_preview,
            })
        });
    let mut obj = serde_json::to_value(entry).unwrap_or_else(|_| serde_json::json!({}));
    if let Some(map) = obj.as_object_mut() {
        map.insert(
            "source_run".to_owned(),
            source_run.unwrap_or(serde_json::Value::Null),
        );
    }
    obj
}

fn api_endpoints(data_dir: &Path, body: Option<&str>) -> (u16, String) {
    let store = match crate::open_store(data_dir) {
        Ok(db) => db,
        Err(e) => return (500, json_error(&e)),
    };
    if let Some(body) = body {
        let mut input = match parse_json_body(body) {
            Ok(v) => v,
            Err(e) => return e,
        };
        let key = input.as_object_mut().and_then(|obj| obj.remove("key"));
        let profile: dingo_core::store::endpoints::Endpoint = match serde_json::from_value(input) {
            Ok(v) => v,
            Err(_) => return (400, json_error("expected id, base_url and model")),
        };
        if let Err(e) = store.save_endpoint(&profile) {
            return (400, json_error(&e.to_string()));
        }
        if let Some(key) = key
            .as_ref()
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
        {
            if let Err(e) = dingo_core::credentials::write_provider_api_key(&profile.account(), key)
            {
                return (
                    400,
                    json_error(&format!(
                        "Profile saved, but not its key: {e}. Set {} in your environment instead.",
                        profile.env_name()
                    )),
                );
            }
        }
        if let Ok(mut cache) = provider_cache().lock() {
            *cache = None;
        }
    }
    match store.endpoints() {
        Ok(profiles) => (200, serde_json::json!({"profiles":profiles}).to_string()),
        Err(e) => (500, json_error(&e.to_string())),
    }
}

fn api_bots(data_dir: &Path, query: &str, body: Option<&str>) -> (u16, String) {
    let store = match crate::open_store(data_dir) {
        Ok(s) => s,
        Err(e) => return (500, json_error(&e)),
    };
    let result = if let Some(raw) = body {
        let change = match serde_json::from_str(raw) {
            Ok(v) => v,
            Err(e) => return (400, json_error(&e.to_string())),
        };
        store
            .change_bot(&dingo_core::actor::ActorContext::user(), change)
            .map(|revision| serde_json::json!({"revision":revision}))
    } else {
        store
            .bot_revisions(query_param(query, "id").as_deref())
            .map(|bots| serde_json::json!({"bots":bots}))
    };
    match result {
        Ok(value) => (200, value.to_string()),
        Err(e) => (
            if e.to_string().contains("stale bot revision") {
                409
            } else {
                400
            },
            json_error(&e.to_string()),
        ),
    }
}

fn api_list_memory(data_dir: &Path, query: &str) -> String {
    let store = match crate::open_store(data_dir) {
        Ok(store) => store,
        Err(err) => return json_error(&err),
    };
    let project_root = query_param(query, "project_root")
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(current_cwd);
    let q = query_param(query, "q").unwrap_or_default();
    let kind = query_param(query, "kind")
        .filter(|s| !s.trim().is_empty() && s != "all")
        .and_then(|s| MemoryKind::from_str(&s).ok());
    let limit = query_param(query, "limit")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(50)
        .min(200);

    let result = if query_param(query, "notes").as_deref() == Some("true") {
        store.list_notes(&project_root, limit)
    } else if let Some(bot) = query_param(query, "bot_id") {
        store.recall(&project_root, Some(&bot), &q, kind, limit, false)
    } else if q.trim().is_empty() {
        store.list_memories(&project_root, kind, limit)
    } else {
        store.search_memories(&project_root, &q, kind, limit)
    };
    match result {
        Ok(memories) => {
            let enriched: Vec<serde_json::Value> = memories
                .iter()
                .map(|m| enrich_memory_json(&store, m))
                .collect();
            let memory = dingo_core::config::ProjectConfig::load_from_dir(&project_root)
                .ok()
                .flatten()
                .unwrap_or_default()
                .memory;
            serde_json::json!({
                "project_root": project_root,
                "memories": enriched,
                "headline_limit": memory.inject_limit.clamp(1, 12),
            })
            .to_string()
        }
        Err(err) => json_error(&err.to_string()),
    }
}

fn api_get_memory(data_dir: &Path, id: i64) -> (u16, String) {
    let store = match crate::open_store(data_dir) {
        Ok(store) => store,
        Err(err) => return (500, json_error(&err)),
    };
    match store.get_memory(id) {
        Ok(Some(entry)) => (
            200,
            serde_json::json!({ "memory": enrich_memory_json(&store, &entry) }).to_string(),
        ),
        Ok(None) => (404, json_error(&format!("memory #{id} not found"))),
        Err(err) => (500, json_error(&err.to_string())),
    }
}

fn api_update_memory(data_dir: &Path, id: i64, body: &str) -> (u16, String) {
    let val = match parse_json_body(body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let store = match crate::open_store(data_dir) {
        Ok(s) => s,
        Err(err) => return (500, json_error(&err)),
    };
    let existing = match store.get_memory(id) {
        Ok(Some(entry)) => entry,
        Ok(None) => return (404, json_error(&format!("memory #{id} not found"))),
        Err(err) => return (500, json_error(&err.to_string())),
    };
    let title = val
        .get("title")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or(&existing.title)
        .to_owned();
    let mem_body = val
        .get("body")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or(&existing.body)
        .to_owned();
    if title.is_empty() || mem_body.is_empty() {
        return (400, json_error("title and body are required"));
    }
    let kind = val
        .get("kind")
        .and_then(|v| v.as_str())
        .and_then(|s| MemoryKind::from_str(s).ok())
        .unwrap_or(existing.kind);
    let pinned = val
        .get("pinned")
        .and_then(|v| v.as_bool())
        .unwrap_or(existing.pinned);
    let tags = if val.get("tags").is_some() {
        json_string_array(&val, "tags")
    } else {
        existing.tags
    };
    let files = if val.get("files").is_some() {
        json_string_array(&val, "files")
    } else {
        existing.files
    };
    match store.update_memory(id, kind, &title, &mem_body, &tags, &files, pinned) {
        Ok(Some(updated)) => (
            200,
            serde_json::json!({ "ok": true, "memory": enrich_memory_json(&store, &updated) })
                .to_string(),
        ),
        Ok(None) => (404, json_error(&format!("memory #{id} not found"))),
        Err(err) => (500, json_error(&err.to_string())),
    }
}

fn api_delete_memory(data_dir: &Path, id: i64) -> (u16, String) {
    let store = match crate::open_store(data_dir) {
        Ok(s) => s,
        Err(err) => return (500, json_error(&err)),
    };
    match store.delete_memory(id) {
        Ok(true) => (200, serde_json::json!({ "ok": true, "id": id }).to_string()),
        Ok(false) => (404, json_error(&format!("memory #{id} not found"))),
        Err(err) => (500, json_error(&err.to_string())),
    }
}

// ---------------------------------------------------------------------------
// Write Endpoints (Daemon-Backed)
// ---------------------------------------------------------------------------

fn parse_json_body(body: &str) -> Result<serde_json::Value, (u16, String)> {
    if body.trim().is_empty() {
        return Ok(serde_json::json!({}));
    }
    serde_json::from_str(body).map_err(|e| (400, json_error(&format!("invalid JSON: {e}"))))
}

fn parse_cli_kind(raw: &str) -> Option<ProviderId> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() || s == "default" {
        return None;
    }
    serde_json::from_value::<ProviderId>(serde_json::Value::String(s)).ok()
}

fn parse_permission_mode(raw: &str) -> Option<PermissionMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" => Some(PermissionMode::Auto),
        "ask" => Some(PermissionMode::Ask),
        "read-only" | "readonly" | "read_only" => Some(PermissionMode::ReadOnly),
        _ => None,
    }
}

fn parse_effort_level(raw: &str) -> Option<EffortLevel> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "low" => Some(EffortLevel::Low),
        "medium" => Some(EffortLevel::Medium),
        "high" => Some(EffortLevel::High),
        "xhigh" | "max" => Some(EffortLevel::XHigh),
        _ => None,
    }
}

/// Reads the optional `effort` field. Absent and `null` both mean "no explicit effort".
fn parse_effort_field(body: &serde_json::Value) -> Result<Option<EffortLevel>, (u16, String)> {
    let raw = &body["effort"];
    let effort = raw.as_str().and_then(parse_effort_level);
    if !raw.is_null() && effort.is_none() {
        return Err((400, json_error("invalid effort")));
    }
    Ok(effort)
}

/// A folder that the user typed, with `~` for their home.
fn expand_home(path: &str) -> PathBuf {
    let path = path.trim();
    match path.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with(['/', '\\']) => {
            let home = crate::home_dir().unwrap_or_default();
            home.join(rest.trim_start_matches(['/', '\\']))
        }
        _ => PathBuf::from(path),
    }
}

fn api_start_run(data_dir: &Path, body: &str) -> (u16, String) {
    api_start_run_wait(data_dir, body, Duration::from_secs(10))
}

pub(crate) fn api_start_run_wait(data_dir: &Path, body: &str, wait: Duration) -> (u16, String) {
    let val = match parse_json_body(body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let prompt = val
        .get("prompt")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_owned();
    if prompt.is_empty() {
        return (400, json_error("prompt is required"));
    }
    let trigger = val
        .get("trigger")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| matches!(*s, "bot_chat" | "user"))
        .map(str::to_owned);
    let private_session = match val.get("private_session") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(raw)) if !raw.trim().is_empty() => {
            Some(raw.trim().to_owned())
        }
        Some(_) => return (400, json_error("private_session must be a session id")),
    };
    let project_root = val
        .get("project_root")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(expand_home)
        .unwrap_or_else(|| {
            if trigger.as_deref() == Some("bot_chat") || private_session.is_some() {
                PathBuf::new()
            } else {
                current_cwd()
            }
        });
    if private_session.is_some() && project_root.as_os_str().is_empty() {
        return (
            400,
            json_error("project_root is required for a private session"),
        );
    }
    if !project_root.as_os_str().is_empty() && !project_root.is_dir() {
        let message = format!("Folder not found: {}", project_root.display());
        return (400, json_error(&message));
    }
    let provider = val
        .get("provider")
        .and_then(|v| v.as_str())
        .and_then(parse_cli_kind);
    let watchdog = val
        .get("watchdog")
        .and_then(|v| v.as_str())
        .and_then(parse_cli_kind);
    let no_review = val
        .get("no_review")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let auto_merge = val
        .get("auto_merge")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let parent_run_id = val
        .get("parent_run_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned);
    let role_name = val
        .get("role_name")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(dingo_core::role_id_for_name);
    let isolated_worktree = val
        .get("isolated_worktree")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let model = val
        .get("model")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let effort = match parse_effort_field(&val) {
        Ok(effort) => effort,
        Err(err) => return err,
    };

    let soul = val
        .get("soul")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let meeting_draft = match &val["meeting_draft"] {
        serde_json::Value::Null => None,
        serde_json::Value::String(draft) => Some(draft.clone()),
        _ => return (400, json_error("invalid meeting_draft")),
    };
    if private_session.is_some() && meeting_draft.is_some() {
        return (409, json_error(private_chat::ATTACHMENTS_REFUSED));
    }
    let mut project_root = project_root;
    let mut private_start = None;
    if private_session.is_none()
        && !project_root.as_os_str().is_empty()
        && is_private(data_dir, &project_root)
    {
        return (
            409,
            json_error(
                "This folder is a masked copy of a private session. Start it from that session, not on its own. Nothing was started.",
            ),
        );
    }
    if let Some(session) = private_session.as_deref() {
        if parent_run_id.is_some() {
            return (
                400,
                json_error(
                    "This cannot run in a private session: only you can write there, and nothing else gets to see it. Nothing was started.",
                ),
            );
        }
        if let Some(provider) = provider {
            if provider != ProviderId::CLAUDE {
                return (
                    400,
                    json_error(&format!(
                        "A private session works only with Claude Code for now, and not with {provider}. Choose a model of Claude Code for it. Nothing was started."
                    )),
                );
            }
        }
        match private_sessions::prepared_for_start(data_dir, session, &project_root) {
            Ok((prepared, guard)) => {
                if let Err(err) = guard.protect_start() {
                    return (500, json_error(&err.to_string()));
                }
                project_root = prepared.work;
                private_start = Some(guard);
            }
            Err(err) => return err,
        }
    }
    if meeting_draft.is_some() {
        let checked =
            ensure_daemon(data_dir).and_then(|()| crate::check_daemon_takes_meetings(data_dir));
        if let Err(err) = checked {
            return (503, json_error(&err));
        }
    }

    let req = ClientRequest::Start {
        bot_id: val
            .get("bot_id")
            .and_then(|v| v.as_str())
            .map(str::to_owned),
        trigger,
        project_root,
        prompt: prompt.into(),
        provider,
        watchdog,
        no_review,
        auto_merge,
        parent_run_id,
        role_name,
        isolated_worktree,
        model,
        effort,
        soul,
        meeting_draft,
    };

    let was_private = private_start.is_some();
    let started = if was_private {
        daemon_call_private(data_dir, req, wait)
            .map_err(|failure| (failure.outcome, failure.message))
    } else {
        daemon_call(data_dir, req, wait).map_err(|message| (CallOutcome::Unconfirmed, message))
    };
    if let Some(guard) = private_start {
        if let Err((CallOutcome::NotSent | CallOutcome::Rejected, _)) = &started {
            if let Err(err) = guard.clear_start() {
                return (500, json_error(&err.to_string()));
            }
        }
        drop(guard);
    }
    match started {
        Ok(msgs) => {
            let left = left_of(&msgs);
            let run_id = msgs.into_iter().find_map(|m| match m {
                ServerMessage::Started { run_id } => Some(run_id),
                _ => None,
            });
            (
                201,
                serde_json::json!({ "ok": true, "run_id": run_id, "left": left }).to_string(),
            )
        }
        Err((CallOutcome::Unconfirmed, err)) if was_private => (
            500,
            json_error(&format!(
                "{err} The private copy is kept, so it cannot be started again or deleted."
            )),
        ),
        Err((_, err)) => (500, json_error(&err)),
    }
}

/// At how many places the text of the user can still show a name, when a private session has
/// accepted it.
fn left_of(answers: &[ServerMessage]) -> Option<u64> {
    answers.iter().find_map(|answer| match answer {
        ServerMessage::TextAccepted { left } => Some(*left),
        _ => None,
    })
}

fn api_follow_run(data_dir: &Path, run_id: &str, body: &str) -> (u16, String) {
    let val = match parse_json_body(body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let prompt = val
        .get("prompt")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_owned();
    if prompt.is_empty() {
        return (400, json_error("prompt is required"));
    }
    let no_review = val
        .get("no_review")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let run = match resolve_run(data_dir, run_id) {
        Ok(r) => r,
        Err(err) => return (404, json_error(&err)),
    };

    let req = match val.get("message_id") {
        Some(serde_json::Value::String(id)) if !id.is_empty() && id.len() <= 128 => {
            ClientRequest::FollowOnce {
                run_id: run.id.clone(),
                message_id: id.clone(),
                prompt: prompt.into(),
                no_review,
                written_ms: Some(written_ms(&val)),
            }
        }
        Some(_) => return (400, json_error("Invalid message_id")),
        None => ClientRequest::Follow {
            run_id: run.id.clone(),
            prompt: prompt.into(),
            no_review,
        },
    };
    match daemon_call(data_dir, req, Duration::from_secs(10)) {
        Ok(msgs) => (
            200,
            serde_json::json!({ "ok": true, "run_id": run.id, "left": left_of(&msgs) }).to_string(),
        ),
        Err(err) => (500, json_error(&err)),
    }
}

fn api_cancel_run(data_dir: &Path, run_id: &str) -> (u16, String) {
    let run = match resolve_run(data_dir, run_id) {
        Ok(r) => r,
        Err(err) => return (404, json_error(&err)),
    };
    match daemon_call(
        data_dir,
        ClientRequest::Cancel {
            run_id: run.id.clone(),
        },
        Duration::from_secs(10),
    ) {
        Ok(_) => (
            200,
            serde_json::json!({ "ok": true, "run_id": run.id }).to_string(),
        ),
        Err(err) => (500, json_error(&err)),
    }
}

fn api_merge_run(data_dir: &Path, run_id: &str, body: &str) -> (u16, String) {
    let val = match parse_json_body(body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let squash = val.get("squash").and_then(|v| v.as_bool()).unwrap_or(false);
    let run = match resolve_run(data_dir, run_id) {
        Ok(r) => r,
        Err(err) => return (404, json_error(&err)),
    };
    match daemon_call(
        data_dir,
        ClientRequest::Merge {
            run_id: run.id.clone(),
            squash,
        },
        Duration::from_secs(20),
    ) {
        Ok(msgs) => {
            let message = msgs
                .into_iter()
                .find_map(|m| match m {
                    ServerMessage::Merged { message, .. } => Some(message),
                    _ => None,
                })
                .unwrap_or_else(|| "merged".to_owned());
            (
                200,
                serde_json::json!({ "ok": true, "run_id": run.id, "message": message }).to_string(),
            )
        }
        Err(err) => (500, json_error(&err)),
    }
}

/// Requires the explicit `run_ids` approved in the preview so a stale or
/// accidental request can never merge branches the user did not select.
fn api_merge_queue(data_dir: &Path, body: &str) -> (u16, String) {
    let val = match parse_json_body(body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let run_ids = match val.get("run_ids") {
        Some(serde_json::Value::Array(items)) => {
            let mut ids = Vec::with_capacity(items.len());
            for item in items {
                let Some(id) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                    return (400, json_error("Select branches before merging"));
                };
                ids.push(id.to_owned());
            }
            if ids.is_empty() {
                return (400, json_error("Select branches before merging"));
            }
            ids
        }
        _ => return (400, json_error("Select branches before merging")),
    };
    let squash = val.get("squash").and_then(|v| v.as_bool()).unwrap_or(false);
    match daemon_call(
        data_dir,
        ClientRequest::MergeSelected { squash, run_ids },
        Duration::from_secs(30),
    ) {
        Ok(msgs) => {
            let Some(summary) = msgs.into_iter().find_map(|m| match m {
                ServerMessage::MergeQueueCompleted { summary } => Some(summary),
                _ => None,
            }) else {
                return (
                    502,
                    json_error("Merge result unavailable. Check branch status before retrying."),
                );
            };
            (
                200,
                serde_json::json!({ "ok": true, "summary": summary }).to_string(),
            )
        }
        Err(err) => (500, json_error(&err)),
    }
}

/// Returns the merge-queue candidates without merging anything.
fn api_merge_queue_preview(data_dir: &Path) -> (u16, String) {
    match daemon_call(
        data_dir,
        ClientRequest::MergeQueuePreview,
        Duration::from_secs(10),
    ) {
        Ok(msgs) => {
            let Some(candidates) = msgs.into_iter().find_map(|m| match m {
                ServerMessage::MergeQueuePreview { candidates } => Some(candidates),
                _ => None,
            }) else {
                return (
                    502,
                    json_error("Merge preview unavailable. Check the daemon version."),
                );
            };
            (
                200,
                serde_json::json!({ "candidates": candidates }).to_string(),
            )
        }
        Err(err) => (500, json_error(&err)),
    }
}

fn api_compact_run(data_dir: &Path, run_id: &str) -> (u16, String) {
    let run = match resolve_run(data_dir, run_id) {
        Ok(r) => r,
        Err(err) => return (404, json_error(&err)),
    };
    match daemon_call(
        data_dir,
        ClientRequest::Compact {
            run_id: run.id.clone(),
        },
        Duration::from_secs(15),
    ) {
        Ok(msgs) => {
            let summary = msgs
                .into_iter()
                .find_map(|m| match m {
                    ServerMessage::Compacted { summary, .. } => Some(summary),
                    _ => None,
                })
                .unwrap_or_else(|| "compacted".to_owned());
            let view = View::of(data_dir, &run.project_root);
            let summary = view.text(&summary).on_screen();
            (
                200,
                serde_json::json!({ "ok": true, "run_id": run.id, "summary": summary }).to_string(),
            )
        }
        Err(err) => (500, json_error(&err)),
    }
}

/// The files that taking a message back can put back, so that nobody is asked about none.
fn api_changed_files(data_dir: &Path, run_id: &str, query: &str) -> (u16, String) {
    let Some(before_seq) = query_param(query, "before_seq").and_then(|seq| seq.parse().ok()) else {
        return (400, json_error("missing message position"));
    };
    let found = resolve_run(data_dir, run_id).and_then(|run| {
        let store = crate::open_store(data_dir)?;
        dingo_core::rewind::files_to_put_back(&store, &run, before_seq).map_err(|e| e.to_string())
    });
    match found {
        Ok(files) => (200, serde_json::json!({ "files": files }).to_string()),
        Err(err) => (404, json_error(&err)),
    }
}

/// Longer than Dingo waits for a turn to stop.
const TAKE_BACK_WAIT: Duration = Duration::from_secs(45);

fn change_conversation(data_dir: &Path, request: ClientRequest) -> (u16, String) {
    let changed = daemon_call(data_dir, request, TAKE_BACK_WAIT).and_then(|msgs| {
        let left = left_of(&msgs);
        msgs.into_iter()
            .find_map(|m| match m {
                ServerMessage::ConversationChanged { marker, .. } => Some((marker, left)),
                _ => None,
            })
            .ok_or_else(|| {
                "Dingo did not confirm this. Look at the chat before you try again.".into()
            })
    });
    match changed {
        Ok((marker, left)) => (
            200,
            serde_json::json!({ "ok": true, "marker": marker, "left": left }).to_string(),
        ),
        Err(err) => (409, json_error(&err)),
    }
}

/// Takes a message and everything after it out of the conversation, and sends `prompt` in its
/// place when there is one.
fn api_take_back(data_dir: &Path, run_id: &str, body: &str) -> (u16, String) {
    let val = match parse_json_body(body) {
        Ok(val) => val,
        Err(err) => return err,
    };
    let (Some(before_seq), Some(seen_seq)) = (val["before_seq"].as_i64(), val["seen_seq"].as_i64())
    else {
        return (400, json_error("missing message position"));
    };
    let prompt = val["prompt"].as_str().map(|text| text.trim().to_owned());
    if prompt.as_deref() == Some("") {
        return (400, json_error("Write a message first."));
    }
    let run_id = match resolve_run(data_dir, run_id) {
        Ok(run) => run.id,
        Err(_) => return (404, json_error("This session no longer exists.")),
    };
    let ask = TakeBack {
        run_id,
        before_seq,
        seen_seq,
        own: val["own"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|text| text.as_str().map(UserText::from))
            .collect(),
        restore_files: val["restore_files"] == true,
        prompt: prompt.map(UserText::from),
        no_review: val["no_review"] == true,
    };
    change_conversation(data_dir, ClientRequest::TakeBack(ask))
}

/// Brings back what the newest undo has taken.
fn api_bring_back(data_dir: &Path, run_id: &str, body: &str) -> (u16, String) {
    let val = match parse_json_body(body) {
        Ok(val) => val,
        Err(err) => return err,
    };
    let Some(marker) = val["marker"].as_i64() else {
        return (400, json_error("missing message position"));
    };
    let run_id = match resolve_run(data_dir, run_id) {
        Ok(run) => run.id,
        Err(_) => return (404, json_error("This session no longer exists.")),
    };
    change_conversation(data_dir, ClientRequest::BringBack { run_id, marker })
}

fn api_rewind_run(data_dir: &Path, run_id: &str, body: &str) -> (u16, String) {
    let val = match parse_json_body(body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let steps = val
        .get("steps")
        .and_then(|v| v.as_u64())
        .unwrap_or(1)
        .max(1) as usize;
    let revert_files = val
        .get("revert_files")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let run = match resolve_run(data_dir, run_id) {
        Ok(r) => r,
        Err(err) => return (404, json_error(&err)),
    };
    let request = ClientRequest::Rewind {
        run_id: run.id.clone(),
        steps,
        revert_files,
    };
    match daemon_call(data_dir, request, Duration::from_secs(15)) {
        Ok(msgs) => {
            let info = msgs.into_iter().find_map(|m| match m {
                ServerMessage::Rewound {
                    run_id,
                    commit_sha,
                    label,
                } if run_id == run.id => Some((commit_sha, label)),
                _ => None,
            });
            if info.is_none() {
                return (
                    409,
                    json_error("Undo was not confirmed. Refresh before retrying."),
                );
            }
            (
                200,
                serde_json::json!({
                    "ok": true,
                    "run_id": run.id,
                    "commit_sha": info.as_ref().map(|(c, _)| c),
                    "label": info.as_ref().map(|(_, l)| l),
                })
                .to_string(),
            )
        }
        Err(err) => (500, json_error(&err)),
    }
}

fn api_fork_run(data_dir: &Path, run_id: &str) -> (u16, String) {
    let run = match resolve_run(data_dir, run_id) {
        Ok(r) => r,
        Err(err) => return (404, json_error(&err)),
    };
    match daemon_call(
        data_dir,
        ClientRequest::Fork {
            run_id: run.id.clone(),
        },
        Duration::from_secs(15),
    ) {
        Ok(msgs) => {
            let new_run = msgs.into_iter().find_map(|m| match m {
                ServerMessage::Forked { new_run, .. } => Some(shown_run_json(data_dir, &new_run)),
                _ => None,
            });
            (
                201,
                serde_json::json!({ "ok": true, "new_run": new_run }).to_string(),
            )
        }
        Err(err) => (500, json_error(&err)),
    }
}

fn api_rename_run(data_dir: &Path, run_id: &str, body: &str) -> (u16, String) {
    let val = match parse_json_body(body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let name = val
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_owned();
    if name.is_empty() {
        return (400, json_error("name is required"));
    }
    let run = match resolve_run(data_dir, run_id) {
        Ok(r) => r,
        Err(err) => return (404, json_error(&err)),
    };
    match daemon_call(
        data_dir,
        ClientRequest::Rename {
            run_id: run.id.clone(),
            name: name.clone(),
        },
        Duration::from_secs(10),
    ) {
        Ok(_) => (
            200,
            serde_json::json!({ "ok": true, "run_id": run.id, "name": name }).to_string(),
        ),
        Err(err) => (500, json_error(&err)),
    }
}

/// The desktop app starts Dingo in the home folder, which is no choice of the user.
fn is_home(folder: &Path) -> bool {
    crate::home_dir().is_some_and(|home| home == folder)
}

fn api_delete_run(data_dir: &Path, run_id: &str, body: &str) -> (u16, String) {
    let val = match parse_json_body(body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let force = val.get("force").and_then(|v| v.as_bool()).unwrap_or(false);
    let run = match resolve_run(data_dir, run_id) {
        Ok(r) => r,
        Err(err) => return (404, json_error(&err)),
    };
    match daemon_call(
        data_dir,
        ClientRequest::DeleteRun {
            run_id: run.id.clone(),
            force,
        },
        Duration::from_secs(15),
    ) {
        Ok(msgs) => {
            let stays = msgs.into_iter().find_map(|answer| match answer {
                ServerMessage::Deleted { run_id, stays, .. } if run_id == run.id => stays,
                _ => None,
            });
            (
                200,
                serde_json::json!({ "ok": true, "run_id": run.id, "stays": stays }).to_string(),
            )
        }
        Err(err) if err.contains(workspace::FORCE_HINT) => {
            // The page names what would be lost and offers to delete it too.
            let folder = run.worktree_path.unwrap_or_default();
            let branch = run.branch_name.unwrap_or_default();
            let base = run.base_branch.as_deref();
            let work = workspace::unsaved_work(&run.project_root, &folder, &branch, base);
            (
                409,
                serde_json::json!({ "error": err, "unsaved": work, "folder": folder }).to_string(),
            )
        }
        Err(err) => (500, json_error(&err)),
    }
}

fn workflow_response(
    result: Result<workflows::WorkflowDetail, workflows::EditError>,
) -> (u16, String) {
    match result {
        Ok(detail) => (200, serde_json::json!(detail).to_string()),
        Err(err) => (err.status(), json_error(&err.to_string())),
    }
}

fn api_workflow_detail(data_dir: &Path, name: &str, query: &str) -> (u16, String) {
    let project = query_param(query, "project_root")
        .filter(|root| !root.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(current_cwd);
    workflow_response(workflows::workflow_detail(&project, data_dir, name))
}

fn api_edit_workflow(
    data_dir: &Path,
    name: &str,
    action: WorkflowAction,
    body: &str,
) -> (u16, String) {
    let val = match parse_json_body(body) {
        Ok(val) => val,
        Err(err) => return err,
    };
    let field = |key: &str| {
        val.get(key)
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
    };
    let Some(project) = field("project_root").map(Path::new).filter(|p| p.is_dir()) else {
        return (
            400,
            json_error("project_root must be an existing directory"),
        );
    };
    let Some(revision) = field("expected_revision") else {
        return (400, json_error("expected_revision is required"));
    };
    workflow_response(match action {
        WorkflowAction::Save => {
            let spec: WorkflowSpec = match serde_json::from_value(val["spec"].clone()) {
                Ok(spec) => spec,
                Err(err) => return (400, json_error(&format!("Invalid workflow: {err}"))),
            };
            if !spec.name.eq_ignore_ascii_case(name) {
                return (400, json_error("Workflow name does not match the URL"));
            }
            let copy = val["copy_to_project"].as_bool().unwrap_or(false);
            workflows::save_workflow(project, data_dir, &spec, revision, copy)
        }
        WorkflowAction::Revert => {
            let Some(version) = field("version") else {
                return (400, json_error("version is required"));
            };
            workflows::revert_workflow(project, data_dir, name, revision, version)
        }
    })
}

fn api_run_workflow(data_dir: &Path, body: &str) -> (u16, String) {
    let val = match parse_json_body(body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let task = val
        .get("task")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_owned();
    if task.is_empty() {
        return (400, json_error("task is required"));
    }
    let project_root = val
        .get("project_root")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(current_cwd);
    let workflow_name = val
        .get("workflow_name")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned);
    let parent_run_id = val
        .get("parent_run_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned);
    let preflight =
        match workflows::preflight_workflow_live(&project_root, data_dir, workflow_name.as_deref())
        {
            Ok(preflight) => preflight,
            Err(err) => return workflow_error_response(err),
        };

    match daemon_call(
        data_dir,
        ClientRequest::RunWorkflow {
            project_root,
            workflow_name,
            task,
            parent_run_id,
            models: Vec::new(),
        },
        Duration::from_secs(10),
    ) {
        Ok(_) => (
            201,
            serde_json::json!({ "ok": true, "preflight": preflight }).to_string(),
        ),
        Err(err) => (500, json_error(&err)),
    }
}

fn workflow_error_response(err: workflows::WorkflowError) -> (u16, String) {
    let status = match &err {
        workflows::WorkflowError::NotFound(_) => 404,
        workflows::WorkflowError::InvalidName(_)
        | workflows::WorkflowError::InvalidStep(_)
        | workflows::WorkflowError::UnknownDependency { .. }
        | workflows::WorkflowError::CycleDetected => 400,
        _ => 500,
    };
    (status, json_error(&err.to_string()))
}

/// POST /api/workflows/preflight — live auth preflight + seat preview before starting a workflow.
fn api_preflight_workflow(data_dir: &Path, body: &str) -> (u16, String) {
    let val = match parse_json_body(body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let project_root = val
        .get("project_root")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(current_cwd);
    if !project_root.is_dir() {
        return (
            400,
            json_error("project_root must be an existing directory"),
        );
    }
    let workflow_name = val
        .get("workflow_name")
        .or_else(|| val.get("name"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned);
    match workflows::preflight_workflow_live(&project_root, data_dir, workflow_name.as_deref()) {
        Ok(preflight) => {
            let mut payload = match serde_json::to_value(&preflight) {
                Ok(value) => value,
                Err(err) => return (500, json_error(&err.to_string())),
            };
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("ok".to_owned(), serde_json::Value::Bool(true));
            }
            (200, payload.to_string())
        }
        Err(err) => workflow_error_response(err),
    }
}

/// POST /api/workflows/retry-step — retry one failed/skipped workflow step in place.
fn api_retry_workflow_step(data_dir: &Path, body: &str) -> (u16, String) {
    let val = match parse_json_body(body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let run_id = match val
        .get("run_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(id) => id.to_owned(),
        None => return (400, json_error("run_id is required")),
    };
    let step_id = match val
        .get("step_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(id) => id.to_owned(),
        None => return (400, json_error("step_id is required")),
    };
    let project_root = val
        .get("project_root")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    match daemon_call(
        data_dir,
        ClientRequest::RetryWorkflowStep {
            run_id,
            step_id,
            project_root,
        },
        Duration::from_secs(10),
    ) {
        Ok(_) => (201, serde_json::json!({ "ok": true }).to_string()),
        Err(err) => (500, json_error(&err)),
    }
}

fn api_run_goal(data_dir: &Path, body: &str) -> (u16, String) {
    let val = match parse_json_body(body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let goal = val
        .get("goal")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_owned();
    if goal.is_empty() {
        return (400, json_error("goal is required"));
    }
    let project_root = val
        .get("project_root")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(current_cwd);
    let verify_command = val
        .get("verify_command")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned);
    let allow_no_verify = val
        .get("allow_no_verify")
        .and_then(|v| v.as_bool())
        .unwrap_or(verify_command.is_none());
    let max_iterations = val
        .get("max_iterations")
        .and_then(|v| v.as_u64())
        .map(|n| n as u32);
    let parent_run_id = val
        .get("parent_run_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned);
    let provider = val
        .get("provider")
        .and_then(|v| v.as_str())
        .and_then(parse_cli_kind);
    let model = val
        .get("model")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    match daemon_call(
        data_dir,
        ClientRequest::RunGoal {
            project_root,
            goal,
            verify_command,
            allow_no_verify,
            max_iterations,
            parent_run_id,
            provider,
            model,
        },
        Duration::from_secs(10),
    ) {
        Ok(_) => (201, serde_json::json!({ "ok": true }).to_string()),
        Err(err) => (500, json_error(&err)),
    }
}

fn api_approve(data_dir: &Path, request_id: &str, body: &str) -> (u16, String) {
    let val = match parse_json_body(body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let approved = val
        .get("approved")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    match daemon_call(
        data_dir,
        ClientRequest::Approve {
            request_id: request_id.to_owned(),
            approved,
        },
        Duration::from_secs(5),
    ) {
        Ok(_) => (
            200,
            serde_json::json!({ "ok": true, "request_id": request_id, "approved": approved })
                .to_string(),
        ),
        Err(err) => (500, json_error(&err)),
    }
}

fn respond_result(stream: &mut TcpStream, result: Result<serde_json::Value, String>) {
    match result {
        Ok(body) => respond_json(stream, 200, &body.to_string()),
        Err(err) => respond_json(stream, 400, &json_error(&err)),
    }
}

fn session_files_store(data_dir: &Path, id: &str) -> Result<(SqliteStore, RunRecord), String> {
    use dingo_core::{features, store::canonical_project_key};
    let run = resolve_run(data_dir, id)?;
    let on = features::Features::load(data_dir)
        .map_err(|e| e.to_string())?
        .enabled(
            features::FILES,
            Some(&canonical_project_key(&run.project_root)),
        );
    if !on {
        return Err("File preview is off. Turn it on in Settings, Features.".into());
    }
    Ok((crate::open_store(data_dir)?, run))
}

/// The file `path` names in the query, if the session may show it.
fn run_file(data_dir: &Path, id: &str, query: &str) -> Result<(RunRecord, PathBuf), String> {
    let (store, run) = session_files_store(data_dir, id)?;
    let named = query_param(query, "path").ok_or("missing path")?;
    // The page asks for a file of a private session by the name that the user sees.
    let view = View::of(data_dir, &run.project_root);
    let in_copy = view.file_in_copy(Path::new(&named));
    let named = in_copy.map_or(named, |path| path.to_string_lossy().into_owned());
    let path = crate::preview::open_path(&store, &run, &named)?;
    Ok((run, path))
}

/// Like [`run_file`], for a page that a browser runs.
fn run_page(data_dir: &Path, id: &str, query: &str) -> Result<(RunRecord, PathBuf), String> {
    let (run, path) = run_file(data_dir, id, query)?;
    if !crate::preview::is_page(&path) {
        return Err("Only an HTML file can run.".into());
    }
    Ok((run, path))
}

/// Opens a page in the user's own browser, with their logins and the internet. Not for a private
/// session, whose files stay closed.
fn open_page(data_dir: &Path, run: &RunRecord, path: &Path) -> Result<(), String> {
    use dingo_core::{browser::preview::PRIVATE, private_workspace::is_apart};
    let folders = crate::preview::roots(run);
    let mut all = folders.iter().map(PathBuf::as_path).chain([path]);
    if !all.all(|path| is_apart(data_dir, path)) {
        return Err(PRIVATE.into());
    }
    access::open_page(&meetings::plain_path(path.to_owned()))
        .map_err(|e| format!("Cannot open your browser: {e}"))
}

fn api_run_file(
    data_dir: &Path,
    id: &str,
    query: &str,
    edit: Option<&str>,
) -> Result<serde_json::Value, String> {
    let (run, path) = run_file(data_dir, id, query)?;
    let view = View::of(data_dir, &run.project_root);
    let folder = path.parent().unwrap_or(&path);
    // With the real names on the screen, only the masked copy may be written.
    let is_open =
        !view.is_private() || view.names_are_hidden().is_none() && is_private(data_dir, folder);
    let editable = is_open && crate::preview::may_edit(&run, &path);
    if let Some(body) = edit {
        if let Some(why) = view.names_are_hidden() {
            return Err(format!(
                "The file was not changed, because Dingo cannot read the real names. {why}"
            ));
        }
        if !editable {
            return Err(
                "This file is outside the session's folder. Ask the agent to change it.".into(),
            );
        }
        let edit: serde_json::Value = serde_json::from_str(body).map_err(|e| e.to_string())?;
        let (Some(text), Some(seen)) = (edit["text"].as_str(), edit["version"].as_str()) else {
            return Err("missing text or version".into());
        };
        let copy = crate::preview::read_seen(&path, seen)?;
        // The folder of the file decides, since an ordinary project can have a masked copy in it.
        let accepted = UserText::from(text).accept_edit(data_dir, folder, &copy, view.is_private());
        let accepted = accepted.map_err(|why| {
            let why = why.to_string();
            let why = why.trim_start_matches(private_chat::NOT_SENT);
            format!("The file was not changed.{why}")
        })?;
        let version = crate::preview::save(&path, accepted.text(), seen)?;
        let mut saved = serde_json::json!({ "ok": true, "version": version });
        if view.is_private() {
            // The count is of names that Dingo knows. It cannot count the others.
            let left = match accepted.left().unwrap_or(0) {
                0 => String::new(),
                1 => " One that it knows may still show at 1 place.".to_owned(),
                left => format!(" One that it knows may still show at {left} places."),
            };
            // The edit can have put new names into the vault.
            let view = View::of(data_dir, &run.project_root);
            saved["text"] = serde_json::json!(view.text(accepted.text()));
            saved["note"] = serde_json::json!(format!(
                "Saved for the agent. The file in your own folder stays as it was. Dingo hides only names it knows, so the agent can read a new one.{left}"
            ));
        }
        return Ok(saved);
    }
    let count = |name| {
        query_param(query, name)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0)
    };
    let mut shown = crate::preview::show(&path, count("part"), count("from"))?;
    if !editable {
        shown["editable"] = serde_json::json!(false);
    }
    shown["path"] = serde_json::json!(path);
    Ok(view.all(shown).on_screen())
}

/// What the last `days` days used, and what each skill costs: `listed` tokens in every
/// session that offers it, `loaded` tokens when an agent reads it.
fn api_skills_usage(data_dir: &Path, query: &str) -> Result<serde_json::Value, String> {
    use dingo_core::{skill_usage, skills};
    let days = query_param(query, "days")
        .and_then(|d| d.parse::<i64>().ok())
        .unwrap_or(30)
        .clamp(1, 365);
    let since = dingo_core::store::now_ms() - days * 86_400_000;
    let project = query_param(query, "project_root").filter(|p| !p.trim().is_empty());
    let usage = skill_usage::read(&crate::open_store(data_dir)?, since, project.as_deref())
        .map_err(|e| e.to_string())?;
    let root = project.map_or_else(current_cwd, PathBuf::from);
    let costs: serde_json::Map<String, serde_json::Value> = discover_skills(&root)
        .into_iter()
        .map(|skill| {
            let size = std::fs::metadata(&skill.path).map(|m| m.len()).unwrap_or(0);
            let line = skills::format_skills_catalog(std::slice::from_ref(&skill), 1);
            (
                skill.name.to_ascii_lowercase(),
                serde_json::json!({ "listed": line.chars().count() / 4, "loaded": size / 4 }),
            )
        })
        .collect();
    let mut servers: Vec<String> = discover_mcp_servers(&root)
        .into_iter()
        .filter(|(_, cfg)| !cfg.disabled)
        .map(|(name, _)| name)
        .collect();
    servers.sort();
    Ok(serde_json::json!({ "days": days, "usage": usage, "costs": costs, "servers": servers }))
}

/// Decisions of one session (`run_id`), the settled ones of a project (`project_root`), or
/// everything that waits for the user.
fn read_decisions(data_dir: &Path, query: &str) -> Result<Vec<serde_json::Value>, String> {
    let store = crate::open_store(data_dir)?;
    let mut rows = match (
        query_param(query, "run_id"),
        query_param(query, "project_root"),
    ) {
        (Some(run), _) => store.run_decisions(&resolve_run(data_dir, &run)?.id),
        (None, Some(root)) => store.settled_decisions(Path::new(&root)),
        (None, None) => store.waiting_decisions(),
    }
    .map_err(|e| e.to_string())?;
    for row in &mut rows {
        let id = row["run_id"].as_str().unwrap_or_default().to_owned();
        if let Ok(Some(run)) = store.get_run(&id) {
            row["owner"] = serde_json::json!({
                "name": run.display_name(), "project_root": run.project_root,
                "role": run.role_name, "can_try_both": run.bot_id.as_deref() == Some("alpha")
            });
            let view = View::of(data_dir, &run.project_root);
            *row = view.all(std::mem::take(row)).on_screen();
        }
    }
    Ok(rows)
}

fn api_decisions(data_dir: &Path, query: &str) -> (u16, String) {
    match read_decisions(data_dir, query) {
        Ok(rows) => (200, serde_json::json!({ "decisions": rows }).to_string()),
        Err(err) => (400, json_error(&err)),
    }
}

fn api_reply_decision(data_dir: &Path, id: i64, body: &str) -> (u16, String) {
    let reply = match serde_json::from_str(body) {
        Ok(reply) => reply,
        Err(err) => return (400, json_error(&err.to_string())),
    };
    match daemon_call(
        data_dir,
        ClientRequest::ReplyDecision { id, reply },
        Duration::from_secs(5),
    ) {
        Ok(msgs) => (
            200,
            serde_json::json!({ "ok": true, "left": left_of(&msgs) }).to_string(),
        ),
        Err(err) => (400, json_error(&err)),
    }
}

fn api_features(data_dir: &Path, query: &str, change: Option<&str>) -> (u16, String) {
    use dingo_core::features::{Change, Features};
    let project = query_param(query, "project_root")
        .filter(|s| !s.trim().is_empty())
        .map(|root| dingo_core::store::canonical_project_key(Path::new(&root)));
    let run = || -> Result<String, String> {
        let mut features = Features::load(data_dir).map_err(|e| {
            format!(
                "{} cannot be read: {e}",
                data_dir.join("features.json").display()
            )
        })?;
        if let Some(body) = change {
            let mut change: Change = serde_json::from_str(body).map_err(|e| e.to_string())?;
            change.project = project.clone();
            features.change(&change)?;
            features.save(data_dir).map_err(|e| e.to_string())?;
        }
        Ok(features.describe(project.as_deref()).to_string())
    };
    match run() {
        Ok(body) => (200, body),
        Err(err) => (400, json_error(&err)),
    }
}

fn api_settings(data_dir: &Path, body: &str) -> (u16, String) {
    let val = match parse_json_body(body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let selected = match val.get("run_id").and_then(|v| v.as_str()) {
        Some(id) => match resolve_run(data_dir, id) {
            Ok(run) => Some(run),
            Err(err) => return (404, json_error(&err)),
        },
        None => None,
    };
    let mut applied = Vec::new();

    if let Some(mode_str) = val.get("permission_mode").and_then(|v| v.as_str()) {
        let Some(mode) = parse_permission_mode(mode_str) else {
            return (400, json_error("invalid permission_mode"));
        };
        if let Err(err) = daemon_call(
            data_dir,
            ClientRequest::SetPermissionMode { mode },
            Duration::from_secs(5),
        ) {
            return (500, json_error(&err));
        }
        applied.push("permission_mode");
    }

    if let Some(choice) = val.get("provider_mode") {
        let (Some(name), Some(mode)) = (choice["provider"].as_str(), choice["mode"].as_str())
        else {
            return (400, json_error("invalid provider_mode"));
        };
        if let Err(err) = dingo_core::providers::modes::save(data_dir, name, mode) {
            return (400, json_error(&err.to_string()));
        }
        applied.push("provider_mode");
    }

    if val.get("effort").is_some() {
        let effort = match parse_effort_field(&val) {
            Ok(effort) => effort,
            Err(err) => return err,
        };
        let role = val
            .get("effort_role")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned);
        if let Err(err) = daemon_call(
            data_dir,
            match &selected {
                Some(run)
                    if role
                        .as_deref()
                        .map_or(true, |r| r.eq_ignore_ascii_case(&run.role_name)) =>
                {
                    ClientRequest::SetRunEffort {
                        run_id: run.id.clone(),
                        effort,
                    }
                }
                _ => ClientRequest::SetEffort { effort, role },
            },
            Duration::from_secs(5),
        ) {
            return (500, json_error(&err));
        }
        applied.push("effort");
    }

    if let Some(enabled) = val.get("watchdog_enabled").and_then(|v| v.as_bool()) {
        if let Err(err) = daemon_call(
            data_dir,
            ClientRequest::SetWatchdogEnabled { enabled },
            Duration::from_secs(5),
        ) {
            return (500, json_error(&err));
        }
        applied.push("watchdog_enabled");
    }

    if let Some(rm) = val.get("role_model").and_then(|v| v.as_object()) {
        let role = rm
            .get("role")
            .and_then(|v| v.as_str())
            .map(dingo_core::role_id_for_name)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "alpha".to_owned());
        let provider = rm
            .get("provider")
            .and_then(|v| v.as_str())
            .and_then(parse_cli_kind);
        if rm.get("provider").is_some_and(|v| !v.is_null()) && provider.is_none() {
            return (400, json_error("Unknown model backend"));
        }
        let model = rm
            .get("model")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let Err(err) = daemon_call(
            data_dir,
            match &selected {
                Some(run)
                    if dingo_core::role_id_for_name(&role)
                        == dingo_core::role_id_for_name(&run.role_name) =>
                {
                    let Some(provider) = provider else {
                        return (400, json_error("invalid backend"));
                    };
                    ClientRequest::SetRunModel {
                        run_id: run.id.clone(),
                        provider,
                        model,
                    }
                }
                _ => ClientRequest::SetRoleModel {
                    role,
                    provider,
                    model,
                },
            },
            Duration::from_secs(5),
        ) {
            return (500, json_error(&err));
        }
        applied.push("role_model");
    }

    (
        200,
        serde_json::json!({ "ok": true, "applied": applied }).to_string(),
    )
}

// ---------------------------------------------------------------------------
// MCP management, onboarding, and update endpoints
// ---------------------------------------------------------------------------

fn resolve_project_root(raw: Option<&str>) -> PathBuf {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(current_cwd)
}

fn mcp_error_status(err: &McpError) -> u16 {
    match err {
        McpError::Protocol(_) => 400,
        McpError::ServerNotFound(_) => 404,
        _ => 500,
    }
}

fn api_mcp_list(data_dir: &Path, query: &str) -> String {
    let project_root = resolve_project_root(query_param(query, "project_root").as_deref());
    let mut merged: BTreeMap<String, (McpServerConfig, &'static str)> = BTreeMap::new();
    for (name, cfg) in discover_mcp_servers(&project_root) {
        let source = if cfg.from_repo { "project" } else { "global" };
        merged.insert(name, (cfg, source));
    }
    if let Ok(project_servers) = list_project_servers(&project_root) {
        for (name, cfg) in project_servers {
            merged.insert(name, (cfg, "project"));
        }
    }

    let servers: Vec<serde_json::Value> = merged
        .into_iter()
        .map(|(name, (cfg, source))| {
            let transport = cfg
                .resolved_transport()
                .map(|kind| kind.as_str())
                .unwrap_or("stdio");
            let disabled = cfg.disabled;
            let trusted = if source == "project" {
                is_repo_server_trusted(data_dir, &project_root, &name, &cfg)
            } else {
                true
            };
            serde_json::json!({
                "name": name,
                "transport": transport,
                "command": cfg.command,
                "args": cfg.args,
                "url": cfg.url,
                "enabled": !disabled,
                "disabled": disabled,
                "source": source,
                "trusted": trusted,
            })
        })
        .collect();

    serde_json::json!({
        "project_root": project_root.display().to_string(),
        "config_path": project_root.join(".mcp.json").display().to_string(),
        "servers": servers,
    })
    .to_string()
}

fn api_mcp_action(data_dir: &Path, body: &str) -> (u16, String) {
    let _ = data_dir;
    let val = match parse_json_body(body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let action = val
        .get("action")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    match action {
        "add" => {
            let raw_name = val.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let display_name = raw_name.trim().to_owned();
            let transport = val
                .get("transport")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_ascii_lowercase())
                .unwrap_or_else(|| "stdio".to_owned());
            let mut cfg = McpServerConfig::default();
            match transport.as_str() {
                "stdio" => {
                    let command = val
                        .get("command")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .unwrap_or("");
                    if command.is_empty() {
                        return (400, json_error("command is required for stdio transport"));
                    }
                    let args = match val.get("args") {
                        None | Some(serde_json::Value::Null) => Vec::new(),
                        Some(serde_json::Value::Array(items)) => {
                            let mut out = Vec::with_capacity(items.len());
                            for item in items {
                                let Some(arg) = item.as_str() else {
                                    return (400, json_error("args must be an array of strings"));
                                };
                                out.push(arg.to_owned());
                            }
                            out
                        }
                        Some(_) => {
                            return (400, json_error("args must be an array of strings"));
                        }
                    };
                    cfg.command = command.to_owned();
                    cfg.args = args;
                    cfg.transport = Some("stdio".to_owned());
                }
                "http" | "sse" => {
                    let url = val
                        .get("url")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .unwrap_or("");
                    if url.is_empty() {
                        return (400, json_error("url is required for http/sse transport"));
                    }
                    let lower = url.to_ascii_lowercase();
                    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
                        return (400, json_error("url must start with http:// or https://"));
                    }
                    cfg.transport = Some(transport.clone());
                    cfg.url = Some(url.to_owned());
                }
                other => {
                    return (
                        400,
                        json_error(&format!("unsupported MCP transport '{other}'")),
                    );
                }
            }
            match write_global_server(raw_name, &cfg) {
                Ok(()) => (
                    200,
                    serde_json::json!({ "ok": true, "name": display_name }).to_string(),
                ),
                Err(err) => (mcp_error_status(&err), json_error(&err.to_string())),
            }
        }
        "toggle" => {
            let raw_name = val.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let Some(enabled) = val.get("enabled").and_then(|v| v.as_bool()) else {
                return (400, json_error("enabled must be a boolean"));
            };
            match set_global_server_enabled(raw_name, enabled) {
                Ok(()) => (
                    200,
                    serde_json::json!({
                        "ok": true,
                        "name": raw_name.trim(),
                        "enabled": enabled,
                    })
                    .to_string(),
                ),
                Err(err) => (mcp_error_status(&err), json_error(&err.to_string())),
            }
        }
        "remove" => {
            let raw_name = val.get("name").and_then(|v| v.as_str()).unwrap_or("");
            match remove_global_server(raw_name) {
                Ok(()) => (
                    200,
                    serde_json::json!({ "ok": true, "name": raw_name.trim() }).to_string(),
                ),
                Err(err) => (mcp_error_status(&err), json_error(&err.to_string())),
            }
        }
        "" => (400, json_error("action is required")),
        other => (400, json_error(&format!("unknown MCP action '{other}'"))),
    }
}

fn api_mcp_test(data_dir: &Path, body: &str) -> String {
    let val = match serde_json::from_str::<serde_json::Value>(body) {
        Ok(v) => v,
        Err(err) => {
            return serde_json::json!({
                "ok": false,
                "error": format!("invalid JSON: {err}"),
            })
            .to_string();
        }
    };
    let project_root = resolve_project_root(val.get("project_root").and_then(|v| v.as_str()));
    let name = val.get("name").and_then(|v| v.as_str()).unwrap_or("");
    match test_project_server(&project_root, name, data_dir) {
        Ok(tools) => {
            let tools: Vec<serde_json::Value> = tools
                .into_iter()
                .map(|tool| {
                    serde_json::json!({
                        "name": tool.name,
                        "description": tool.description.unwrap_or_default(),
                    })
                })
                .collect();
            serde_json::json!({ "ok": true, "tools": tools }).to_string()
        }
        Err(err) => serde_json::json!({
            "ok": false,
            "error": err.to_string(),
        })
        .to_string(),
    }
}

#[derive(Debug, Clone)]
struct OnboardingState {
    complete: bool,
    mode: String,
}

impl Default for OnboardingState {
    fn default() -> Self {
        Self {
            complete: false,
            mode: default_onboarding_mode(),
        }
    }
}

fn default_onboarding_mode() -> String {
    "basic".to_owned()
}

fn onboarding_path(data_dir: &Path) -> PathBuf {
    data_dir.join("onboarding.json")
}

fn normalize_onboarding_mode(mode: &str) -> Option<String> {
    match mode.trim().to_ascii_lowercase().as_str() {
        "basic" => Some("basic".to_owned()),
        "advanced" => Some("advanced".to_owned()),
        _ => None,
    }
}

fn load_onboarding(data_dir: &Path) -> OnboardingState {
    let Ok(raw) = std::fs::read_to_string(onboarding_path(data_dir)) else {
        return OnboardingState::default();
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return OnboardingState::default();
    };
    let complete = val
        .get("complete")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let mode = val
        .get("mode")
        .and_then(|v| v.as_str())
        .and_then(normalize_onboarding_mode)
        .unwrap_or_else(|| "basic".to_owned());
    OnboardingState { complete, mode }
}

fn write_text_atomic(path: &Path, contents: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = WEB_REQ_COUNTER.fetch_add(1, Ordering::Relaxed);
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("tmp");
    let tmp = path.with_file_name(format!(
        ".{file_name}.tmp.{}.{nanos}.{seq}",
        std::process::id()
    ));
    std::fs::write(&tmp, format!("{contents}\n"))?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn api_get_onboarding(data_dir: &Path) -> String {
    let state = load_onboarding(data_dir);
    serde_json::json!({
        "complete": state.complete,
        "mode": state.mode,
    })
    .to_string()
}

fn api_post_onboarding(data_dir: &Path, body: &str) -> (u16, String) {
    let val = match parse_json_body(body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let mut state = load_onboarding(data_dir);
    if let Some(complete_val) = val.get("complete") {
        let Some(complete) = complete_val.as_bool() else {
            return (400, json_error("complete must be a boolean"));
        };
        state.complete = complete;
    }
    if let Some(mode_val) = val.get("mode") {
        let Some(raw_mode) = mode_val.as_str() else {
            return (400, json_error("mode must be 'basic' or 'advanced'"));
        };
        let Some(mode) = normalize_onboarding_mode(raw_mode) else {
            return (400, json_error("mode must be 'basic' or 'advanced'"));
        };
        state.mode = mode;
    }
    let serialized = serde_json::json!({
        "complete": state.complete,
        "mode": state.mode,
    });
    if let Err(err) = write_text_atomic(&onboarding_path(data_dir), &serialized.to_string()) {
        return (
            500,
            json_error(&format!("cannot persist onboarding state: {err}")),
        );
    }
    (
        200,
        serde_json::json!({
            "ok": true,
            "complete": state.complete,
            "mode": state.mode,
        })
        .to_string(),
    )
}

fn api_update(data_dir: &Path, query: &str) -> String {
    let force = query_param(query, "force")
        .map(|v| v.trim().to_ascii_lowercase())
        .is_some_and(|v| matches!(v.as_str(), "1" | "true" | "yes"));
    let check = dingo_core::version::check_for_update(data_dir, force);
    serde_json::to_string(&check).unwrap_or_else(|e| json_error(&e.to_string()))
}

fn api_list_keys() -> String {
    let keys: Vec<serde_json::Value> = dingo_core::providers::with_key()
        .map(|(provider, env_var)| (provider.id.name(), env_var))
        .map(|(name, env_var)| {
            let in_env = std::env::var(env_var)
                .ok()
                .is_some_and(|v| !v.trim().is_empty());
            let in_keychain = dingo_core::credentials::read_provider_api_key(name).is_some();
            let status = match (in_env, in_keychain) {
                (true, true) => "env + keychain",
                (true, false) => "env",
                (false, true) => "keychain",
                (false, false) => "not set",
            };
            serde_json::json!({
                "provider": name,
                "env_var": env_var,
                "status": status,
                "configured": in_env || in_keychain,
            })
        })
        .collect();
    serde_json::json!({ "keys": keys }).to_string()
}

fn api_set_key(body: &str) -> (u16, String) {
    let val = match parse_json_body(body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let raw_provider = val
        .get("provider")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let provider = match key_provider(&raw_provider) {
        Ok(provider) => provider.id.name(),
        Err(message) => return (400, json_error(&message)),
    };
    let clear = val.get("clear").and_then(|v| v.as_bool()).unwrap_or(false);
    if clear {
        return match dingo_core::credentials::delete_provider_api_key(provider) {
            Ok(()) => {
                invalidate_provider_cache();
                (
                    200,
                    serde_json::json!({ "ok": true, "provider": provider, "action": "cleared" })
                        .to_string(),
                )
            }
            Err(err) => (500, json_error(&err.to_string())),
        };
    }
    let Some(api_key) = val
        .get("api_key")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return (400, json_error("api_key is required"));
    };
    match dingo_core::credentials::write_provider_api_key(provider, api_key) {
        Ok(()) => {
            invalidate_provider_cache();
            (
                200,
                serde_json::json!({ "ok": true, "provider": provider, "action": "saved" })
                    .to_string(),
            )
        }
        Err(err) => (500, json_error(&err.to_string())),
    }
}

fn skills_payload(data_dir: &Path, project_root: &Path) -> serde_json::Value {
    let skills = discover_skills(project_root);
    let groups = resolve_skill_groups(&skills, project_root);
    let prefs = load_project_skill_preferences(Some(data_dir), project_root);
    let pinned_rank: std::collections::HashMap<String, usize> = prefs
        .pinned
        .iter()
        .enumerate()
        .map(|(idx, name)| (name.to_ascii_lowercase(), idx + 1))
        .collect();
    let disabled_set: std::collections::HashSet<String> = prefs
        .disabled
        .iter()
        .map(|name| name.to_ascii_lowercase())
        .collect();
    let prompt_preview =
        format_prioritized_skills_prompt(&skills, &prefs, project_root, project_root);

    let items: Vec<serde_json::Value> = skills
        .iter()
        .map(|s| {
            let key = s.name.to_ascii_lowercase();
            let priority = pinned_rank.get(&key).copied();
            serde_json::json!({
                "name": s.name,
                "description": s.description,
                "path": s.path.display().to_string(),
                "scope": skill_scope(&s.path, project_root),
                "group": groups.get(&key).cloned(),
                "pinned": priority.is_some(),
                "priority": priority,
                "disabled": disabled_set.contains(&key),
            })
        })
        .collect();

    serde_json::json!({
        "project_root": project_root.display().to_string(),
        "pinned": prefs.pinned,
        "disabled": prefs.disabled,
        "prompt_preview": prompt_preview,
        "skills": items,
    })
}

fn json_string_array(val: &serde_json::Value, key: &str) -> Vec<String> {
    val.get(key)
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn api_list_skills(data_dir: &Path, query: &str) -> String {
    let project_root = query_param(query, "project_root")
        .filter(|p| !p.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(current_cwd);
    skills_payload(data_dir, &project_root).to_string()
}

fn api_save_skills(data_dir: &Path, body: &str) -> (u16, String) {
    let val = match parse_json_body(body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let project_root = val
        .get("project_root")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(current_cwd);
    let pinned = json_string_array(&val, "pinned");
    let disabled = json_string_array(&val, "disabled");
    let prefs = SkillPreferences { pinned, disabled }.normalized();
    if let Err(err) = save_project_skill_preferences(data_dir, &project_root, &prefs) {
        return (500, json_error(&err.to_string()));
    }
    (200, skills_payload(data_dir, &project_root).to_string())
}

fn resolve_deletable_skill_dir(
    project_root: &Path,
    skill_path: &Path,
) -> Result<PathBuf, (u16, String)> {
    let refuse = || {
        (
            403,
            json_error(
                "only project skills under .dingo/skills, .agents/skills, or .claude/skills can be deleted",
            ),
        )
    };
    if skill_path.file_name().and_then(|n| n.to_str()) != Some("SKILL.md") {
        return Err(refuse());
    }
    let Some(skill_dir) = skill_path.parent() else {
        return Err(refuse());
    };
    let Some(root_dir) = skill_dir.parent() else {
        return Err(refuse());
    };
    let Ok(canonical_project) = std::fs::canonicalize(project_root) else {
        return Err(refuse());
    };
    let Ok(canonical_root) = std::fs::canonicalize(root_dir) else {
        return Err(refuse());
    };
    let allowed_root = [".dingo", ".agents", ".claude"]
        .iter()
        .any(|dir| canonical_project.join(dir).join("skills") == canonical_root);
    if !allowed_root {
        return Err(refuse());
    }
    let Ok(skill_dir_meta) = std::fs::symlink_metadata(skill_dir) else {
        return Err(refuse());
    };
    if skill_dir_meta.file_type().is_symlink() || !skill_dir_meta.is_dir() {
        return Err(refuse());
    }
    let Ok(canonical_skill_dir) = std::fs::canonicalize(skill_dir) else {
        return Err(refuse());
    };
    if canonical_skill_dir.parent() != Some(canonical_root.as_path())
        || !canonical_skill_dir.starts_with(&canonical_project)
    {
        return Err(refuse());
    }
    let Ok(skill_file_meta) = std::fs::symlink_metadata(skill_path) else {
        return Err(refuse());
    };
    if skill_file_meta.file_type().is_symlink() || !skill_file_meta.is_file() {
        return Err(refuse());
    }
    let Ok(canonical_skill_file) = std::fs::canonicalize(skill_path) else {
        return Err(refuse());
    };
    if canonical_skill_file != canonical_skill_dir.join("SKILL.md")
        || !canonical_skill_file.is_file()
    {
        return Err(refuse());
    }
    Ok(canonical_skill_dir)
}

fn api_delete_skill(data_dir: &Path, body: &str) -> (u16, String) {
    let (val, project_root) = match skill_candidate_request_project(body) {
        Ok(parsed) => parsed,
        Err(err) => return err,
    };
    let Some(name) = val
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|name| !name.is_empty())
    else {
        return (400, json_error("name is required"));
    };
    let Some(skill) = discover_skills(&project_root)
        .into_iter()
        .find(|skill| skill.name.eq_ignore_ascii_case(name))
    else {
        return (404, json_error(&format!("skill `{name}` not found")));
    };
    let skill_dir = match resolve_deletable_skill_dir(&project_root, &skill.path) {
        Ok(dir) => dir,
        Err(err) => return err,
    };
    if let Err(err) = std::fs::remove_dir_all(&skill_dir) {
        return (
            500,
            json_error(&format!(
                "failed to delete skill directory {}: {err}",
                skill_dir.display()
            )),
        );
    }
    let prefs = load_project_skill_preferences(Some(data_dir), &project_root);
    let pinned: Vec<String> = prefs
        .pinned
        .iter()
        .filter(|n| !n.eq_ignore_ascii_case(&skill.name))
        .cloned()
        .collect();
    let disabled: Vec<String> = prefs
        .disabled
        .iter()
        .filter(|n| !n.eq_ignore_ascii_case(&skill.name))
        .cloned()
        .collect();
    if pinned.len() != prefs.pinned.len() || disabled.len() != prefs.disabled.len() {
        let next = SkillPreferences { pinned, disabled }.normalized();
        if let Err(err) = save_project_skill_preferences(data_dir, &project_root, &next) {
            return (500, json_error(&err.to_string()));
        }
    }
    let mut payload = skills_payload(data_dir, &project_root);
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("ok".to_owned(), serde_json::Value::Bool(true));
        obj.insert("deleted".to_owned(), serde_json::Value::String(skill.name));
        obj.insert(
            "path".to_owned(),
            serde_json::Value::String(skill_dir.display().to_string()),
        );
        obj.insert(
            "project_root".to_owned(),
            serde_json::Value::String(project_root.display().to_string()),
        );
    }
    (200, payload.to_string())
}

fn skill_candidate_slug_is_safe(slug: &str) -> bool {
    !slug.is_empty()
        && slug.len() <= 64
        && slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

fn render_skill_candidate_draft(candidate: &SkillCandidate) -> String {
    let slug = candidate.slug.trim();
    let description = candidate
        .one_line_description
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let description = if description.is_empty() {
        "Reusable skill learned from earlier sessions.".to_owned()
    } else {
        description
    };
    let quoted_description =
        serde_json::to_string(&description).unwrap_or_else(|_| "\"\"".to_owned());
    let title = {
        let raw = candidate.title.trim();
        if raw.is_empty() {
            slug
        } else {
            raw
        }
    };

    let mut out = String::new();
    out.push_str("---\n");
    out.push_str(&format!("name: {slug}\n"));
    out.push_str(&format!("description: {quoted_description}\n"));
    out.push_str("---\n\n");

    let detail = candidate
        .detail
        .as_deref()
        .map(dingo_core::config::strip_markdown_frontmatter)
        .map(str::trim)
        .filter(|body| !body.is_empty());
    if let Some(body) = detail {
        out.push_str(body);
        if !out.ends_with('\n') {
            out.push('\n');
        }
        return out;
    }

    out.push_str(&format!("# {title}\n\n"));
    out.push_str(&format!("{description}\n\n"));
    out.push_str("## When to use\n\n");
    out.push_str(&format!(
        "Load this skill when a task matches \"{description}\" or repeats the workflow from the source sessions below.\n\n"
    ));
    out.push_str("## Workflow\n\n");
    out.push_str("1. Review the cited source sessions for the repeatable steps.\n");
    out.push_str("2. Apply the same checks, commands, and gotchas to the current task.\n");
    out.push_str("3. Verify the result before finishing.\n\n");
    out.push_str("## Source sessions\n\n");
    if candidate.source_run_ids.is_empty() {
        out.push_str("- No source sessions recorded.\n");
    } else {
        for run_id in &candidate.source_run_ids {
            let run_id = run_id.trim();
            if !run_id.is_empty() {
                out.push_str(&format!("- run `{run_id}`\n"));
            }
        }
    }
    out
}

fn skill_candidate_json(candidate: &SkillCandidate) -> serde_json::Value {
    let draft = render_skill_candidate_draft(candidate);
    serde_json::json!({
        "id": candidate.id,
        "slug": candidate.slug,
        "title": candidate.title,
        "one_line_description": candidate.one_line_description,
        "confidence": candidate.confidence,
        "source_run_ids": candidate.source_run_ids,
        "created_at_ms": candidate.created_at_ms,
        "status": candidate.status.as_str(),
        "preview": draft.clone(),
        "draft_markdown": draft,
    })
}

fn api_skill_candidates(data_dir: &Path, query: &str) -> String {
    let project_root = resolve_project_root(query_param(query, "project_root").as_deref());
    let candidates = load_skill_candidates(data_dir, &project_root);
    let items: Vec<serde_json::Value> = candidates.iter().map(skill_candidate_json).collect();
    serde_json::json!({
        "project_root": project_root.display().to_string(),
        "candidates": items,
    })
    .to_string()
}

fn skill_candidate_request_project(
    body: &str,
) -> Result<(serde_json::Value, PathBuf), (u16, String)> {
    let val = parse_json_body(body)?;
    let project_root = val
        .get("project_root")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| (400, json_error("project_root is required")))?;
    if !project_root.is_dir() {
        return Err((
            400,
            json_error("project_root must be an existing directory"),
        ));
    }
    Ok((val, project_root))
}

fn write_skill_candidate_atomic(skill_dir: &Path, contents: &str) -> Result<PathBuf, String> {
    std::fs::create_dir_all(skill_dir)
        .map_err(|e| format!("cannot create skill directory {}: {e}", skill_dir.display()))?;
    let target = skill_dir.join("SKILL.md");
    let temp = skill_dir.join(format!(
        ".SKILL.md.{}-{}.tmp",
        std::process::id(),
        next_web_req_id()
    ));
    let result = (|| -> Result<(), String> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        let mut file = opts
            .open(&temp)
            .map_err(|e| format!("cannot create {}: {e}", temp.display()))?;
        file.write_all(contents.as_bytes())
            .map_err(|e| format!("cannot write {}: {e}", temp.display()))?;
        file.sync_all()
            .map_err(|e| format!("cannot sync {}: {e}", temp.display()))?;
        drop(file);
        std::fs::rename(&temp, &target)
            .map_err(|e| format!("cannot replace {}: {e}", target.display()))?;
        Ok(())
    })();
    if let Err(err) = result {
        let _ = std::fs::remove_file(&temp);
        return Err(err);
    }
    Ok(target)
}

fn api_skill_candidate_approve(data_dir: &Path, body: &str) -> (u16, String) {
    let (val, project_root) = match skill_candidate_request_project(body) {
        Ok(parsed) => parsed,
        Err(err) => return err,
    };
    let Some(id) = val
        .get("id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|id| !id.is_empty())
    else {
        return (400, json_error("id is required"));
    };
    let mut candidates = load_skill_candidates(data_dir, &project_root);
    let Some(pos) = candidates.iter().position(|c| c.id == id) else {
        return (404, json_error("skill candidate not found"));
    };
    let candidate = candidates[pos].clone();
    if !skill_candidate_slug_is_safe(&candidate.slug) {
        return (
            400,
            json_error(&format!(
                "unsafe skill slug `{}`: use only [a-z0-9_-] without path separators",
                candidate.slug
            )),
        );
    }
    let skill_dir = project_root
        .join(".dingo")
        .join("skills")
        .join(&candidate.slug);
    let target = skill_dir.join("SKILL.md");
    if target.exists() {
        return (
            409,
            json_error(&format!(
                "skill `{}` is already installed at {}",
                candidate.slug,
                target.display()
            )),
        );
    }
    let draft = render_skill_candidate_draft(&candidate);
    let target = match write_skill_candidate_atomic(&skill_dir, &draft) {
        Ok(path) => path,
        Err(err) => return (500, json_error(&err)),
    };
    candidates.remove(pos);
    if let Err(err) = save_skill_candidates(data_dir, &project_root, &candidates) {
        return (500, json_error(&err));
    }
    let remaining: Vec<serde_json::Value> = candidates.iter().map(skill_candidate_json).collect();
    (
        200,
        serde_json::json!({
            "ok": true,
            "id": candidate.id,
            "slug": candidate.slug,
            "path": target.display().to_string(),
            "project_root": project_root.display().to_string(),
            "candidates": remaining,
        })
        .to_string(),
    )
}

fn api_skill_candidate_reject(data_dir: &Path, body: &str) -> (u16, String) {
    let (val, project_root) = match skill_candidate_request_project(body) {
        Ok(parsed) => parsed,
        Err(err) => return err,
    };
    let Some(id) = val
        .get("id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|id| !id.is_empty())
    else {
        return (400, json_error("id is required"));
    };
    let mut candidates = load_skill_candidates(data_dir, &project_root);
    let Some(pos) = candidates.iter().position(|c| c.id == id) else {
        return (404, json_error("skill candidate not found"));
    };
    let removed = candidates.remove(pos);
    if let Err(err) = save_skill_candidates(data_dir, &project_root, &candidates) {
        return (500, json_error(&err));
    }
    let remaining: Vec<serde_json::Value> = candidates.iter().map(skill_candidate_json).collect();
    (
        200,
        serde_json::json!({
            "ok": true,
            "id": removed.id,
            "removed": removed.slug,
            "project_root": project_root.display().to_string(),
            "candidates": remaining,
        })
        .to_string(),
    )
}

fn api_skill_explore(data_dir: &Path, body: &str) -> (u16, String) {
    let (_val, project_root) = match skill_candidate_request_project(body) {
        Ok(parsed) => parsed,
        Err(err) => return err,
    };
    let data_dir = data_dir.to_path_buf();
    let root_for_thread = project_root.clone();
    let _ = thread::Builder::new()
        .name("dingo-skill-explore".to_owned())
        .spawn(move || {
            let now = now_ms();
            let Ok(store) = dingo_core::store::SqliteStore::open(&data_dir.join("state.db")) else {
                return;
            };
            let limit = ProjectConfig::load_from_dir(&root_for_thread)
                .ok()
                .flatten()
                .map(|cfg| cfg.skills.idle_explore_limit)
                .unwrap_or(10);
            let _ = run_manual_explore_with_options(
                &store,
                &data_dir,
                &root_for_thread,
                None,
                now,
                false,
                Some(0),
                Some(limit),
            );
        });
    (
        200,
        serde_json::json!({
            "ok": true,
            "started": true,
            "status": "started",
            "project_root": project_root.display().to_string(),
        })
        .to_string(),
    )
}

fn api_recommend_skills(data_dir: &Path, query: &str, body: &str) -> (u16, String) {
    let val = if body.trim().is_empty() {
        serde_json::json!({})
    } else {
        match parse_json_body(body) {
            Ok(v) => v,
            Err(e) => return e,
        }
    };
    let project_root = val
        .get("project_root")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            query_param(query, "project_root")
                .filter(|p| !p.trim().is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(current_cwd);
    let task = val
        .get("task")
        .and_then(|v| v.as_str())
        .map(str::to_owned)
        .or_else(|| query_param(query, "task"))
        .unwrap_or_default();
    let limit = val
        .get("limit")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize)
        .or_else(|| query_param(query, "limit").and_then(|s| s.parse::<usize>().ok()))
        .unwrap_or(5)
        .min(20);
    let skills = discover_skills(&project_root);
    let prefs = load_project_skill_preferences(Some(data_dir), &project_root);
    let recommendations = recommend_skills(&task, &skills, &prefs, &project_root, limit);
    (
        200,
        serde_json::json!({
            "project_root": project_root,
            "task": task,
            "recommendations": recommendations,
        })
        .to_string(),
    )
}

fn now_unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn maintenance_payload(data_dir: &Path, project_root: &Path) -> Result<serde_json::Value, String> {
    let cfg = load_maintenance_config(project_root)?;
    let history = load_maintenance_history(data_dir, project_root);
    let items = compute_maintenance_status(&cfg.checks, &history, now_unix_secs());
    let cfg_path = maintenance_config_path(project_root);
    let home = crate::home_dir().and_then(|h| h.canonicalize().ok());
    let is_home = home.is_some() && home == project_root.canonicalize().ok();
    Ok(serde_json::json!({
        "project_root": project_root,
        "is_home": is_home,
        "config_path": cfg_path,
        "has_config": cfg_path.is_file(),
        "items": items,
        "history": history.into_iter().rev().take(20).collect::<Vec<_>>(),
    }))
}

fn api_get_maintenance(data_dir: &Path, query: &str) -> String {
    let project_root = query_param(query, "project_root")
        .filter(|p| !p.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(current_cwd);
    match maintenance_payload(data_dir, &project_root) {
        Ok(payload) => payload.to_string(),
        Err(err) => json_error(&err),
    }
}

fn api_run_maintenance(data_dir: &Path, body: &str) -> (u16, String) {
    let val = match parse_json_body(body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let project_root = val
        .get("project_root")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(current_cwd);
    let cfg = match load_approved_maintenance_config(&project_root, data_dir) {
        Ok(c) => c,
        Err(err) => return (500, json_error(&err)),
    };
    let check_id = val
        .get("check_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let category = match val
        .get("category")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "all")
    {
        Some(raw) => match MaintenanceCategory::parse(raw) {
            Ok(cat) => Some(cat),
            Err(err) => return (400, json_error(&err)),
        },
        None => None,
    };
    let timeout_secs = val
        .get("timeout_secs")
        .and_then(|v| v.as_u64())
        .unwrap_or(120)
        .clamp(1, 600);

    let targets: Vec<_> = cfg
        .checks
        .iter()
        .filter(|c| {
            if let Some(id) = check_id {
                c.id == id
            } else if let Some(cat) = category {
                c.enabled && c.category == cat
            } else {
                c.enabled
            }
        })
        .cloned()
        .collect();
    if targets.is_empty() {
        return (404, json_error("no matching maintenance checks found"));
    }

    let mut results = Vec::with_capacity(targets.len());
    for check in &targets {
        let res = run_maintenance_check(&project_root, check, timeout_secs);
        if let Err(err) = record_maintenance_result(data_dir, &project_root, res.clone(), 100) {
            return (500, json_error(&err));
        }
        results.push(res);
    }
    match maintenance_payload(data_dir, &project_root) {
        Ok(mut payload) => {
            if let Some(map) = payload.as_object_mut() {
                map.insert("ok".to_owned(), serde_json::Value::Bool(true));
                map.insert(
                    "results".to_owned(),
                    serde_json::to_value(&results).unwrap_or_default(),
                );
            }
            (200, payload.to_string())
        }
        Err(err) => (500, json_error(&err)),
    }
}

fn api_save_maintenance_config(data_dir: &Path, body: &str) -> (u16, String) {
    let val = match parse_json_body(body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let project_root = val
        .get("project_root")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(current_cwd);
    let checks_val = match val.get("checks") {
        Some(v) => v.clone(),
        None => return (400, json_error("checks array is required")),
    };
    let checks = match serde_json::from_value(checks_val) {
        Ok(c) => c,
        Err(err) => return (400, json_error(&format!("invalid checks payload: {err}"))),
    };
    let cfg = MaintenanceConfig { checks };
    if let Err(err) = save_maintenance_config(&project_root, &cfg) {
        return (400, json_error(&err));
    }
    match maintenance_payload(data_dir, &project_root) {
        Ok(mut payload) => {
            if let Some(map) = payload.as_object_mut() {
                map.insert("ok".to_owned(), serde_json::Value::Bool(true));
            }
            (200, payload.to_string())
        }
        Err(err) => (500, json_error(&err)),
    }
}

fn api_add_memory(data_dir: &Path, body: &str) -> (u16, String) {
    let val = match parse_json_body(body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let title = val
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_owned();
    let mem_body = val
        .get("body")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_owned();
    if title.is_empty() || mem_body.is_empty() {
        return (400, json_error("title and body are required"));
    }
    let project_root = val
        .get("project_root")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(current_cwd);
    let kind = val
        .get("kind")
        .and_then(|v| v.as_str())
        .and_then(|s| MemoryKind::from_str(s).ok())
        .unwrap_or(MemoryKind::Decision);
    let run_id = val
        .get("run_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty());
    let pinned = val.get("pinned").and_then(|v| v.as_bool()).unwrap_or(false);
    let tags = json_string_array(&val, "tags");
    let files = json_string_array(&val, "files");

    let store = match crate::open_store(data_dir) {
        Ok(s) => s,
        Err(err) => return (500, json_error(&err)),
    };
    use dingo_core::store::scoped::{Note, Scope};
    let scope = match val.get("scope") {
        None => Scope::Project,
        Some(raw) => match serde_json::from_value(raw.clone()) {
            Ok(v) => v,
            Err(_) => return (400, json_error("invalid scope")),
        },
    };
    let bot = val.get("bot_id").and_then(|v| v.as_str());
    let budget = dingo_core::config::ProjectConfig::load_from_dir(&project_root)
        .ok()
        .flatten()
        .unwrap_or_default()
        .memory
        .curated_budget_chars;
    match store.write_note(
        &project_root,
        bot,
        run_id,
        scope,
        Note {
            kind,
            title: &title,
            body: &mem_body,
            tags: &tags,
            files: &files,
            pinned,
        },
        budget,
        None,
    ) {
        Ok(entry) => (
            201,
            serde_json::json!({ "ok": true, "memory": enrich_memory_json(&store, &entry) })
                .to_string(),
        ),
        Err(err) => (500, json_error(&err.to_string())),
    }
}

/// Saves raw image bytes for an existing run (`/api/runs/<id>/attachments`).
fn api_run_attachment(data_dir: &Path, run_id: &str, bytes: &[u8]) -> (u16, String) {
    let run = match resolve_run(data_dir, run_id) {
        Ok(run) => run,
        Err(err) => return (404, json_error(&err)),
    };
    if is_private(data_dir, &run.project_root) {
        return (409, json_error(private_chat::ATTACHMENTS_REFUSED));
    }
    save_attachment(data_dir, &run.id, bytes)
}

/// Whether a request for a new-session draft says that the draft is for a private session, with
/// `private_session=<id>` or `private=1`.
fn is_for_private_draft(query: &str) -> bool {
    query_param(query, "private_session").is_some()
        || query_param(query, "private").is_some_and(|one| {
            matches!(
                one.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes"
            )
        })
}

/// Saves raw image bytes for the new-session draft (`/api/attachments`).
fn api_draft_attachment(data_dir: &Path, query: &str, bytes: &[u8]) -> (u16, String) {
    if is_for_private_draft(query) {
        return (409, json_error(private_chat::ATTACHMENTS_REFUSED));
    }
    save_attachment(data_dir, "draft", bytes)
}

fn save_attachment(data_dir: &Path, run_id: &str, bytes: &[u8]) -> (u16, String) {
    match save_image_bytes(data_dir, run_id, bytes) {
        Ok(saved) => (
            200,
            serde_json::json!({
                "path": saved.path.display().to_string(),
                "reference": saved.reference,
            })
            .to_string(),
        ),
        Err(PasteImageError::Empty) => (400, json_error("empty image body")),
        Err(PasteImageError::TooLarge { bytes }) => (
            413,
            json_error(&format!(
                "image is {bytes} bytes; limit is {MAX_IMAGE_BYTES}"
            )),
        ),
        Err(err @ PasteImageError::Unsupported(_)) => (400, json_error(&err.to_string())),
        Err(err @ PasteImageError::Save(_)) => (500, json_error(&err.to_string())),
    }
}

const COST_TOP_RUNS_LIMIT: usize = 15;
const RETROSPECTIVE_EVENT_LIMIT: usize = 500;
const MAX_DIFF_REVIEW_RUN_ID_LEN: usize = 128;

fn json_serialize_result<E: std::fmt::Display>(res: Result<String, E>) -> (u16, String) {
    match res {
        Ok(json) => (200, json),
        Err(err) => (500, json_error(&err.to_string())),
    }
}

fn load_runs_filtered(data_dir: &Path, query: &str) -> Result<Vec<RunRecord>, String> {
    let store = crate::open_store(data_dir)?;
    let mut runs = store
        .list_runs(RUN_LIMIT_DEFAULT)
        .map_err(|err| err.to_string())?;
    if let Some(project_root) = query_param(query, "project_root")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
    {
        let target = Path::new(&project_root);
        runs.retain(|run| run.project_root == target);
    }
    Ok(runs)
}

fn api_costs(data_dir: &Path, query: &str) -> (u16, String) {
    match load_runs_filtered(data_dir, query) {
        Ok(runs) => {
            let report = build_cost_dashboard(&runs, COST_TOP_RUNS_LIMIT);
            json_serialize_result(serde_json::to_string(&report))
        }
        Err(err) => (500, json_error(&err)),
    }
}

fn api_performance(data_dir: &Path, query: &str) -> (u16, String) {
    match load_runs_filtered(data_dir, query) {
        Ok(runs) => {
            let report = build_perf_report(&runs);
            json_serialize_result(serde_json::to_string(&report))
        }
        Err(err) => (500, json_error(&err)),
    }
}

fn resolve_run_checked(data_dir: &Path, run_id: &str) -> Result<RunRecord, (u16, String)> {
    let store = crate::open_store(data_dir).map_err(|err| (500, json_error(&err)))?;
    store
        .find_run_by_prefix(run_id)
        .map_err(|err| (500, json_error(&err.to_string())))?
        .ok_or_else(|| (404, json_error(&format!("run '{run_id}' not found"))))
}

fn is_valid_diff_review_run_id(run_id: &str) -> bool {
    !run_id.is_empty()
        && run_id.len() <= MAX_DIFF_REVIEW_RUN_ID_LEN
        && run_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn map_diff_review_io_err(err: std::io::Error) -> (u16, String) {
    let status = if err.kind() == std::io::ErrorKind::InvalidInput {
        400
    } else {
        500
    };
    (status, json_error(&err.to_string()))
}

type LoadedReview = (Vec<DiffFile>, DiffReviewState, Option<DiffBase>);

fn load_parsed_diff_and_review(
    data_dir: &Path,
    run_id: &str,
) -> Result<LoadedReview, (u16, String)> {
    if !is_valid_diff_review_run_id(run_id) {
        return Err((
            400,
            json_error("invalid run_id: use ASCII letters, digits, '-' or '_'"),
        ));
    }
    let run = resolve_run_checked(data_dir, run_id)?;
    let (diff, base) = collect_run_diff(&run).map_err(|body| (500, body))?;
    let files = parse_unified_diff(&diff);
    let mut state = match load_diff_review(data_dir, &run.id) {
        Ok(state) => state,
        // The next decision replaces a damaged file, which nobody can repair in the app.
        Err(err) if err.kind() == std::io::ErrorKind::InvalidData => {
            DiffReviewState::new(run.id.clone())
        }
        Err(err) => return Err(map_diff_review_io_err(err)),
    };
    state.settle(&files);
    Ok((files, state, base))
}

fn optional_trimmed_string(
    val: &serde_json::Value,
    key: &str,
) -> Result<Option<String>, (u16, String)> {
    match val.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_owned()))
            }
        }
        Some(_) => Err((400, json_error(&format!("{key} must be a string")))),
    }
}

fn api_get_diff_review(data_dir: &Path, run_id: &str) -> (u16, String) {
    let (files, state, base) = match load_parsed_diff_and_review(data_dir, run_id) {
        Ok(pair) => pair,
        Err(err) => return err,
    };
    let summary = summarize_review(&files, &state);
    (
        200,
        with_diff_base(
            serde_json::json!({ "files": files, "state": state, "summary": summary }),
            base,
        ),
    )
}

fn api_post_diff_review(data_dir: &Path, run_id: &str, body: &str) -> (u16, String) {
    if !is_valid_diff_review_run_id(run_id) {
        return (
            400,
            json_error("invalid run_id: use ASCII letters, digits, '-' or '_'"),
        );
    }
    let val = match parse_json_body(body) {
        Ok(v) => v,
        Err(err) => return err,
    };
    if !val.is_object() {
        return (400, json_error("request body must be a JSON object"));
    }
    let file_path = match optional_trimmed_string(&val, "file_path") {
        Ok(v) => v,
        Err(err) => return err,
    };
    let hunk_id = match optional_trimmed_string(&val, "hunk_id") {
        Ok(v) => v,
        Err(err) => return err,
    };
    let decision = match val.get("decision") {
        None | Some(serde_json::Value::Null) => None,
        Some(v) => match serde_json::from_value::<ReviewDecision>(v.clone()) {
            Ok(d) => Some(d),
            Err(err) => return (400, json_error(&format!("invalid decision: {err}"))),
        },
    };
    let comment = match val.get("comment") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(s)) => Some(s.clone()),
        Some(_) => return (400, json_error("comment must be a string")),
    };
    let clear = match val.get("clear") {
        None | Some(serde_json::Value::Null) => false,
        Some(serde_json::Value::Bool(b)) => *b,
        Some(_) => return (400, json_error("clear must be a boolean")),
    };
    if !clear && file_path.is_none() && hunk_id.is_none() {
        return (400, json_error("file_path, hunk_id, or clear is required"));
    }
    if !clear && decision.is_none() && comment.is_none() {
        return (
            400,
            json_error("decision or comment is required when clear is false"),
        );
    }

    let (files, mut state, base) = match load_parsed_diff_and_review(data_dir, run_id) {
        Ok(pair) => pair,
        Err(err) => return err,
    };

    if let (Some(path), None) = (&file_path, &hunk_id) {
        // A decision about the whole file, or none, replaces those about its parts.
        if clear || decision.is_some() {
            for hunk in (files.iter().filter(|file| file.path == *path)).flat_map(|f| &f.hunks) {
                state.hunk_decisions.remove(&hunk.id);
            }
        }
    }
    if clear {
        if let Some(ref hid) = hunk_id {
            state.hunk_decisions.remove(hid);
            state.comments.remove(hid);
        } else if let Some(ref fp) = file_path {
            state.file_decisions.remove(fp);
            state.comments.remove(fp);
        } else {
            state.file_decisions.clear();
            state.hunk_decisions.clear();
            state.comments.clear();
        }
    } else {
        if let Some(dec) = decision {
            if let Some(ref hid) = hunk_id {
                state.hunk_decisions.insert(hid.clone(), dec);
            } else if let Some(ref fp) = file_path {
                // As decisions about its parts, those the agent leaves alone keep theirs.
                let hunks = files
                    .iter()
                    .filter(|f| f.path == *fp)
                    .flat_map(|f| &f.hunks);
                let ids: Vec<String> = hunks.map(|hunk| hunk.id.clone()).collect();
                state.file_decisions.remove(fp);
                if ids.is_empty() {
                    state.file_decisions.insert(fp.clone(), dec);
                }
                for id in ids {
                    state.hunk_decisions.insert(id, dec);
                }
            }
        }
        if let Some(text) = comment {
            if let Some(key) = hunk_id.as_deref().or(file_path.as_deref()) {
                if text.trim().is_empty() {
                    state.comments.remove(key);
                } else {
                    state.comments.insert(key.to_owned(), text);
                }
            }
        }
    }

    state.mark(&files);
    state.updated_at_ms = now_ms();
    if let Err(err) = save_diff_review(data_dir, &state) {
        return map_diff_review_io_err(err);
    }
    let summary = summarize_review(&files, &state);
    (
        200,
        with_diff_base(
            serde_json::json!({ "state": state, "summary": summary }),
            base,
        ),
    )
}

/// With the real names of a private session, so it is only for the screen.
fn compute_run_retrospective(
    data_dir: &Path,
    run_id: &str,
) -> Result<(RunRecord, RetrospectiveProposal, String), (u16, String)> {
    let run = resolve_run_checked(data_dir, run_id)?;
    let store = crate::open_store(data_dir).map_err(|err| (500, json_error(&err)))?;
    let events = store
        .list_events(&run.id)
        .map_err(|err| (500, json_error(&err.to_string())))?;
    let counts = |ev: &StoredEvent| !matches!(ev.event, AgentEvent::Thinking { .. });
    let newest = events.iter().rev().filter(|ev| counts(ev));
    let first = newest.take(RETROSPECTIVE_EVENT_LIMIT).last();
    let first = first.map_or(0, |ev| ev.seq);
    // The proposal cuts texts short, and half a pseudonym can be that of somebody else. So the
    // names come back before.
    let view = View::of(data_dir, &run.project_root);
    let events = view.events(events, is_working(&run), |ev| counts(ev) && ev.seq >= first);
    let events: Vec<_> = events.into_iter().map(|ev| ev.on_screen()).collect();
    let proposal = generate_retrospective(&view.all(run.clone()).on_screen(), &events);
    let markdown = format_retrospective_memory(&proposal);
    Ok((run, proposal, markdown))
}

fn api_get_retrospective(data_dir: &Path, run_id: &str) -> (u16, String) {
    match compute_run_retrospective(data_dir, run_id) {
        Ok((_, proposal, markdown)) => (
            200,
            serde_json::json!({ "proposal": proposal, "markdown": markdown }).to_string(),
        ),
        Err(err) => err,
    }
}

fn api_save_retrospective(data_dir: &Path, run_id: &str, body: &str) -> (u16, String) {
    let val = match parse_json_body(body) {
        Ok(v) => v,
        Err(err) => return err,
    };
    if !val.is_object() {
        return (400, json_error("request body must be a JSON object"));
    }
    let (run, proposal, markdown) = match compute_run_retrospective(data_dir, run_id) {
        Ok(data) => data,
        Err(err) => return err,
    };
    if let Err(why) = private_chat::refuse_to_keep(data_dir, &run.project_root, "A note") {
        return (409, json_error(&why));
    }

    let title = val
        .get("title")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&proposal.title)
        .to_owned();
    let mem_body = val
        .get("body")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&markdown)
        .to_owned();
    let tags = match val.get("tags") {
        Some(v) if !v.is_null() => {
            if !v.is_array() {
                return (400, json_error("tags must be an array of strings"));
            }
            json_string_array(&val, "tags")
        }
        _ => proposal.suggested_tags.clone(),
    };
    let kind = val
        .get("kind")
        .and_then(|v| v.as_str())
        .and_then(|s| MemoryKind::from_str(s).ok())
        .unwrap_or(if proposal.issues.is_empty() {
            MemoryKind::Observation
        } else {
            MemoryKind::Gotcha
        });

    let store = match crate::open_store(data_dir) {
        Ok(s) => s,
        Err(err) => return (500, json_error(&err)),
    };
    match store.add_memory(
        &run.project_root,
        Some(&run.id),
        kind,
        &title,
        &mem_body,
        &tags,
        &[],
        false,
    ) {
        Ok(entry) => (
            200,
            serde_json::json!({
                "ok": true,
                "id": entry.id,
            })
            .to_string(),
        ),
        Err(err) => (500, json_error(&err.to_string())),
    }
}

fn workflow_validation_response(
    valid: bool,
    errors: Vec<String>,
    waves: Vec<Vec<String>>,
    edges: Vec<serde_json::Value>,
) -> (u16, String) {
    (
        200,
        serde_json::json!({
            "valid": valid,
            "errors": errors,
            "waves": waves,
            "edges": edges,
        })
        .to_string(),
    )
}

fn api_validate_workflow(body: &str) -> (u16, String) {
    let val = match parse_json_body(body) {
        Ok(v) => v,
        Err(err) => return err,
    };
    let mut spec_val = match val.get("spec") {
        Some(inner) if inner.is_object() => inner.clone(),
        _ => val,
    };
    let Some(obj) = spec_val.as_object_mut() else {
        return workflow_validation_response(
            false,
            vec!["workflow payload must be a JSON object".to_owned()],
            Vec::new(),
            Vec::new(),
        );
    };
    if matches!(obj.get("name"), None | Some(serde_json::Value::Null)) {
        obj.insert(
            "name".to_owned(),
            serde_json::Value::String("draft".to_owned()),
        );
    }
    if matches!(obj.get("description"), None | Some(serde_json::Value::Null)) {
        obj.insert(
            "description".to_owned(),
            serde_json::Value::String(String::new()),
        );
    }
    let spec: WorkflowSpec = match serde_json::from_value(spec_val) {
        Ok(spec) => spec,
        Err(err) => {
            return workflow_validation_response(
                false,
                vec![format!("invalid workflow spec: {err}")],
                Vec::new(),
                Vec::new(),
            );
        }
    };
    if let Err(err) = workflows::validate_workflow(&spec) {
        return workflow_validation_response(false, vec![err.to_string()], Vec::new(), Vec::new());
    }
    let waves: Vec<Vec<String>> = match workflows::topological_waves(&spec.steps) {
        Ok(raw_waves) => raw_waves
            .into_iter()
            .map(|wave| wave.into_iter().map(|step| step.id.clone()).collect())
            .collect(),
        Err(err) => {
            return workflow_validation_response(
                false,
                vec![err.to_string()],
                Vec::new(),
                Vec::new(),
            );
        }
    };
    let mut seen_edges = std::collections::HashSet::new();
    let mut edges = Vec::new();
    for step in &spec.steps {
        for dep in &step.depends_on {
            if seen_edges.insert((dep.as_str(), step.id.as_str())) {
                edges.push(serde_json::json!({
                    "from": dep,
                    "to": step.id,
                }));
            }
        }
    }
    workflow_validation_response(true, Vec::new(), waves, edges)
}

#[cfg(test)]
pub(crate) static HOME_ENV_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;
    use std::path::PathBuf;

    use dingo_core::config::RoleModelConfig;
    use dingo_core::engine::RunStatus;
    use dingo_core::store::SqliteStore;
    use dingo_core::workspace::MergePolicy;

    #[test]
    fn parse_backlog_markdown_keeps_numbered_items_and_sections() {
        let md = "## Harness teardown turu 2\n\n### P0 · Güvenlik\n\n\
                  - [ ] **1. Hook güvenini hash'le sabitle.** Gövde `sha256` ile.\n\
                  - [x] **2. Bitti.** Kanıt.\n";
        let items = parse_backlog_markdown(md);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].section, "P0 · Güvenlik");
        assert_eq!(items[0].title, "1. Hook güvenini hash'le sabitle.");
        assert_eq!(items[0].detail, "Gövde `sha256` ile.");
        assert_eq!(items[0].line, 5);
        assert!(!items[0].done);
        assert!(items[1].done);
    }

    #[test]
    fn unknown_role_backend_is_rejected_before_contacting_daemon() {
        let (status, _) = api_settings(
            Path::new("."),
            r#"{"role_model":{"role":"hunter","provider":"not-a-backend"}}"#,
        );
        assert_eq!(status, 400);
    }

    #[test]
    fn api_config_exposes_learner_role_routing() {
        let data = temp_data_dir("learner-config-data");
        let project = temp_data_dir("learner-config-project");
        let query = format!("project_root={}", project.display());
        let body: serde_json::Value =
            serde_json::from_str(&api_config(&data, &query)).expect("config json");
        let learner = &body["role_routing"]["learner"];
        assert!(learner.is_object(), "learner routing missing: {body}");
        assert!(learner["provider"].is_string(), "learner provider: {body}");
        assert!(
            learner.get("model").is_some(),
            "learner model key missing: {body}"
        );
        assert!(learner["effort"].is_null(), "learner effort: {body}");

        std::fs::write(
            data.join("role-routing.json"),
            r#"{"learner":{"provider":"codex","model":"gpt-6.3-astra"}}"#,
        )
        .expect("write role overrides");
        let body: serde_json::Value =
            serde_json::from_str(&api_config(&data, &query)).expect("config json");
        assert_eq!(body["role_routing"]["learner"]["provider"], "codex");
        assert_eq!(body["role_routing"]["learner"]["model"], "gpt-6.3-astra");
    }

    #[test]
    fn a_typed_folder_is_expanded_and_has_to_exist() {
        let home = crate::home_dir().expect("home");
        assert_eq!(expand_home("~"), home);
        assert_eq!(expand_home(" ~/code/app "), home.join("code/app"));
        assert_eq!(expand_home("~other/app"), PathBuf::from("~other/app"));

        let data = temp_data_dir("missing-folder");
        let body = r#"{"prompt":"hi","project_root":"/no/such/folder"}"#;
        let (status, answer) = api_start_run(&data, body);
        assert_eq!(status, 400);
        assert!(answer.contains("Folder not found"), "{answer}");
    }

    #[test]
    fn only_a_daemon_of_this_build_gets_the_parts_of_a_meeting() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let answers = [
            ("current", Some(dingo_core::server::current_build_id())),
            ("older", Some("0.0.1-1-1".to_owned())),
            ("legacy", None),
        ];
        for (name, build) in answers {
            let data = temp_data_dir(&format!("parts-{name}"));
            let listener = LocalListener::bind(socket_path(&data)).expect("bind fake daemon");
            let starts = Arc::new(AtomicUsize::new(0));
            let (seen, is_current) = (starts.clone(), name == "current");
            thread::spawn(move || {
                while let Ok(mut stream) = listener.accept() {
                    let reader = BufReader::new(stream.try_clone().expect("clone"));
                    for line in reader.lines().map_while(Result::ok) {
                        let envelope: ClientEnvelope = serde_json::from_str(&line).expect("json");
                        let message = match (envelope.request, &build) {
                            (ClientRequest::Ping, _) => ServerMessage::Pong,
                            (ClientRequest::Version, Some(build_id)) => ServerMessage::Version {
                                build_id: build_id.clone(),
                                pid: 1,
                                active_runs: 1,
                                protocol_version: PROTOCOL_VERSION,
                            },
                            (ClientRequest::Start { .. }, _) => {
                                seen.fetch_add(1, Ordering::SeqCst);
                                ServerMessage::Started {
                                    run_id: "run-1".to_owned(),
                                }
                            }
                            _ => ServerMessage::Error {
                                message: "unknown variant".to_owned(),
                            },
                        };
                        let answer = ServerEnvelope {
                            req_id: envelope.req_id,
                            protocol_version: PROTOCOL_VERSION,
                            schema_version: dingo_core::adapter::EVENT_SCHEMA_VERSION.to_owned(),
                            message,
                        };
                        let line = serde_json::to_string(&answer).expect("serialize");
                        if writeln!(stream, "{line}").is_err() {
                            break;
                        }
                    }
                }
            });

            let start = |draft: serde_json::Value| {
                let body = serde_json::json!({
                    "prompt": "Summarize", "project_root": data, "meeting_draft": draft,
                });
                api_start_run(&data, &body.to_string())
            };
            let (status, body) = start(serde_json::json!("0b0e7a52-6f0d-4c1b-9a53-1f1a2b3c4d5e"));
            if is_current {
                assert_eq!(status, 201, "{name}: {body}");
            } else {
                assert_eq!(status, 503, "{name}: {body}");
                assert!(body.contains("another version"), "{name}: {body}");
            }
            assert_eq!(starts.load(Ordering::SeqCst), usize::from(is_current));

            // A message without parts goes to every daemon, as before.
            let (status, body) = start(serde_json::Value::Null);
            assert_eq!(status, 201, "{name}: {body}");
            assert_eq!(starts.load(Ordering::SeqCst), usize::from(is_current) + 1);
            let _ = std::fs::remove_dir_all(&data);
        }
    }

    #[test]
    fn api_settings_accepts_learner_role_model() {
        let data = temp_data_dir("settings-learner");
        let sock = socket_path(&data);
        let _ = std::fs::remove_file(&sock);
        let listener = LocalListener::bind(&sock).expect("bind fake daemon");
        #[derive(Debug, PartialEq, Eq)]
        struct SeenRoleModel {
            role: String,
            provider: Option<String>,
            model: Option<String>,
        }
        let seen: Arc<Mutex<Vec<SeenRoleModel>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_thread = seen.clone();
        thread::spawn(move || loop {
            let Ok(mut stream) = listener.accept() else {
                continue;
            };
            let seen = seen_thread.clone();
            thread::spawn(move || {
                let Ok(read_stream) = stream.try_clone() else {
                    return;
                };
                let reader = BufReader::new(read_stream);
                for line in reader.lines() {
                    let Ok(line) = line else { break };
                    let Ok(env) = serde_json::from_str::<ClientEnvelope>(line.trim()) else {
                        continue;
                    };
                    let req_id = env.req_id.clone();
                    let message = match env.request {
                        ClientRequest::Ping => ServerMessage::Pong,
                        ClientRequest::SetRoleModel {
                            ref role,
                            provider,
                            ref model,
                        } => {
                            seen.lock().expect("lock").push(SeenRoleModel {
                                role: role.clone(),
                                provider: provider.map(|w| w.name().to_owned()),
                                model: model.clone(),
                            });
                            ServerMessage::Pong
                        }
                        _ => ServerMessage::Error {
                            message: "unsupported request".to_owned(),
                        },
                    };
                    let out = ServerEnvelope {
                        req_id,
                        protocol_version: PROTOCOL_VERSION,
                        schema_version: dingo_core::adapter::EVENT_SCHEMA_VERSION.to_owned(),
                        message,
                    };
                    if writeln!(
                        stream,
                        "{}",
                        serde_json::to_string(&out).expect("serialize")
                    )
                    .is_err()
                    {
                        break;
                    }
                    if stream.flush().is_err() {
                        break;
                    }
                }
            });
        });

        let (status, body) = api_settings(
            &data,
            r#"{"role_model":{"role":"learner","provider":"codex","model":"gpt-6.3-astra"}}"#,
        );
        assert_eq!(status, 200, "body: {body}");
        let body: serde_json::Value = serde_json::from_str(&body).expect("settings json");
        assert_eq!(body["ok"], true);
        assert_eq!(body["applied"], serde_json::json!(["role_model"]));
        let seen = seen.lock().expect("lock");
        assert_eq!(
            seen.as_slice(),
            &[SeenRoleModel {
                role: "learner".to_owned(),
                provider: Some("codex".to_owned()),
                model: Some("gpt-6.3-astra".to_owned()),
            }]
        );
    }

    #[test]
    fn parse_request_head_extracts_method_path_query_host_origin_and_len() {
        let head = "POST /api/runs/abc123/follow?x=1 HTTP/1.1\r\nHost: 127.0.0.1:7878\r\nOrigin: http://127.0.0.1:7878\r\nContent-Length: 14\r\n\r\n";
        let (req, len) = parse_request_head(head).expect("parse");
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, "/api/runs/abc123/follow");
        assert_eq!(req.query, "x=1");
        assert_eq!(req.host.as_deref(), Some("127.0.0.1:7878"));
        assert_eq!(req.origin.as_deref(), Some("http://127.0.0.1:7878"));
        assert_eq!(len, 14);
    }

    #[test]
    fn route_dispatches_all_endpoints() {
        assert!(matches!(route("/"), Route::Index));
        assert!(matches!(route("/api/status"), Route::Status));
        assert!(matches!(route("/api/config"), Route::Config));
        assert!(matches!(route("/api/runs"), Route::Runs));
        assert!(matches!(route("/api/runs/search"), Route::RunsSearch));
        assert!(matches!(route("/api/runs/x/events"), Route::Events(id) if id == "x"));
        assert!(matches!(route("/api/runs/x/diff"), Route::Diff(id) if id == "x"));
        assert!(matches!(route("/api/runs/x/details"), Route::Details(id) if id == "x"));
        assert!(matches!(route("/api/runs/x/follow"), Route::Follow(id) if id == "x"));
        assert!(matches!(route("/api/runs/x/cancel"), Route::Cancel(id) if id == "x"));
        assert!(matches!(route("/api/runs/x/merge"), Route::Merge(id) if id == "x"));
        assert!(matches!(route("/api/runs/x/compact"), Route::Compact(id) if id == "x"));
        assert!(matches!(route("/api/runs/x/rewind"), Route::Rewind(id) if id == "x"));
        assert!(matches!(route("/api/runs/x/take-back"), Route::TakeBack(id) if id == "x"));
        assert!(matches!(route("/api/runs/x/bring-back"), Route::BringBack(id) if id == "x"));
        assert!(matches!(route("/api/runs/x/changed-files"), Route::ChangedFiles(id) if id == "x"));
        assert!(matches!(route("/api/runs/x/fork"), Route::Fork(id) if id == "x"));
        assert!(matches!(route("/api/runs/x/rename"), Route::Rename(id) if id == "x"));
        assert!(matches!(route("/api/runs/x/delete"), Route::Delete(id) if id == "x"));
        assert!(matches!(route("/api/runs/x/inbox"), Route::Inbox(id) if id == "x"));
        assert!(matches!(route("/api/runs/x/steer"), Route::Steer(id) if id == "x"));
        for empty in ["/api/runs//inbox", "/api/runs//steer"] {
            assert!(matches!(route(empty), Route::NotFound), "path {empty}");
        }
        assert!(matches!(route("/api/merge-queue"), Route::MergeQueue));
        assert!(
            matches!(route("/api/workflows/run"), Route::WorkflowDetail(name) if name == "run")
        );
        assert!(
            matches!(route("/api/workflows/run/save"), Route::WorkflowEdit(name, WorkflowAction::Save) if name == "run")
        );
        for invalid in [
            "/api/workflows/../save",
            "/api/workflows/a/b/revert",
            "/api/workflows//save",
            "/api/workflows/%2F",
        ] {
            assert!(matches!(route(invalid), Route::NotFound));
        }
        assert!(matches!(route("/api/skills"), Route::Skills));
        assert!(matches!(route("/api/agent-commands"), Route::AgentCommands));
        assert!(matches!(route("/api/skills/delete"), Route::SkillsDelete));
        assert!(matches!(
            route("/api/skills/recommend"),
            Route::SkillsRecommend
        ));
        assert!(matches!(
            route("/api/skills/candidates"),
            Route::SkillsCandidates
        ));
        assert!(matches!(
            route("/api/skills/candidates/approve"),
            Route::SkillsCandidatesApprove
        ));
        assert!(matches!(
            route("/api/skills/candidates/reject"),
            Route::SkillsCandidatesReject
        ));
        assert!(matches!(route("/api/skills/explore"), Route::SkillsExplore));
        assert!(matches!(route("/api/goal"), Route::GoalRun));
        assert!(matches!(route("/api/approvals/req-1"), Route::Approve(id) if id == "req-1"));
        assert!(matches!(route("/api/attachments"), Route::DraftAttachment));
        assert!(matches!(route("/api/runs/x/attachments"), Route::Attachments(id) if id == "x"));
        assert!(matches!(route("/api/settings"), Route::Settings));
        assert!(matches!(route("/api/memory"), Route::Memory));
        assert!(matches!(route("/api/mcp"), Route::Mcp));
        assert!(matches!(route("/api/mcp/test"), Route::McpTest));
        assert!(matches!(route("/api/onboarding"), Route::Onboarding));
        assert!(matches!(route("/api/update"), Route::Update));
        assert!(matches!(route("/api/costs"), Route::Costs));
        assert!(matches!(route("/api/performance"), Route::Performance));
        assert!(matches!(route("/api/runs/x/diff-review"), Route::DiffReview(id) if id == "x"));
        assert!(
            matches!(route("/api/runs/x/retrospective"), Route::Retrospective(id) if id == "x")
        );
        assert!(
            matches!(route("/api/runs/x/retrospective/save"), Route::RetrospectiveSave(id) if id == "x")
        );
        assert!(matches!(
            route("/api/workflows/validate"),
            Route::WorkflowValidate
        ));
        assert!(matches!(route("/other"), Route::NotFound));
    }

    #[test]
    fn merge_queue_post_requires_explicit_run_ids() {
        let dir = Path::new("/tmp/dingo-merge-queue-unused");
        for body in [
            r#"{}"#,
            r#"{"run_ids":[]}"#,
            r#"{"run_ids":"r1"}"#,
            r#"{"run_ids":[1]}"#,
            r#"{"run_ids":[""]}"#,
        ] {
            let (status, resp) = api_merge_queue(dir, body);
            assert_eq!(status, 400, "body {body}: {resp}");
        }
    }

    #[test]
    fn web_ui_ships_a_persistent_per_session_message_queue() {
        for needle in [
            "dingo.composer.queue.v1",
            "dingo.composer.taken.v1",
            "RUN_BUSY_STATUSES",
            "function enqueueMessage(",
            "function flushQueues(",
            "Waits until ",
            "Not confirmed",
        ] {
            assert!(
                INDEX_HTML.contains(needle),
                "web UI must ship the queue contract: {needle}"
            );
        }
        assert!(
            INDEX_HTML.contains("localStorage.setItem(QUEUE_STORAGE_KEY"),
            "queued messages must survive a reload"
        );
        assert!(
            INDEX_HTML.contains("var mode = busy ? 'queue' : 'send'")
                && INDEX_HTML.contains("mode === 'queue' ? 'Queue message' : sendLabel"),
            "the send button must switch to queue mode while the agent is busy"
        );
    }

    #[test]
    fn host_and_origin_guards_allow_only_loopback_with_port() {
        assert!(host_is_allowed("127.0.0.1:7878", 7878));
        assert!(host_is_allowed("localhost:7878", 7878));
        assert!(!host_is_allowed("evil.example.com:7878", 7878));
        assert!(!host_is_allowed("127.0.0.1:9999", 7878));
        assert!(origin_is_allowed("http://127.0.0.1:7878", 7878));
        assert!(origin_is_allowed("http://localhost:7878", 7878));
        assert!(!origin_is_allowed("https://evil.example.com", 7878));
        assert!(!origin_is_allowed("http://127.0.0.1:9999", 7878));
    }

    #[test]
    fn stop_background_server_reports_running_then_idle() {
        let dir = temp_data_dir("stop-bg");
        let (addr, started_now) = ensure_background_server(&dir, Some(0)).expect("start bg web");
        assert!(started_now, "first start must spawn a server");
        assert!(addr.port() > 0);

        // Reload must leave this process, and so the terminal session, alone.
        let link = background_link().expect("private link");
        let (_, key) = link.split_once("#bot-editor=").expect("key in link");
        let call = |request: &str| {
            send(
                addr,
                &format!("{request} HTTP/1.1\r\nHost: {addr}\r\nX-Dingo-Editor: {key}\r\n\r\n"),
            )
        };
        assert_eq!(json_body(&call("GET /api/status"))["can_reload"], false);
        let reload = call("POST /api/reload");
        assert!(reload.starts_with("HTTP/1.1 409"), "{reload}");
        thread::sleep(Duration::from_millis(400));
        assert!(call("GET /api/status").starts_with("HTTP/1.1 200"));

        assert!(
            stop_background_server().expect("stop running server"),
            "running server must report stopped"
        );
        // The listener is dropped before stop returns, so a fresh start must
        // spawn a new server instead of reusing the stopped one.
        let (next_addr, restarted) =
            ensure_background_server(&dir, Some(0)).expect("restart bg web");
        assert!(restarted, "stopped server must not be reused");
        assert!(next_addr.port() > 0);
        assert!(
            stop_background_server().expect("stop restarted server"),
            "restarted server must report stopped"
        );
        assert!(
            !stop_background_server().expect("stop idle server"),
            "no server means nothing to stop"
        );
    }

    #[test]
    fn parse_after_reads_seq_param() {
        assert_eq!(parse_after("after=10"), Some(10));
        assert_eq!(parse_after("after=10&x=1"), Some(10));
        assert_eq!(parse_after(""), None);
        assert_eq!(parse_after("after=abc"), None);
    }

    #[test]
    fn search_limit_defaults_and_clamps() {
        assert_eq!(search_limit(""), SEARCH_LIMIT_DEFAULT);
        assert_eq!(search_limit("q=foo"), SEARCH_LIMIT_DEFAULT);
        assert_eq!(search_limit("limit=abc"), SEARCH_LIMIT_DEFAULT);
        assert_eq!(search_limit("limit=0"), 1);
        assert_eq!(search_limit("limit=7"), 7);
        assert_eq!(search_limit("limit=999999"), SEARCH_LIMIT_MAX);
    }

    #[test]
    fn runs_limit_defaults_and_clamps() {
        assert_eq!(runs_limit(""), RUN_LIMIT_DEFAULT);
        assert_eq!(runs_limit("q=foo"), RUN_LIMIT_DEFAULT);
        assert_eq!(runs_limit("limit=abc"), RUN_LIMIT_DEFAULT);
        assert_eq!(runs_limit("limit="), RUN_LIMIT_DEFAULT);
        assert_eq!(runs_limit("limit=0"), 1);
        assert_eq!(runs_limit("limit=-3"), RUN_LIMIT_DEFAULT);
        assert_eq!(runs_limit("limit=2"), 2);
        assert_eq!(runs_limit("limit=999999"), RUN_LIMIT_MAX);
        assert_eq!(runs_limit("limit=2000"), RUN_LIMIT_MAX);
        assert_eq!(RUN_LIMIT_DEFAULT, 500);
        assert_eq!(RUN_LIMIT_MAX, 2000);
    }

    fn make_run() -> RunRecord {
        RunRecord {
            routing: None,
            bot_id: None,
            bot_revision_id: None,
            project_id: None,
            trigger: None,
            id: "run1234567890abcd".to_owned(),
            parent_run_id: None,
            role_name: "hunter".to_owned(),
            project_root: PathBuf::from("/tmp/dummy"),
            prompt: "test prompt".to_owned(),
            provider: ProviderId::OPENCODE,
            watchdog: None,
            status: RunStatus::Completed,
            merge_policy: MergePolicy::ManualApproval,
            input_tokens: 10,
            output_tokens: 20,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            session_id: None,
            compacted_context: None,
            context_used: None,
            end: None,
            waits_until_ms: None,
            created_at_ms: 0,
            updated_at_ms: 0,
            summary: None,
            error: None,
            worktree_path: None,
            branch_name: None,
            base_branch: None,
            name: None,
        }
    }

    fn temp_data_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("dingo-web-test-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn seed_run(data_dir: &Path) {
        let store = SqliteStore::open(&data_dir.join("state.db")).expect("open store");
        store.insert_run(&make_run()).expect("insert run");
    }

    /// Seeds four runs sharing `common keyword` and one event-only unique phrase.
    fn seed_search_fixture(data_dir: &Path) -> Vec<String> {
        let store = SqliteStore::open(&data_dir.join("state.db")).expect("open store");
        let ids: Vec<String> = (0..4).map(|i| format!("searchrun{i}0abcd")).collect();
        for (i, id) in ids.iter().enumerate() {
            let mut run = make_run();
            run.id = id.clone();
            run.prompt = format!("common keyword session {i}");
            run.created_at_ms = i as i64;
            run.updated_at_ms = i as i64;
            store.insert_run(&run).expect("insert search run");
        }
        store
            .append_event(
                &ids[0],
                1,
                "hunter",
                &AgentEvent::TextDelta {
                    text: "zanzibar quartz telemetry".to_owned(),
                },
            )
            .expect("append search event");
        ids
    }

    /// Parses the JSON body of a raw HTTP response.
    fn json_body(resp: &str) -> serde_json::Value {
        let body = resp.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
        serde_json::from_str(body).expect("json body")
    }

    /// Extracts `run_ids` from a raw `/api/runs/search` response.
    fn run_ids_of(resp: &str) -> Vec<String> {
        json_body(resp)["run_ids"]
            .as_array()
            .expect("run_ids array")
            .iter()
            .map(|v| v.as_str().expect("string id").to_owned())
            .collect()
    }

    /// Extracts `runs` from a raw `/api/runs` response.
    fn runs_of(resp: &str) -> Vec<serde_json::Value> {
        json_body(resp)["runs"]
            .as_array()
            .expect("runs array")
            .clone()
    }

    const TEST_KEY: &str = "12345678-1234-4321-8123-123456789abc";

    /// Uses the TUI host, so no test can replace the test process by reloading.
    fn test_access() -> WebAccess {
        WebAccess {
            key: AccessKey::parse(TEST_KEY).unwrap(),
            host: WebHost::Tui,
        }
    }

    fn start_server(data_dir: &Path) -> SocketAddr {
        let listener = bind_listener(0).expect("bind ephemeral");
        let addr = listener.local_addr().expect("local addr");
        let data_dir = data_dir.to_path_buf();
        thread::spawn(move || serve_with_stop(listener, &data_dir, None, test_access()));
        addr
    }

    fn raw_request(addr: SocketAddr, host: &str, path: &str) -> String {
        send(
            addr,
            &format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nX-Dingo-Editor: {TEST_KEY}\r\n\r\n"),
        )
    }

    fn send(addr: SocketAddr, request: &str) -> String {
        let mut stream = TcpStream::connect(addr).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .expect("set timeout");
        stream.write_all(request.as_bytes()).expect("write request");
        let mut out = String::new();
        stream.read_to_string(&mut out).expect("read response");
        out
    }

    fn raw_post(
        addr: SocketAddr,
        host: &str,
        origin: Option<&str>,
        path: &str,
        body: &str,
    ) -> String {
        raw_post_bytes(
            addr,
            host,
            origin,
            path,
            body.as_bytes(),
            "application/json",
        )
    }

    fn raw_post_bytes(
        addr: SocketAddr,
        host: &str,
        origin: Option<&str>,
        path: &str,
        body: &[u8],
        content_type: &str,
    ) -> String {
        let mut stream = TcpStream::connect(addr).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .expect("set timeout");
        let origin_hdr = origin
            .map(|o| format!("Origin: {o}\r\n"))
            .unwrap_or_default();
        let mut payload = format!(
            "POST {path} HTTP/1.1\r\nHost: {host}\r\nX-Dingo-Editor: {TEST_KEY}\r\n{origin_hdr}Content-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        payload.extend_from_slice(body);
        stream.write_all(&payload).expect("write post request");
        let mut out = String::new();
        match stream.read_to_string(&mut out) {
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset && !out.is_empty() => {}
            Err(err) => panic!("read response: {err:?}"),
        }
        out
    }

    #[test]
    fn api_runs_over_tcp_returns_seeded_run() {
        let dir = temp_data_dir("runs");
        seed_run(&dir);
        let addr = start_server(&dir);
        let host = format!("127.0.0.1:{}", addr.port());

        let resp = raw_request(addr, &host, "/api/runs");
        assert!(resp.starts_with("HTTP/1.1 200"), "resp: {resp}");
        assert!(resp.contains("\"runs\""), "resp: {resp}");
        assert!(resp.contains("test prompt"), "resp: {resp}");
        assert!(
            resp.contains("X-Content-Type-Options: nosniff"),
            "resp: {resp}"
        );
    }

    #[test]
    fn api_runs_say_why_a_run_broke_off() {
        let dir = temp_data_dir("run-end");
        let store = SqliteStore::open(&dir.join("state.db")).expect("open store");
        let mut run = make_run();
        run.status = RunStatus::Running;
        store.insert_run(&run).expect("insert run");
        store
            .transition_run_status(&run.id, RunStatus::Failed, None, Some("lost\nthe network"))
            .expect("fail");
        let first = || {
            let list: serde_json::Value = serde_json::from_str(&api_runs(&dir, "")).unwrap();
            list["runs"][0].clone()
        };
        let end = first()["end"].clone();
        assert_eq!(end["stopped_by"], "unknown");
        assert_eq!(end["exit_code"], serde_json::Value::Null);
        assert_eq!(end["last_error"], "lost\nthe network");
        assert_eq!(end["reason"], "lost");
        store
            .transition_run_status(&run.id, RunStatus::Running, None, None)
            .expect("run again");
        assert_eq!(first()["end"], serde_json::Value::Null);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn api_runs_honors_and_clamps_limit() {
        let dir = temp_data_dir("runs-limit");
        seed_search_fixture(&dir); // seeds 4 runs
        let addr = start_server(&dir);
        let host = format!("127.0.0.1:{}", addr.port());

        let none = raw_request(addr, &host, "/api/runs");
        assert!(none.starts_with("HTTP/1.1 200"), "resp: {none}");
        assert_eq!(runs_of(&none).len(), 4, "default limit keeps all 4: {none}");

        let two = raw_request(addr, &host, "/api/runs?limit=2");
        assert!(two.starts_with("HTTP/1.1 200"), "resp: {two}");
        let two_runs = runs_of(&two);
        assert_eq!(two_runs.len(), 2, "limit=2 resp: {two}");
        // Newest first: the fixture stamps created_at_ms = index.
        assert_eq!(two_runs[0]["id"], "searchrun30abcd");
        assert_eq!(two_runs[1]["id"], "searchrun20abcd");

        let one = raw_request(addr, &host, "/api/runs?limit=0");
        assert!(one.starts_with("HTTP/1.1 200"), "resp: {one}");
        assert_eq!(runs_of(&one).len(), 1, "limit=0 clamps to 1: {one}");

        let all = raw_request(addr, &host, "/api/runs?limit=999999");
        assert!(all.starts_with("HTTP/1.1 200"), "resp: {all}");
        assert_eq!(
            runs_of(&all).len(),
            4,
            "large limit is capped, not empty: {all}"
        );
    }

    #[test]
    fn a_session_shows_its_own_files_and_no_others() {
        let dir = temp_data_dir("run-files");
        let project = dir.join("project");
        std::fs::create_dir_all(project.join(".git")).unwrap();
        for name in ["notes.md", ".git/config.md", "../private.md", "../named.md"] {
            std::fs::write(project.join(name), "text").unwrap();
        }
        let store = crate::open_store(&dir).unwrap();
        let mut run = make_run();
        run.id = "run-1".into();
        run.worktree_path = None;
        run.project_root = project.clone();
        store.insert_run(&run).unwrap();
        let named = dir.join("named.md");
        let input = serde_json::json!({ "file_path": named });
        let call = dingo_core::adapter::AgentEvent::ToolCall {
            name: "Read".into(),
            input,
        };
        store.append_event("run-1", 1, "alpha", &call).unwrap();
        let addr = start_server(&dir);
        let host = format!("127.0.0.1:{}", addr.port());
        let origin = format!("http://{host}");
        let get = |path: &str| raw_request(addr, &host, &format!("/api/runs/run-1/{path}"));

        let listed = json_body(&get("files"));
        assert_eq!(
            listed["files"].as_array().map(Vec::len),
            Some(1),
            "{listed}"
        );
        // A file elsewhere that the session named can be read, never written.
        let outside = format!("file?path={}", named.display());
        assert_eq!(json_body(&get(&outside))["editable"], false);
        let edit =
            serde_json::json!({"text": "x", "version": json_body(&get(&outside))["version"]});
        let url = format!("/api/runs/run-1/{outside}");
        let reply = raw_post(addr, &host, Some(&origin), &url, &edit.to_string());
        assert!(reply.starts_with("HTTP/1.1 400"), "{reply}");
        let private = dir.join("private.md");
        for refused in ["../private.md", ".git/config.md", private.to_str().unwrap()] {
            let reply = get(&format!("file?path={refused}"));
            assert!(reply.starts_with("HTTP/1.1 400"), "{refused}: {reply}");
        }

        let opened = json_body(&get("file?path=notes.md"));
        assert_eq!(opened["text"], "text");
        let edit = serde_json::json!({"text": "better", "version": opened["version"]}).to_string();
        let url = "/api/runs/run-1/file?path=notes.md";
        assert!(raw_post(addr, &host, Some(&origin), url, &edit).starts_with("HTTP/1.1 200"));
        assert_eq!(
            std::fs::read_to_string(project.join("notes.md")).unwrap(),
            "better"
        );
        // The same edit again was made on a text that is gone.
        assert!(raw_post(addr, &host, Some(&origin), url, &edit).starts_with("HTTP/1.1 400"));

        let off = r#"{"id":"files","enabled":false}"#;
        raw_post(addr, &host, Some(&origin), "/api/features", off);
        assert!(get("files").starts_with("HTTP/1.1 400"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn api_inbox_and_steer_roundtrip_over_tcp() {
        let dir = temp_data_dir("inbox-steer");
        let store = SqliteStore::open(&dir.join("state.db")).unwrap();
        let mut run = make_run();
        run.id = "run-1".to_owned();
        store.insert_run(&run).unwrap();
        let addr = start_server(&dir);
        let host = format!("127.0.0.1:{}", addr.port());
        let origin = format!("http://{host}");

        let empty = raw_request(addr, &host, "/api/runs/run-1/inbox");
        assert!(empty.starts_with("HTTP/1.1 200"), "resp: {empty}");
        let body = json_body(&empty);
        assert_eq!(body["run_id"], "run-1");
        assert_eq!(body["steer_count"], 0);
        assert_eq!(body["queue_count"], 0);
        assert_eq!(body["messages"].as_array().map(Vec::len), Some(0));

        let posted = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/runs/run-1/steer",
            r#"{"id":"msg-1","body":"  focus on tests  ","waited_ms":60000,"wake_on_restart":true}"#,
        );
        assert!(posted.starts_with("HTTP/1.1 200"), "resp: {posted}");
        let body = json_body(&posted);
        let written = body["message"]["created_at_ms"].as_i64().unwrap();
        assert!(
            (60_000..90_000).contains(&(now_ms() - written)),
            "{written}"
        );
        assert_eq!(body["ok"], true);
        assert_eq!(body["message"]["id"], "msg-1");
        assert_eq!(body["message"]["body"], "focus on tests");
        assert_eq!(body["message"]["lane"], "steer");
        assert_eq!(body["message"]["wake_on_restart"], true);
        assert_eq!(body["steer_count"], 1);
        assert_eq!(body["queue_count"], 0);

        // Re-posting the same id is idempotent and never consumes a second slot.
        let retried = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/runs/run-1/steer",
            r#"{"id":"msg-1","body":"different text"}"#,
        );
        assert!(retried.starts_with("HTTP/1.1 200"), "resp: {retried}");
        let body = json_body(&retried);
        assert_eq!(body["steer_count"], 1);
        assert_eq!(body["message"]["body"], "focus on tests");

        // An explicit body but no id gets a generated identity.
        let generated = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/runs/run-1/steer",
            r#"{"body":"second steer"}"#,
        );
        assert!(generated.starts_with("HTTP/1.1 200"), "resp: {generated}");
        let body = json_body(&generated);
        assert_eq!(body["steer_count"], 2);
        assert!(
            body["message"]["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("steer-")),
            "resp: {generated}"
        );

        let inbox = raw_request(addr, &host, "/api/runs/run-1/inbox");
        assert!(inbox.starts_with("HTTP/1.1 200"), "resp: {inbox}");
        let body = json_body(&inbox);
        assert_eq!(body["steer_count"], 2);
        assert_eq!(body["queue_count"], 0);
        let messages = body["messages"].as_array().expect("messages array");
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["body"], "focus on tests");
        assert_eq!(messages[1]["body"], "second steer");
    }

    #[test]
    fn api_inbox_and_steer_reject_invalid_input() {
        let dir = temp_data_dir("inbox-invalid");
        let addr = start_server(&dir);
        let host = format!("127.0.0.1:{}", addr.port());
        let origin = format!("http://{host}");

        for path in ["/api/runs/bad.id/inbox", "/api/runs/bad.id/steer"] {
            let resp = if path.ends_with("/steer") {
                raw_post(addr, &host, Some(&origin), path, r#"{"body":"hello"}"#)
            } else {
                raw_request(addr, &host, path)
            };
            assert!(resp.starts_with("HTTP/1.1 400"), "{path} resp: {resp}");
            assert!(json_body(&resp)["error"].is_string(), "{path} resp: {resp}");
        }

        for body in [
            r#"{}"#,
            r#"{"body":""}"#,
            r#"{"body":"   "}"#,
            r#"{"body":7}"#,
        ] {
            let resp = raw_post(addr, &host, Some(&origin), "/api/runs/run-1/steer", body);
            assert!(resp.starts_with("HTTP/1.1 400"), "body {body} resp: {resp}");
        }
    }

    #[test]
    fn api_status_counts_active_runs_over_tcp() {
        let dir = temp_data_dir("active-runs");
        {
            let store = SqliteStore::open(&dir.join("state.db")).expect("open store");
            let statuses = [
                RunStatus::Queued,
                RunStatus::Running,
                RunStatus::Verifying,
                RunStatus::Reviewing,
                RunStatus::Completed,
                RunStatus::Failed,
            ];
            for (index, status) in statuses.into_iter().enumerate() {
                let mut run = make_run();
                run.id = format!("active-run-{index}");
                run.status = status;
                run.created_at_ms = index as i64;
                run.updated_at_ms = crate::now_ms();
                store.insert_run(&run).expect("insert run");
            }
        }
        let addr = start_server(&dir);
        let host = format!("127.0.0.1:{}", addr.port());

        let resp = raw_request(addr, &host, "/api/status");
        assert!(resp.starts_with("HTTP/1.1 200"), "resp: {resp}");
        let body = json_body(&resp);
        assert_eq!(body["active_runs"], 4, "resp: {resp}");
        assert_eq!(body["daemon_stale"], false, "resp: {resp}");
    }

    #[test]
    fn api_runs_search_blank_query_returns_empty_list() {
        let dir = temp_data_dir("search-blank");
        seed_search_fixture(&dir);
        let addr = start_server(&dir);
        let host = format!("127.0.0.1:{}", addr.port());

        for path in [
            "/api/runs/search",
            "/api/runs/search?q=",
            "/api/runs/search?q=%20%20",
            "/api/runs/search?limit=5",
        ] {
            let resp = raw_request(addr, &host, path);
            assert!(resp.starts_with("HTTP/1.1 200"), "{path} resp: {resp}");
            assert!(run_ids_of(&resp).is_empty(), "{path} resp: {resp}");
        }
    }

    #[test]
    fn api_runs_search_returns_event_hits_and_clamps_limit() {
        let dir = temp_data_dir("search-hits");
        let ids = seed_search_fixture(&dir);
        let addr = start_server(&dir);
        let host = format!("127.0.0.1:{}", addr.port());

        // Event-only text (percent-encoded query) resolves to the owning run.
        let event_hit = raw_request(addr, &host, "/api/runs/search?q=zanzibar%20quartz");
        assert!(event_hit.starts_with("HTTP/1.1 200"), "resp: {event_hit}");
        assert_eq!(
            run_ids_of(&event_hit),
            vec![ids[0].clone()],
            "resp: {event_hit}"
        );

        // A field-only query matches every seeded run.
        let field_hit = raw_request(addr, &host, "/api/runs/search?q=common");
        assert_eq!(run_ids_of(&field_hit).len(), ids.len(), "resp: {field_hit}");

        // `limit=0` clamps up to one row; oversized limits clamp to the ceiling.
        let clamped_low = raw_request(addr, &host, "/api/runs/search?q=common&limit=0");
        assert_eq!(run_ids_of(&clamped_low).len(), 1, "resp: {clamped_low}");

        let clamped_high = raw_request(addr, &host, "/api/runs/search?q=common&limit=999999");
        assert_eq!(
            run_ids_of(&clamped_high).len(),
            ids.len(),
            "resp: {clamped_high}"
        );
    }

    #[test]
    fn api_runs_search_rejects_oversized_queries() {
        let dir = temp_data_dir("search-long");
        seed_search_fixture(&dir);
        let addr = start_server(&dir);
        let host = format!("127.0.0.1:{}", addr.port());

        let long = "a".repeat(SEARCH_QUERY_MAX_CHARS + 1);
        let resp = raw_request(addr, &host, &format!("/api/runs/search?q={long}"));
        assert!(resp.starts_with("HTTP/1.1 200"), "resp: {resp}");
        let body = json_body(&resp);
        assert!(
            body["error"]
                .as_str()
                .is_some_and(|e| e.contains("too long")),
            "resp: {resp}"
        );

        let ok = raw_request(
            addr,
            &host,
            &format!("/api/runs/search?q={}", "a".repeat(SEARCH_QUERY_MAX_CHARS)),
        );
        assert!(ok.starts_with("HTTP/1.1 200"), "resp: {ok}");
        assert!(json_body(&ok).get("run_ids").is_some(), "resp: {ok}");
    }

    #[test]
    fn post_on_runs_search_is_method_not_allowed() {
        let dir = temp_data_dir("search-post");
        seed_search_fixture(&dir);
        let addr = start_server(&dir);
        let host = format!("127.0.0.1:{}", addr.port());
        let origin = format!("http://{host}");

        let resp = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/runs/search?q=common",
            "{}",
        );
        assert!(resp.starts_with("HTTP/1.1 405"), "resp: {resp}");
    }

    #[test]
    fn bad_host_header_is_forbidden() {
        let dir = temp_data_dir("badhost");
        seed_run(&dir);
        let addr = start_server(&dir);

        let resp = raw_request(addr, "evil.example.com", "/api/runs");
        assert!(resp.starts_with("HTTP/1.1 403"), "resp: {resp}");
    }

    #[test]
    fn cross_origin_post_is_blocked() {
        let dir = temp_data_dir("csrf");
        seed_run(&dir);
        let addr = start_server(&dir);
        let host = format!("127.0.0.1:{}", addr.port());

        let resp = raw_post(
            addr,
            &host,
            Some("https://evil.example.com"),
            "/api/memory",
            "{}",
        );
        assert!(resp.starts_with("HTTP/1.1 403"), "resp: {resp}");
    }

    /// Walks the route table, so a new route is covered without editing this test.
    #[test]
    fn every_route_except_the_page_needs_this_servers_key() {
        let dir = temp_data_dir("no-key");
        seed_run(&dir);
        let addr = start_server(&dir);
        let public = ["/", "/mic.js", "/ui.js"];
        let other_key = format!("X-Dingo-Editor: {}\r\n", uuid::Uuid::new_v4());
        let mut protected = 0;
        for (pattern, _) in ROUTES {
            let path = pattern
                .split('/')
                .map(|segment| match segment {
                    ":id"
                        if ["/api/memory/", "/api/decisions/"]
                            .iter()
                            .any(|p| pattern.starts_with(p)) =>
                    {
                        "1"
                    }
                    ":id" => "run12345",
                    param if param.starts_with(':') => "sample",
                    fixed => fixed,
                })
                .collect::<Vec<_>>()
                .join("/");
            assert!(
                !matches!(route(&path), Route::NotFound),
                "{pattern} is unreachable as {path}"
            );
            for method in ["GET", "POST", "PUT", "DELETE", "HEAD", "OPTIONS", "PATCH"] {
                for key in ["", other_key.as_str()] {
                    let resp = send(
                        addr,
                        &format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{key}\r\n"),
                    );
                    if public.contains(pattern) {
                        assert!(!resp.starts_with("HTTP/1.1 401"), "{method} {path}: {resp}");
                        assert!(!resp.contains(TEST_KEY), "{method} {path} reveals the key");
                    } else {
                        assert!(resp.starts_with("HTTP/1.1 401"), "{method} {path}: {resp}");
                        protected += 1;
                    }
                }
            }
        }
        assert!(protected > 0);
        for path in ["/api/status", "/api/runs", "/api/runs/run12345/events"] {
            let resp = raw_request(addr, &addr.to_string(), path);
            assert!(resp.starts_with("HTTP/1.1 200"), "{path}: {resp}");
        }
        let repeated = format!("X-Dingo-Editor: {TEST_KEY}\r\n").repeat(2);
        let resp = send(
            addr,
            &format!("GET /api/status HTTP/1.1\r\nHost: {addr}\r\n{repeated}\r\n"),
        );
        assert!(resp.starts_with("HTTP/1.1 400"), "{resp}");
    }

    #[test]
    fn a_request_without_the_key_is_refused_before_its_body_arrives() {
        let dir = temp_data_dir("no-key-body");
        let addr = start_server(&dir);
        let announced = MAX_BODY_BYTES;
        let own_host = format!("Host: {addr}\r\n");
        for (path, headers) in [
            ("/api/attachments", own_host.clone()),
            ("/", own_host.clone()),
            ("/api/attachments", "Host: evil.example.com\r\n".to_owned()),
            (
                "/api/attachments",
                format!("{own_host}Origin: http://evil.example.com\r\n"),
            ),
        ] {
            let asked = Instant::now();
            let resp = send(
                addr,
                &format!("POST {path} HTTP/1.1\r\n{headers}Content-Length: {announced}\r\n\r\n"),
            );
            assert!(resp.starts_with("HTTP/1.1 4"), "{path} {headers}: {resp:?}");
            assert!(
                asked.elapsed() < READ_TIMEOUT / 2,
                "{path} {headers}: the server waited for the body"
            );
        }
    }

    #[test]
    fn a_refused_upload_still_gets_its_answer() {
        let dir = temp_data_dir("no-key-upload");
        let addr = start_server(&dir);
        let body = "x".repeat(100 * 1024);
        for _ in 0..20 {
            let resp = send(
                addr,
                &format!(
                    "POST /api/attachments HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                ),
            );
            assert!(resp.starts_with("HTTP/1.1 401"), "{resp}");
        }
    }

    #[test]
    fn a_refused_text_is_told_apart_from_a_lost_answer() {
        let refused = format!(
            "invalid persisted data in state.db: {} Why.",
            private_chat::NOT_SENT
        );
        let answer: serde_json::Value = serde_json::from_str(&json_error(&refused)).unwrap();
        assert_eq!(answer["not_sent"], true);
        assert_eq!(answer["error"], format!("{} Why.", private_chat::NOT_SENT));
        let lost: serde_json::Value =
            serde_json::from_str(&json_error("daemon write failed")).unwrap();
        assert_eq!(lost, serde_json::json!({ "error": "daemon write failed" }));
    }

    /// The browser gets a file, because its command line is public. This needs
    /// its own PATH, so the test runs itself again in a child process.
    #[cfg(unix)]
    #[test]
    fn the_browser_opener_never_sees_the_private_link() {
        use std::os::unix::fs::PermissionsExt;
        const CHILD: &str = "DINGO_TEST_OPENER_DIR";
        let Some(dir) = std::env::var_os(CHILD).map(PathBuf::from) else {
            let dir = temp_data_dir("opener");
            for opener in ["open", "xdg-open"] {
                let script = dir.join(opener);
                let record = format!(
                    "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{0}/argv.tmp'\nmv '{0}/argv.tmp' '{0}/argv'\n",
                    dir.display()
                );
                std::fs::write(&script, record).unwrap();
                std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "web::tests::the_browser_opener_never_sees_the_private_link",
                ])
                .env(CHILD, &dir)
                .env("PATH", format!("{}:/usr/bin:/bin", dir.display()))
                .output()
                .unwrap();
            let report = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success(), "{report}");
            assert!(report.contains("1 passed"), "{report}");
            return;
        };

        ensure_background_server(&dir, Some(0)).expect("start bg web");
        let link = background_link().expect("private link");
        let (_, key) = link.split_once("#bot-editor=").expect("key in link");
        open_background_link(&dir).expect("open the browser");

        let argv = dir.join("argv");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !argv.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        let argv = std::fs::read_to_string(argv).expect("the opener ran");
        assert!(!argv.contains(key), "the key is in argv: {argv}");
        let page = PathBuf::from(argv.lines().last().expect("a page"));
        let mode = std::fs::metadata(&page).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "other accounts can read {argv}");
        let text = std::fs::read_to_string(&page).unwrap();
        assert!(
            text.contains(&format!("location.replace(\"{link}\")")),
            "{text}"
        );

        stop_background_server().expect("stop bg web");
        assert!(!page.exists(), "the link outlived its server");
    }

    #[test]
    fn bot_api_preserves_history_and_rejects_stale_updates() {
        let dir = temp_data_dir("profile-edit");
        let create = r#"{"action":"save","id":"atlas","profile":{"name":"Atlas","role":"Hunter","skills":["rust"]}}"#;
        assert_eq!(api_bots(&dir, "", Some(create)).0, 200);
        assert_eq!(api_bots(&dir, "", Some(create)).0, 409);
        let data: serde_json::Value =
            serde_json::from_str(&api_bots(&dir, "id=atlas", None).1).unwrap();
        assert_eq!(data["bots"][0]["profile"]["role"], "hunter");
    }
    #[test]
    fn api_memory_roundtrip_over_tcp() {
        let dir = temp_data_dir("memory");
        seed_run(&dir);
        let addr = start_server(&dir);
        let host = format!("127.0.0.1:{}", addr.port());
        let origin = format!("http://{host}");

        let post_resp = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/memory",
            r#"{"project_root":"/tmp/dummy","kind":"decision","title":"Use 3-col layout","body":"Sessions | Chat | Agent Map","pinned":true}"#,
        );
        assert!(post_resp.starts_with("HTTP/1.1 201"), "resp: {post_resp}");
        assert!(post_resp.contains("Use 3-col layout"), "resp: {post_resp}");

        let get_resp = raw_request(addr, &host, "/api/memory?project_root=/tmp/dummy");
        assert!(get_resp.starts_with("HTTP/1.1 200"), "resp: {get_resp}");
        assert!(get_resp.contains("Use 3-col layout"), "resp: {get_resp}");

        // The Memory page asks for notes only: run summaries stay with their session.
        crate::open_store(&dir)
            .unwrap()
            .upsert_run_handoff(
                Path::new("/tmp/dummy"),
                "run12345",
                "Finished run",
                "Done",
                &[],
                &[],
            )
            .unwrap();
        let notes = raw_request(
            addr,
            &host,
            "/api/memory?notes=true&project_root=/tmp/dummy",
        );
        assert!(notes.contains("Use 3-col layout"), "resp: {notes}");
        assert!(!notes.contains("Finished run"), "resp: {notes}");
        assert!(notes.contains("\"headline_limit\":12"), "resp: {notes}");
    }

    #[test]
    fn the_terminal_gets_the_same_answers_as_the_browser() {
        let dir = temp_data_dir("local-request");
        seed_run(&dir);
        let runs = local_request(&dir, "GET", "/api/runs", None).unwrap();
        let id = runs["runs"][0]["id"].as_str().unwrap_or_default();
        assert!(id.starts_with("run12345"), "{runs}");
        let bad = serde_json::json!({ "title": "" });
        assert!(local_request(&dir, "POST", "/api/memory", Some(&bad)).is_err());
        assert!(local_request(&dir, "GET", "/api/nothing", None).is_err());
    }

    #[test]
    fn api_details_and_config_over_tcp() {
        let dir = temp_data_dir("details");
        seed_run(&dir);
        let addr = start_server(&dir);
        let host = format!("127.0.0.1:{}", addr.port());

        let resp = raw_request(addr, &host, "/api/runs/run12345/details");
        assert!(resp.starts_with("HTTP/1.1 200"), "resp: {resp}");
        assert!(resp.contains("\"verifications\""), "resp: {resp}");
        assert!(resp.contains("\"todos\""), "resp: {resp}");
        assert!(resp.contains("\"checkpoints\""), "resp: {resp}");

        let cfg = raw_request(addr, &host, "/api/config");
        assert!(cfg.starts_with("HTTP/1.1 200"), "cfg: {cfg}");
        assert!(cfg.contains("\"providers\""), "cfg: {cfg}");
        assert!(cfg.contains("\"workflows\""), "cfg: {cfg}");
    }

    const PNG: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
        b'R',
    ];

    #[test]
    fn attachment_upload_saves_png_for_run_and_draft() {
        use crate::attach::sha256_hex;

        let dir = temp_data_dir("attach");
        seed_run(&dir);
        let addr = start_server(&dir);
        let host = format!("127.0.0.1:{}", addr.port());
        let origin = format!("http://{host}");
        let name = format!("{}.png", &sha256_hex(PNG)[..16]);

        let resp = raw_post_bytes(
            addr,
            &host,
            Some(&origin),
            "/api/runs/run12345/attachments",
            PNG,
            "application/octet-stream",
        );
        assert!(resp.starts_with("HTTP/1.1 200"), "resp: {resp}");
        assert!(resp.contains("\"reference\":\"[image: "), "resp: {resp}");

        let saved = dir
            .join("attachments")
            .join("run1234567890abcd")
            .join(&name);
        assert!(saved.is_absolute());
        assert_eq!(std::fs::read(&saved).expect("saved png"), PNG);
        let (_, json_body) = resp.split_once("\r\n\r\n").expect("http body");
        let parsed: serde_json::Value = serde_json::from_str(json_body).expect("valid json");
        assert_eq!(
            parsed["path"].as_str(),
            Some(saved.to_string_lossy().as_ref()),
            "resp: {resp}"
        );

        let draft = raw_post_bytes(
            addr,
            &host,
            Some(&origin),
            "/api/attachments",
            PNG,
            "image/png",
        );
        assert!(draft.starts_with("HTTP/1.1 200"), "resp: {draft}");
        assert!(dir.join("attachments").join("draft").join(&name).exists());
    }

    #[test]
    fn attachment_upload_rejects_non_image_and_empty_body() {
        let dir = temp_data_dir("attach-bad");
        seed_run(&dir);
        let addr = start_server(&dir);
        let host = format!("127.0.0.1:{}", addr.port());
        let origin = format!("http://{host}");

        let resp = raw_post_bytes(
            addr,
            &host,
            Some(&origin),
            "/api/runs/run12345/attachments",
            b"not an image",
            "image/png",
        );
        assert!(resp.starts_with("HTTP/1.1 400"), "resp: {resp}");

        let empty = raw_post_bytes(
            addr,
            &host,
            Some(&origin),
            "/api/attachments",
            b"",
            "image/png",
        );
        assert!(empty.starts_with("HTTP/1.1 400"), "resp: {empty}");
    }

    fn git_in(dir: &Path, args: &[&str]) {
        let output = Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Minimal daemon socket that handles Rewind through the real engine path
    /// and Pong barriers, enough to exercise the HTTP endpoint end to end.
    fn start_fake_rewind_daemon(data_dir: &Path) {
        let sock = socket_path(data_dir);
        let _ = std::fs::remove_file(&sock);
        let listener = LocalListener::bind(&sock).expect("bind fake daemon");
        let daemon_dir = data_dir.to_path_buf();
        thread::spawn(move || loop {
            let Ok(mut stream) = listener.accept() else {
                continue;
            };
            let daemon_dir = daemon_dir.clone();
            thread::spawn(move || {
                let Ok(read_stream) = stream.try_clone() else {
                    return;
                };
                let reader = BufReader::new(read_stream);
                for line in reader.lines() {
                    let Ok(line) = line else { break };
                    let env: ClientEnvelope = match serde_json::from_str(line.trim()) {
                        Ok(env) => env,
                        Err(_) => continue,
                    };
                    let req_id = env.req_id.clone();
                    let message = match env.request {
                        ClientRequest::Ping => ServerMessage::Pong,
                        ClientRequest::Rewind {
                            run_id,
                            steps,
                            revert_files,
                        } => {
                            let result = SqliteStore::open(&daemon_dir.join("state.db"))
                                .map_err(|e| e.to_string())
                                .and_then(|store| {
                                    dingo_core::rewind::rewind_run_with_options(
                                        &store,
                                        &run_id,
                                        steps.max(1),
                                        revert_files,
                                    )
                                    .map_err(|e| e.to_string())
                                });
                            match result {
                                Ok(cp) => ServerMessage::Rewound {
                                    run_id,
                                    commit_sha: cp.commit_sha,
                                    label: cp.label,
                                },
                                Err(message) => ServerMessage::Error { message },
                            }
                        }
                        _ => ServerMessage::Error {
                            message: "unsupported request".to_owned(),
                        },
                    };
                    let out = ServerEnvelope {
                        req_id,
                        protocol_version: PROTOCOL_VERSION,
                        schema_version: dingo_core::adapter::EVENT_SCHEMA_VERSION.to_owned(),
                        message,
                    };
                    if writeln!(
                        stream,
                        "{}",
                        serde_json::to_string(&out).expect("serialize")
                    )
                    .is_err()
                    {
                        break;
                    }
                    if stream.flush().is_err() {
                        break;
                    }
                }
            });
        });
    }

    #[test]
    fn api_rewind_revert_files_false_keeps_files_and_true_restores_them() {
        let dir = temp_data_dir("rewind-http");
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).expect("create repo dir");
        git_in(&repo, &["init", "-b", "main"]);
        std::fs::write(repo.join("app.txt"), "initial\n").expect("write app.txt");
        git_in(&repo, &["add", "."]);
        git_in(
            &repo,
            &[
                "-c",
                "user.name=tester",
                "-c",
                "user.email=tester@local",
                "commit",
                "-m",
                "init",
            ],
        );

        let mut run = make_run();
        run.project_root = repo.clone();
        run.worktree_path = Some(repo.clone());
        let store = SqliteStore::open(&dir.join("state.db")).expect("open store");
        store.insert_run(&run).expect("insert run");
        let recorder = dingo_core::rewind::TurnRecorder::start(
            &store,
            &repo,
            &run.id,
            Some(1),
            dingo_core::rewind::Writes::UserCheckout,
        )
        .expect("record the turn");
        std::fs::write(repo.join("app.txt"), "changed\n").expect("modify app.txt");
        drop(recorder);
        store
            .set_session_id(&run.id, "sess-http")
            .expect("set session id");
        store
            .save_conversation_history(&run.id, "hunter", r#"[{"role":"user","content":"hi"}]"#)
            .expect("save conversation history");
        drop(store);

        start_fake_rewind_daemon(&dir);
        let addr = start_server(&dir);
        let host = format!("127.0.0.1:{}", addr.port());
        let origin = format!("http://{host}");
        let rewind_path = format!("/api/runs/{}/rewind", run.id);

        let chat_only = raw_post(
            addr,
            &host,
            Some(&origin),
            &rewind_path,
            r#"{"steps":1,"revert_files":false}"#,
        );
        assert!(
            chat_only.starts_with("HTTP/1.1 200"),
            "chat-only resp: {chat_only}"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("app.txt")).expect("read app.txt"),
            "changed\n",
            "revert_files=false must keep worktree changes"
        );
        let store = SqliteStore::open(&dir.join("state.db")).expect("open store");
        let reloaded = store.get_run(&run.id).expect("get run").expect("exists");
        assert!(reloaded.session_id.is_none());
        assert!(store
            .load_conversation_history(&run.id, "hunter")
            .expect("load conversation")
            .is_none());
        assert_eq!(
            store.list_checkpoints(&run.id).expect("checkpoints").len(),
            1,
            "chat-only rewind keeps checkpoints"
        );
        store
            .set_session_id(&run.id, "sess-http-2")
            .expect("set session id");
        store
            .save_conversation_history(&run.id, "hunter", r#"[{"role":"user","content":"again"}]"#)
            .expect("save conversation history");
        drop(store);

        let with_files = raw_post(
            addr,
            &host,
            Some(&origin),
            &rewind_path,
            r#"{"steps":1,"revert_files":true}"#,
        );
        assert!(
            with_files.starts_with("HTTP/1.1 200"),
            "revert-files resp: {with_files}"
        );
        assert!(with_files.contains("\"ok\":true"), "resp: {with_files}");
        assert_eq!(
            std::fs::read_to_string(repo.join("app.txt"))
                .expect("read app.txt")
                .replace("\r\n", "\n"),
            "initial\n",
            "revert_files=true must restore worktree changes"
        );
        let store = SqliteStore::open(&dir.join("state.db")).expect("open store");
        let reloaded = store.get_run(&run.id).expect("get run").expect("exists");
        assert!(reloaded.session_id.is_none());
        assert!(store
            .list_checkpoints(&run.id)
            .expect("checkpoints")
            .is_empty());
    }

    #[test]
    fn get_on_attachment_routes_is_method_not_allowed() {
        let dir = temp_data_dir("attach-get");
        seed_run(&dir);
        let addr = start_server(&dir);
        let host = format!("127.0.0.1:{}", addr.port());

        for path in ["/api/attachments", "/api/runs/run12345/attachments"] {
            let resp = raw_request(addr, &host, path);
            assert!(resp.starts_with("HTTP/1.1 405"), "{path} resp: {resp}");
        }
    }

    /// The static UI has no browser test harness, so pin the narrow-layout
    /// contract here: overlay breakpoints exist and the initial layout keeps
    /// the chat usable instead of opening both side panels at once.
    #[test]
    fn web_ui_narrow_layouts_keep_the_composer_reachable() {
        assert!(
            INDEX_HTML.contains("@media (max-width: 980px)"),
            "the right pane must switch to an overlay below 980px"
        );
        assert!(
            INDEX_HTML.contains("@media (max-width: 720px)"),
            "the sessions sidebar must switch to an overlay below 720px"
        );
        assert!(
            INDEX_HTML.contains("function layoutInitialPanels"),
            "narrow viewports must start with the side panels collapsed"
        );
        assert!(
            INDEX_HTML.contains("viewportMatches(NARROW_RIGHT)"),
            "the agent map must not auto-open where it covers the chat"
        );
        assert!(
            INDEX_HTML.contains("setPanel('right', false"),
            "opening one overlay panel must close the other"
        );
    }

    /// Accessibility hooks the review asked for: tabs bound to panels, session
    /// rows exposed as tree items, labelled settings, and a focus-trapping modal.
    #[test]
    fn web_ui_exposes_tab_tree_and_dialog_accessibility_hooks() {
        for tab in ["chat", "diff", "checks", "memory"] {
            assert!(
                INDEX_HTML.contains(&format!(r#"aria-controls="pane-{tab}""#)),
                "tab {tab} must name the pane it controls"
            );
            assert!(
                INDEX_HTML.contains(&format!(r#"aria-labelledby="tab-{tab}""#)),
                "pane {tab} must be labelled by its tab"
            );
            assert!(
                INDEX_HTML.contains(&format!(r#"id="pane-{tab}" class="view-pane"#)),
                "pane {tab} must be an explicit tab panel"
            );
        }

        assert!(
            INDEX_HTML.contains(r#"role="tabpanel""#),
            "view panes need the tabpanel role"
        );
        assert!(
            include_str!("../ui/src/SessionList.svelte").contains(r#"role="treeitem""#)
                && include_str!("web/ui.js").contains("treeitem"),
            "session rows need tree item semantics"
        );
        assert!(
            INDEX_HTML.contains("function trapModalFocus"),
            "dialogs must trap Tab and restore focus on close"
        );
        assert!(
            INDEX_HTML.contains(r#"aria-activedescendant"#),
            "the active slash suggestion must be exposed to assistive tech"
        );
        assert!(
            INDEX_HTML.contains(r#"for="perm-mode-select""#)
                && INDEX_HTML.contains(r#"for="accent-select""#),
            "the settings labels must name their selects"
        );
        assert!(
            INDEX_HTML.contains(r#"id="welcome-status""#)
                && INDEX_HTML.contains("function renderWelcomeStatus"),
            "first load must show the bound project and daemon state"
        );
    }

    #[test]
    fn workflow_edits_roundtrip_over_tcp_and_preserve_in_flight_spec() {
        let data = temp_data_dir("workflow-data");
        let project = temp_data_dir("workflow-project");
        let mut original = workflows::builtin_workflows().remove(0);
        original.name = "test-flow".into();
        workflows::create_workflow(&project, false, &original).unwrap();
        let addr = start_server(&data);
        let host = addr.to_string();
        let origin = format!("http://{host}");
        let path = "/api/workflows/test-flow";
        let detail = || {
            json_body(&raw_request(
                addr,
                &host,
                &format!(
                    "{path}?project_root={}",
                    project.display().to_string().replace(' ', "%20")
                ),
            ))
        };
        let post = |action: &str, body: &serde_json::Value| {
            raw_post(
                addr,
                &host,
                Some(&origin),
                &format!("{path}/{action}"),
                &body.to_string(),
            )
        };
        let before = detail();
        assert_eq!(before["source"], "project");
        assert_eq!(before["spec"], serde_json::json!(original));
        let mut edit = serde_json::json!({
            "project_root": project, "expected_revision": before["revision"], "spec": original
        });
        edit["spec"]["steps"][0]["depends_on"] = serde_json::json!(["implement"]);
        assert!(post("save", &edit).starts_with("HTTP/1.1 400"));
        assert_eq!(detail(), before);
        edit["spec"]["steps"][0]["depends_on"] = serde_json::json!([]);
        edit["spec"]["steps"][0]["provider"] = "codex".into();
        edit["spec"]["steps"][0]["prompt_template"] = "Plan {task}".into();
        let blocked = raw_post(
            addr,
            &host,
            Some("https://example.org"),
            &format!("{path}/save"),
            &edit.to_string(),
        );
        assert!(blocked.starts_with("HTTP/1.1 403"));
        let saved = post("save", &edit);
        assert!(saved.starts_with("HTTP/1.1 200"), "{saved}");
        let after = json_body(&saved);
        assert_eq!(detail(), after);
        assert_eq!(after["spec"], edit["spec"]);
        assert!(post("save", &edit).starts_with("HTTP/1.1 409 Conflict"));
        let loaded = workflows::load_workflow(&project, "test-flow").unwrap();
        assert_eq!(loaded.steps[0].provider, Some(ProviderId::CODEX));
        assert_eq!(after["versions"].as_array().unwrap().len(), 1);
        let mut revert = serde_json::json!({
            "project_root": project, "expected_revision": before["revision"], "version": after["versions"][0]["id"]
        });
        assert!(post("revert", &revert).starts_with("HTTP/1.1 409"));
        revert["expected_revision"] = after["revision"].clone();
        let restored = json_body(&post("revert", &revert));
        assert_eq!(restored["versions"].as_array().unwrap().len(), 2);
        assert_eq!(
            workflows::load_workflow(&project, "test-flow").unwrap(),
            original
        );
        assert_eq!(loaded.steps[0].prompt_template, "Plan {task}");
    }

    #[test]
    fn workflow_api_creates_and_restores_a_project_copy() {
        let data = temp_data_dir("template-history");
        let root = temp_data_dir("template-project");
        let query = format!(
            "project_root={}",
            root.display().to_string().replace(' ', "%20")
        );
        let (status, detail) = api_workflow_detail(&data, "plan-build", &query);
        assert_eq!(status, 200, "{detail}");
        let current: serde_json::Value = serde_json::from_str(&detail).unwrap();
        let mut body = serde_json::json!({
            "project_root": root, "expected_revision": current["revision"], "spec": current["spec"]
        });
        body["spec"]["description"] = "Project release".into();
        let save = |body: &serde_json::Value| {
            api_edit_workflow(&data, "plan-build", WorkflowAction::Save, &body.to_string())
        };
        assert_eq!(save(&body).0, 409);
        body["copy_to_project"] = true.into();
        let (status, saved) = save(&body);
        assert_eq!(status, 200, "{saved}");
        let copy: serde_json::Value = serde_json::from_str(&saved).unwrap();
        assert_eq!(copy["source"], "project");
        assert_eq!(copy["spec"], body["spec"]);
        assert_eq!(save(&body).0, 409);
        let request = serde_json::json!({
            "project_root": root, "expected_revision": copy["revision"],
            "version": copy["versions"][0]["id"]
        });
        let (status, restored) = api_edit_workflow(
            &data,
            "plan-build",
            WorkflowAction::Revert,
            &request.to_string(),
        );
        assert_eq!(status, 200, "{restored}");
        let restored: serde_json::Value = serde_json::from_str(&restored).unwrap();
        assert_eq!(restored["spec"], current["spec"]);
        assert_eq!(restored["versions"][0]["description"], "Project release");
    }

    #[test]
    fn workflow_save_requires_project_revision_and_matching_name() {
        let data = temp_data_dir("workflow-invalid");
        let mut spec = workflows::builtin_workflows().remove(0);
        spec.name = "other".into();
        for body in [
            serde_json::json!({"spec":spec, "expected_revision":"abc"}),
            serde_json::json!({"spec":spec, "project_root":data}),
            serde_json::json!({"spec":spec, "project_root":data, "expected_revision":"abc"}),
        ] {
            let (status, _) =
                api_edit_workflow(&data, "example", WorkflowAction::Save, &body.to_string());
            assert_eq!(status, 400);
        }
        assert!(!data.join(".dingo").exists());
    }

    #[test]
    fn api_skills_roundtrip_over_tcp() {
        let data = temp_data_dir("skills-data");
        let proj = temp_data_dir("skills-proj");
        let skill_dir = proj.join(".dingo/skills/custom-craft");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: custom-craft\ndescription: \"Project craft rules\"\n---\nUse crisp layout.",
        )
        .unwrap();

        let addr = start_server(&data);
        let host = format!("127.0.0.1:{}", addr.port());
        let origin = format!("http://{host}");
        let q = format!(
            "/api/skills?project_root={}",
            proj.display().to_string().replace(' ', "%20")
        );
        let res = raw_request(addr, &host, &q);
        assert!(res.starts_with("HTTP/1.1 200 OK"), "{res}");
        let body: serde_json::Value =
            serde_json::from_str(res.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert!(body["skills"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["name"] == "custom-craft" && s["scope"] == "project"));

        let post_body = serde_json::json!({
            "project_root": proj.display().to_string(),
            "pinned": ["custom-craft"],
            "disabled": []
        })
        .to_string();
        let saved = raw_post(addr, &host, Some(&origin), "/api/skills", &post_body);
        assert!(saved.starts_with("HTTP/1.1 200 OK"), "{saved}");
        let saved_json: serde_json::Value =
            serde_json::from_str(saved.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(saved_json["pinned"], serde_json::json!(["custom-craft"]));
        assert!(saved_json["prompt_preview"]
            .as_str()
            .unwrap()
            .contains("Priority skills for this project"));
        assert!(saved_json["prompt_preview"]
            .as_str()
            .unwrap()
            .contains("custom-craft"));
    }

    fn seed_project_skill(proj: &Path, root_dir: &str, dir: &str, name: &str) -> PathBuf {
        let skill_dir = proj.join(root_dir).join("skills").join(dir);
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: \"Test skill\"\n---\nBody."),
        )
        .unwrap();
        skill_dir
    }

    #[test]
    fn api_delete_skill_removes_project_skill_and_cleans_preferences() {
        let data = temp_data_dir("skill-delete-data");
        let proj = temp_data_dir("skill-delete-proj");
        let pinned_dir = seed_project_skill(&proj, ".dingo", "custom-craft", "custom-craft");
        let expected_deleted_path = pinned_dir.canonicalize().unwrap().display().to_string();
        let disabled_dir = seed_project_skill(&proj, ".agents", "hidden-craft", "hidden-craft");
        save_project_skill_preferences(
            &data,
            &proj,
            &SkillPreferences {
                pinned: vec!["CUSTOM-CRAFT".to_owned(), "other".to_owned()],
                disabled: vec!["hidden-craft".to_owned()],
            },
        )
        .unwrap();

        let addr = start_server(&data);
        let host = format!("127.0.0.1:{}", addr.port());
        let origin = format!("http://{host}");

        let deleted = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/skills/delete",
            &serde_json::json!({
                "project_root": proj.display().to_string(),
                "name": "Custom-Craft",
            })
            .to_string(),
        );
        assert!(deleted.starts_with("HTTP/1.1 200 OK"), "{deleted}");
        let deleted_json = json_body(&deleted);
        assert_eq!(deleted_json["ok"], true);
        assert_eq!(deleted_json["deleted"], "custom-craft");
        assert_eq!(
            deleted_json["path"].as_str(),
            Some(expected_deleted_path.as_str())
        );
        assert_eq!(deleted_json["project_root"], proj.display().to_string());
        assert!(!pinned_dir.exists());
        assert!(disabled_dir.join("SKILL.md").exists());
        let skills = deleted_json["skills"].as_array().unwrap();
        assert!(skills.iter().all(|s| s["name"] != "custom-craft"));
        assert!(skills.iter().any(|s| s["name"] == "hidden-craft"));
        let prefs = load_project_skill_preferences(Some(&data), &proj);
        assert_eq!(prefs.pinned, vec!["other".to_owned()]);
        assert_eq!(prefs.disabled, vec!["hidden-craft".to_owned()]);
        assert_eq!(deleted_json["pinned"], serde_json::json!(["other"]));

        let deleted_disabled = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/skills/delete",
            &serde_json::json!({
                "project_root": proj.display().to_string(),
                "name": "hidden-craft",
            })
            .to_string(),
        );
        assert!(
            deleted_disabled.starts_with("HTTP/1.1 200 OK"),
            "{deleted_disabled}"
        );
        assert!(!disabled_dir.exists());
        let prefs = load_project_skill_preferences(Some(&data), &proj);
        assert!(prefs.disabled.is_empty());
        assert!(json_body(&deleted_disabled)["disabled"]
            .as_array()
            .unwrap()
            .is_empty());

        let missing = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/skills/delete",
            &serde_json::json!({
                "project_root": proj.display().to_string(),
                "name": "no-such-skill",
            })
            .to_string(),
        );
        assert!(missing.starts_with("HTTP/1.1 404"), "{missing}");

        let blank_name = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/skills/delete",
            &serde_json::json!({
                "project_root": proj.display().to_string(),
                "name": "  ",
            })
            .to_string(),
        );
        assert!(blank_name.starts_with("HTTP/1.1 400"), "{blank_name}");

        let bad_root = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/skills/delete",
            &serde_json::json!({
                "project_root": "/definitely/not/a/directory",
                "name": "custom-craft",
            })
            .to_string(),
        );
        assert!(bad_root.starts_with("HTTP/1.1 400"), "{bad_root}");
    }

    #[cfg(unix)]
    #[test]
    fn api_delete_skill_refuses_global_symlink_and_outside_paths() {
        let data = temp_data_dir("skill-delete-safety-data");
        let proj = temp_data_dir("skill-delete-safety-proj");
        let outside = temp_data_dir("skill-delete-safety-outside");
        let outside_skill =
            seed_project_skill(&outside, ".dingo", "outside-craft", "outside-craft");
        let link_parent = proj.join(".dingo/skills");
        std::fs::create_dir_all(&link_parent).unwrap();
        std::os::unix::fs::symlink(&outside_skill, link_parent.join("escape")).unwrap();

        let addr = start_server(&data);
        let host = format!("127.0.0.1:{}", addr.port());
        let origin = format!("http://{host}");
        let escaped = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/skills/delete",
            &serde_json::json!({
                "project_root": proj.display().to_string(),
                "name": "outside-craft",
            })
            .to_string(),
        );
        assert!(escaped.starts_with("HTTP/1.1 403"), "{escaped}");
        assert!(outside_skill.join("SKILL.md").exists());
        assert!(link_parent.join("escape").symlink_metadata().is_ok());

        let global_skill = seed_project_skill(&outside, ".agents", "global-craft", "global-craft");
        let err = resolve_deletable_skill_dir(&proj, &global_skill.join("SKILL.md")).unwrap_err();
        assert_eq!(err.0, 403);
        assert!(global_skill.join("SKILL.md").exists());

        let traversal = proj.join(".dingo/skills/../../outside-craft/SKILL.md");
        let err = resolve_deletable_skill_dir(&proj, &traversal).unwrap_err();
        assert_eq!(err.0, 403);
        assert!(outside_skill.join("SKILL.md").exists());
    }

    fn candidate_record(
        id: &str,
        slug: &str,
        detail: Option<&str>,
    ) -> dingo_core::skill_learning::SkillCandidate {
        dingo_core::skill_learning::SkillCandidate {
            id: id.to_owned(),
            slug: slug.to_owned(),
            title: "Write tests".to_owned(),
            one_line_description: "A reusable workflow for tests.".to_owned(),
            source_run_ids: vec!["run-a".to_owned()],
            confidence: 0.82,
            created_at_ms: 1_234,
            status: dingo_core::skill_learning::SkillCandidateStatus::Pending,
            detail: detail.map(str::to_owned),
        }
    }

    #[test]
    fn api_skill_candidates_list_approve_reject_and_traversal() {
        let data = temp_data_dir("skill-cand-data");
        let proj = temp_data_dir("skill-cand-proj");
        let candidates = vec![
            candidate_record("cand-1", "write-tests", None),
            candidate_record(
                "cand-2",
                "custom-detail",
                Some("## Steps\n\n1. Custom body"),
            ),
            candidate_record("cand-3", "../escape", None),
            candidate_record("cand-4", "reject-me", None),
        ];
        save_skill_candidates(&data, &proj, &candidates).expect("seed candidates");

        let addr = start_server(&data);
        let host = format!("127.0.0.1:{}", addr.port());
        let origin = format!("http://{host}");
        let encoded_proj = proj.display().to_string().replace(' ', "%20");

        let listed = raw_request(
            addr,
            &host,
            &format!("/api/skills/candidates?project_root={encoded_proj}"),
        );
        assert!(listed.starts_with("HTTP/1.1 200 OK"), "{listed}");
        let list_json = json_body(&listed);
        let items = list_json["candidates"].as_array().expect("candidates");
        assert_eq!(items.len(), 4);
        let first = items
            .iter()
            .find(|item| item["id"] == "cand-1")
            .expect("first candidate");
        assert_eq!(first["slug"], "write-tests");
        assert_eq!(first["title"], "Write tests");
        assert_eq!(
            first["one_line_description"],
            "A reusable workflow for tests."
        );
        assert_eq!(first["source_run_ids"], serde_json::json!(["run-a"]));
        assert!((first["confidence"].as_f64().unwrap() - 0.82).abs() < 1e-6);
        let preview = first["draft_markdown"].as_str().expect("draft");
        assert!(
            preview.starts_with(
                "---\nname: write-tests\ndescription: \"A reusable workflow for tests.\"\n---\n\n"
            ),
            "{preview}"
        );
        assert!(preview.contains("- run `run-a`"), "{preview}");
        assert_eq!(first["preview"].as_str(), Some(preview));
        let custom = items
            .iter()
            .find(|item| item["id"] == "cand-2")
            .expect("custom candidate");
        let custom_draft = custom["draft_markdown"].as_str().expect("custom draft");
        assert!(custom_draft.contains("1. Custom body"), "{custom_draft}");
        assert!(custom_draft.starts_with("---\nname: custom-detail\n"));

        // Traversal slugs are rejected before creating any directory.
        let traversal_body = serde_json::json!({
            "id": "cand-3",
            "project_root": proj.display().to_string(),
        })
        .to_string();
        let traversal = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/skills/candidates/approve",
            &traversal_body,
        );
        assert!(traversal.starts_with("HTTP/1.1 400"), "{traversal}");
        assert!(!proj.join(".dingo").exists());

        // Cross-origin mutation follows the standard Host/Origin protection.
        let cross_origin = raw_post(
            addr,
            &host,
            Some("http://evil.example"),
            "/api/skills/candidates/approve",
            &serde_json::json!({
                "id": "cand-1",
                "project_root": proj.display().to_string(),
            })
            .to_string(),
        );
        assert!(cross_origin.starts_with("HTTP/1.1 403"), "{cross_origin}");
        assert!(!proj.join(".dingo/skills/write-tests/SKILL.md").exists());

        let approve_body = serde_json::json!({
            "id": "cand-1",
            "project_root": proj.display().to_string(),
        })
        .to_string();
        let approved = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/skills/candidates/approve",
            &approve_body,
        );
        assert!(approved.starts_with("HTTP/1.1 200 OK"), "{approved}");
        let approved_json = json_body(&approved);
        assert_eq!(approved_json["ok"], true);
        assert_eq!(approved_json["slug"], "write-tests");
        assert_eq!(approved_json["candidates"].as_array().unwrap().len(), 3);
        let written = std::fs::read_to_string(proj.join(".dingo/skills/write-tests/SKILL.md"))
            .expect("SKILL.md written");
        assert!(
            written.starts_with(
                "---\nname: write-tests\ndescription: \"A reusable workflow for tests.\"\n---\n\n"
            ),
            "{written}"
        );
        assert!(written.contains("- run `run-a`"), "{written}");

        let detail_approved = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/skills/candidates/approve",
            &serde_json::json!({
                "id": "cand-2",
                "project_root": proj.display().to_string(),
            })
            .to_string(),
        );
        assert!(
            detail_approved.starts_with("HTTP/1.1 200 OK"),
            "{detail_approved}"
        );
        let detail_file =
            std::fs::read_to_string(proj.join(".dingo/skills/custom-detail/SKILL.md")).unwrap();
        assert!(detail_file.contains("1. Custom body"), "{detail_file}");
        assert_eq!(detail_file.matches("---").count(), 2, "{detail_file}");

        let rejected = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/skills/candidates/reject",
            &serde_json::json!({
                "id": "cand-4",
                "project_root": proj.display().to_string(),
            })
            .to_string(),
        );
        assert!(rejected.starts_with("HTTP/1.1 200 OK"), "{rejected}");
        let rejected_json = json_body(&rejected);
        assert_eq!(rejected_json["ok"], true);
        assert_eq!(rejected_json["id"], "cand-4");
        assert!(!proj.join(".dingo/skills/reject-me").exists());
        let remaining: Vec<String> = rejected_json["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(remaining, vec!["cand-3".to_owned()]);

        let missing = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/skills/candidates/approve",
            &serde_json::json!({
                "id": "cand-missing",
                "project_root": proj.display().to_string(),
            })
            .to_string(),
        );
        assert!(missing.starts_with("HTTP/1.1 404"), "{missing}");
    }

    #[test]
    fn api_skill_explore_starts_background_scan_safely() {
        let data = temp_data_dir("skill-explore-data");
        let proj = temp_data_dir("skill-explore-proj");
        let addr = start_server(&data);
        let host = format!("127.0.0.1:{}", addr.port());
        let origin = format!("http://{host}");

        let started = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/skills/explore",
            &serde_json::json!({ "project_root": proj.display().to_string() }).to_string(),
        );
        assert!(started.starts_with("HTTP/1.1 200 OK"), "{started}");
        let started_json = json_body(&started);
        assert_eq!(started_json["ok"], true);
        assert_eq!(started_json["started"], true);
        assert_eq!(started_json["status"], "started");

        let bad = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/skills/explore",
            r#"{"project_root":"/definitely/not/a/directory"}"#,
        );
        assert!(bad.starts_with("HTTP/1.1 400"), "{bad}");

        // No eligible runs is fine: the background pass leaves no candidates and no error status.
        std::thread::sleep(std::time::Duration::from_millis(150));
        let listed = raw_request(
            addr,
            &host,
            &format!(
                "/api/skills/candidates?project_root={}",
                proj.display().to_string().replace(' ', "%20")
            ),
        );
        assert!(listed.starts_with("HTTP/1.1 200 OK"), "{listed}");
        assert!(json_body(&listed)["candidates"]
            .as_array()
            .unwrap()
            .is_empty());
    }

    #[test]
    fn duplicate_host_or_origin_headers_are_rejected() {
        let dup_host = "GET / HTTP/1.1\r\nHost: 127.0.0.1:7878\r\nHost: evil.example\r\n\r\n";
        assert!(parse_request_head(dup_host).is_none());

        let dup_origin =
            "POST /api/runs HTTP/1.1\r\nHost: 127.0.0.1:7878\r\nOrigin: http://evil.example\r\nOrigin: http://127.0.0.1:7878\r\n\r\n";
        assert!(parse_request_head(dup_origin).is_none());
    }

    #[test]
    fn truncate_diff_utf8_preserves_boundaries_and_adds_marker() {
        let sample = "diff --git a/a b/a\n+hello\n+world\n";
        assert_eq!(truncate_diff_utf8(sample.to_owned(), 100), sample);
        let cut = truncate_diff_utf8(sample.to_owned(), 22);
        assert!(cut.starts_with("diff --git a/a b/a\n"));
        assert!(cut.contains("[diff truncated: showing"));
    }

    #[test]
    fn run_workflow_graph_endpoint_returns_parallel_dependencies_and_timings() {
        let tmp = std::env::temp_dir().join(format!(
            "dingo-web-wf-graph-{}-{}",
            std::process::id(),
            dingo_core::clock::now_ms()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let store = dingo_core::store::SqliteStore::open(&tmp.join("state.db")).unwrap();
        let steps = vec![
            dingo_core::store::NewWorkflowStep {
                step_id: "plan".into(),
                role: "scout".into(),
                depends_on: vec![],
                wave: 0,
                ord: 0,
            },
            dingo_core::store::NewWorkflowStep {
                step_id: "audit_a".into(),
                role: "watchdog".into(),
                depends_on: vec!["plan".into()],
                wave: 1,
                ord: 1,
            },
            dingo_core::store::NewWorkflowStep {
                step_id: "audit_b".into(),
                role: "watchdog".into(),
                depends_on: vec!["plan".into()],
                wave: 1,
                ord: 2,
            },
            dingo_core::store::NewWorkflowStep {
                step_id: "merge".into(),
                role: "hunter".into(),
                depends_on: vec!["audit_a".into(), "audit_b".into()],
                wave: 2,
                ord: 3,
            },
        ];
        store
            .create_workflow_run(
                "wf-live",
                "council",
                "Review auth",
                &tmp,
                Some("root-1"),
                &steps,
                10_000,
            )
            .unwrap();
        store
            .mark_workflow_step_started("wf-live", "plan", Some("run-plan"), 10_200)
            .unwrap();
        store
            .mark_workflow_step_finished(
                "wf-live",
                "plan",
                Some("run-plan"),
                "completed",
                12_200,
                None,
            )
            .unwrap();
        store
            .mark_workflow_step_started("wf-live", "audit_a", Some("run-a"), 12_500)
            .unwrap();

        let body = api_run_workflow_graph(&tmp, "root-1");
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["workflow"]["workflow_name"], "council");
        let out_steps = parsed["workflow"]["steps"].as_array().unwrap();
        assert_eq!(out_steps.len(), 4);
        assert_eq!(out_steps[0]["wait_ms"], 200);
        assert_eq!(out_steps[0]["run_ms"], 2_000);
        assert_eq!(out_steps[1]["wait_ms"], 2_500);
        assert_eq!(
            out_steps[3]["depends_on"],
            serde_json::json!(["audit_a", "audit_b"])
        );

        // Two at once: the map offers both, the newest first.
        store
            .create_workflow_run(
                "wf-second",
                "review-panel",
                "Review the fix",
                &tmp,
                Some("root-1"),
                &steps,
                20_000,
            )
            .unwrap();
        let both: serde_json::Value =
            serde_json::from_str(&api_run_workflow_graph(&tmp, "root-1")).unwrap();
        assert_eq!(both["workflow"]["id"], "wf-second");
        assert_eq!(both["workflows"][0]["id"], "wf-second");
        assert_eq!(both["workflows"][1]["id"], "wf-live");
        assert_eq!(both["workflows"][1]["steps"][0]["run_ms"], 2_000);

        let missing: serde_json::Value =
            serde_json::from_str(&api_run_workflow_graph(&tmp, "no-such-run")).unwrap();
        assert!(missing["workflow"].is_null());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn api_memory_inspector_update_delete_and_source_over_tcp() {
        let dir = temp_data_dir("mem-inspector");
        let addr = start_server(&dir);
        let host = format!("127.0.0.1:{}", addr.port());
        let origin = format!("http://{host}");

        let add_body = serde_json::json!({
            "project_root": "/tmp/mem-insp",
            "kind": "gotcha",
            "title": "Initial title",
            "body": "Initial body",
            "tags": ["auth"],
            "files": ["src/auth.rs"],
            "pinned": false
        })
        .to_string();
        let created = raw_post(addr, &host, Some(&origin), "/api/memory", &add_body);
        assert!(created.starts_with("HTTP/1.1 201"), "{created}");
        let created_json: serde_json::Value =
            serde_json::from_str(created.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        let id = created_json["memory"]["id"].as_i64().unwrap();

        let detail = raw_request(addr, &host, &format!("/api/memory/{id}"));
        assert!(detail.starts_with("HTTP/1.1 200 OK"), "{detail}");
        let detail_json: serde_json::Value =
            serde_json::from_str(detail.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(detail_json["memory"]["title"], "Initial title");
        assert!(detail_json["memory"]["source_run"].is_null());

        let upd_body = serde_json::json!({
            "kind": "decision",
            "title": "Updated title",
            "body": "Updated body",
            "tags": ["auth", "verified"],
            "files": ["src/auth.rs"],
            "pinned": true
        })
        .to_string();
        let updated = raw_post(
            addr,
            &host,
            Some(&origin),
            &format!("/api/memory/{id}/update"),
            &upd_body,
        );
        assert!(updated.starts_with("HTTP/1.1 200 OK"), "{updated}");
        let upd_json: serde_json::Value =
            serde_json::from_str(updated.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(upd_json["memory"]["title"], "Updated title");
        assert_eq!(upd_json["memory"]["pinned"], true);

        let deleted = raw_post(
            addr,
            &host,
            Some(&origin),
            &format!("/api/memory/{id}/delete"),
            "{}",
        );
        assert!(deleted.starts_with("HTTP/1.1 200 OK"), "{deleted}");

        let gone = raw_request(addr, &host, &format!("/api/memory/{id}"));
        assert!(gone.starts_with("HTTP/1.1 404"), "{gone}");
    }

    #[test]
    fn api_skills_recommend_over_tcp() {
        let data = temp_data_dir("skills-rec-data");
        let proj = temp_data_dir("skills-rec-proj");
        let skill_dir = proj.join(".dingo/skills/auth-debugger");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: auth-debugger\ndescription: Systematic debugging for login and token auth bugs.\n---\n# Body\n",
        )
        .unwrap();

        let addr = start_server(&data);
        let host = format!("127.0.0.1:{}", addr.port());
        let origin = format!("http://{host}");
        let req_body = serde_json::json!({
            "project_root": proj.display().to_string(),
            "task": "login auth hata ayiklama",
            "limit": 5
        })
        .to_string();
        let res = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/skills/recommend",
            &req_body,
        );
        assert!(res.starts_with("HTTP/1.1 200 OK"), "{res}");
        let body: serde_json::Value =
            serde_json::from_str(res.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        let recs = body["recommendations"].as_array().unwrap();
        assert!(
            recs.iter()
                .any(|r| r["name"] == "auth-debugger"
                    && !r["reasons"].as_array().unwrap().is_empty()),
            "expected auth-debugger recommendation with reasons, got {recs:?}"
        );
    }

    #[test]
    fn api_maintenance_status_config_and_run_over_tcp() {
        let data = temp_data_dir("maint-data");
        let proj = temp_data_dir("maint-proj");
        std::fs::write(proj.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();

        let addr = start_server(&data);
        let host = format!("127.0.0.1:{}", addr.port());
        let origin = format!("http://{host}");

        let status_res = raw_request(
            addr,
            &host,
            &format!(
                "/api/maintenance?project_root={}",
                proj.display().to_string().replace(' ', "%20")
            ),
        );
        assert!(status_res.starts_with("HTTP/1.1 200 OK"), "{status_res}");
        let status_json: serde_json::Value =
            serde_json::from_str(status_res.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert!(!status_json["items"].as_array().unwrap().is_empty());

        let bad_cfg = serde_json::json!({
            "project_root": proj.display().to_string(),
            "checks": [{
                "id": "bad",
                "name": "Bad cron",
                "category": "quality",
                "command": "echo hi",
                "schedule": "not a cron",
                "enabled": true,
                "description": "invalid"
            }]
        })
        .to_string();
        let bad_res = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/maintenance/config",
            &bad_cfg,
        );
        assert!(bad_res.starts_with("HTTP/1.1 400"), "{bad_res}");

        let good_cfg = serde_json::json!({
            "project_root": proj.display().to_string(),
            "checks": [{
                "id": "smoke",
                "name": "Smoke check",
                "category": "tests",
                "command": "echo maintenance-ok",
                "schedule": "0 3 * * *",
                "enabled": true,
                "description": "Fast smoke test"
            }]
        })
        .to_string();
        let save_res = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/maintenance/config",
            &good_cfg,
        );
        assert!(save_res.starts_with("HTTP/1.1 200 OK"), "{save_res}");

        let run_body = serde_json::json!({
            "project_root": proj.display().to_string(),
            "check_id": "smoke"
        })
        .to_string();
        let run = || {
            raw_post(
                addr,
                &host,
                Some(&origin),
                "/api/maintenance/run",
                &run_body,
            )
        };
        // Any local process can call this API, so saving must not approve the commands.
        let unapproved = run();
        assert!(unapproved.starts_with("HTTP/1.1 500"), "{unapproved}");
        assert!(unapproved.contains("is not approved"), "{unapproved}");
        dingo_core::trust::approve_project_file(
            &data,
            dingo_core::trust::TrustKind::Maintenance,
            &proj,
            None,
            1,
        )
        .expect("approve checks");
        let run_res = run();
        assert!(run_res.starts_with("HTTP/1.1 200 OK"), "{run_res}");
        let run_json: serde_json::Value =
            serde_json::from_str(run_res.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(run_json["ok"], true);
        assert_eq!(run_json["results"][0]["passed"], true);
        assert!(run_json["results"][0]["output_tail"]
            .as_str()
            .unwrap()
            .contains("maintenance-ok"));
    }

    #[test]
    fn api_costs_and_performance_over_tcp() {
        let dir = temp_data_dir("costs-perf");
        let store = SqliteStore::open(&dir.join("state.db")).expect("open store");

        let mut run_a = make_run();
        run_a.id = "costruna12345678".to_owned();
        run_a.project_root = PathBuf::from("/tmp/proj-alpha");
        run_a.prompt = "Fix bug in parser".to_owned();
        run_a.provider = ProviderId::CLAUDE;
        run_a.status = RunStatus::Completed;
        run_a.input_tokens = 2_000;
        run_a.output_tokens = 1_000;
        run_a.created_at_ms = 1_000;
        run_a.updated_at_ms = 11_000;
        store.insert_run(&run_a).expect("insert run_a");

        let mut run_b = make_run();
        run_b.id = "costrunb12345678".to_owned();
        run_b.project_root = PathBuf::from("/tmp/proj-beta");
        run_b.prompt = "Implement feature X".to_owned();
        run_b.provider = ProviderId::CODEX;
        run_b.status = RunStatus::Failed;
        run_b.input_tokens = 5_000;
        run_b.output_tokens = 2_500;
        run_b.created_at_ms = 2_000;
        run_b.updated_at_ms = 32_000;
        store.insert_run(&run_b).expect("insert run_b");
        drop(store);

        let addr = start_server(&dir);
        let host = format!("127.0.0.1:{}", addr.port());

        let costs_all = raw_request(addr, &host, "/api/costs");
        assert!(costs_all.starts_with("HTTP/1.1 200 OK"), "{costs_all}");
        let costs_all_json = json_body(&costs_all);
        assert_eq!(costs_all_json["total_runs"], 2);
        assert_eq!(costs_all_json["total_input_tokens"], 7_000);
        assert_eq!(costs_all_json["total_output_tokens"], 3_500);
        assert!(costs_all_json["total_estimated_usd"].as_f64().unwrap() > 0.0);

        let costs_alpha = raw_request(addr, &host, "/api/costs?project_root=/tmp/proj-alpha");
        assert!(costs_alpha.starts_with("HTTP/1.1 200 OK"), "{costs_alpha}");
        let costs_alpha_json = json_body(&costs_alpha);
        assert_eq!(costs_alpha_json["total_runs"], 1);
        assert_eq!(costs_alpha_json["total_input_tokens"], 2_000);

        let perf_all = raw_request(addr, &host, "/api/performance");
        assert!(perf_all.starts_with("HTTP/1.1 200 OK"), "{perf_all}");
        let perf_all_json = json_body(&perf_all);
        assert_eq!(perf_all_json["total_runs"], 2);
        assert_eq!(perf_all_json["by_agent"].as_array().unwrap().len(), 2);

        let perf_beta = raw_request(addr, &host, "/api/performance?project_root=/tmp/proj-beta");
        assert!(perf_beta.starts_with("HTTP/1.1 200 OK"), "{perf_beta}");
        let perf_beta_json = json_body(&perf_beta);
        assert_eq!(perf_beta_json["total_runs"], 1);
        assert_eq!(perf_beta_json["by_agent"][0]["failed_runs"], 1);
    }

    #[test]
    fn api_diff_review_get_and_post_round_trip_over_tcp() {
        let dir = temp_data_dir("diff-review-data");
        let repo = temp_data_dir("diff-review-repo");

        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(&repo)
                .output()
                .expect("run git");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Dingo Test"]);
        std::fs::write(repo.join("notes.txt"), "line1\nline2\n").unwrap();
        git(&["add", "notes.txt"]);
        git(&["commit", "-m", "initial"]);
        git(&["checkout", "-b", "feat"]);
        std::fs::write(repo.join("notes.txt"), "line1\nline2-updated\nline3\n").unwrap();
        git(&["add", "notes.txt"]);
        git(&["commit", "-m", "update notes"]);

        let store = SqliteStore::open(&dir.join("state.db")).expect("open store");
        let mut run = make_run();
        run.id = "diffrev123456789".to_owned();
        run.project_root = repo.clone();
        run.base_branch = Some("main".to_owned());
        run.branch_name = Some("feat".to_owned());
        store.insert_run(&run).expect("insert run");
        drop(store);

        let addr = start_server(&dir);
        let host = format!("127.0.0.1:{}", addr.port());
        let origin = format!("http://{host}");
        let path = format!("/api/runs/{}/diff-review", run.id);

        let get_initial = raw_request(addr, &host, &path);
        assert!(get_initial.starts_with("HTTP/1.1 200 OK"), "{get_initial}");
        let initial_json = json_body(&get_initial);
        assert_eq!(initial_json["files"].as_array().unwrap().len(), 1);
        assert_eq!(initial_json["files"][0]["path"], "notes.txt");
        let hunk_id = initial_json["files"][0]["hunks"][0]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(initial_json["summary"]["total_files"], 1);
        assert_eq!(initial_json["summary"]["total_hunks"], 1);
        assert_eq!(initial_json["summary"]["pending_hunks"], 1);
        assert_eq!(initial_json["summary"]["ready_to_merge"], false);

        let approve_hunk = serde_json::json!({
            "hunk_id": hunk_id,
            "decision": "approved",
            "comment": "looks clean"
        })
        .to_string();
        let post_hunk = raw_post(addr, &host, Some(&origin), &path, &approve_hunk);
        assert!(post_hunk.starts_with("HTTP/1.1 200 OK"), "{post_hunk}");
        let post_hunk_json = json_body(&post_hunk);
        assert_eq!(
            post_hunk_json["state"]["hunk_decisions"][&hunk_id],
            "approved"
        );
        assert_eq!(post_hunk_json["state"]["comments"][&hunk_id], "looks clean");
        assert!(post_hunk_json["state"]["updated_at_ms"].as_i64().unwrap() > 0);
        assert_eq!(post_hunk_json["summary"]["approved_hunks"], 1);
        assert_eq!(post_hunk_json["summary"]["ready_to_merge"], true);

        let get_persisted = raw_request(addr, &host, &path);
        assert!(
            get_persisted.starts_with("HTTP/1.1 200 OK"),
            "{get_persisted}"
        );
        let persisted_json = json_body(&get_persisted);
        assert_eq!(
            persisted_json["state"]["hunk_decisions"][&hunk_id],
            "approved"
        );
        assert_eq!(persisted_json["summary"]["ready_to_merge"], true);

        let clear_hunk = serde_json::json!({
            "hunk_id": hunk_id,
            "clear": true
        })
        .to_string();
        let cleared = raw_post(addr, &host, Some(&origin), &path, &clear_hunk);
        assert!(cleared.starts_with("HTTP/1.1 200 OK"), "{cleared}");
        let cleared_json = json_body(&cleared);
        assert_eq!(cleared_json["summary"]["pending_hunks"], 1);
        assert_eq!(cleared_json["summary"]["ready_to_merge"], false);

        let approve_file = serde_json::json!({
            "file_path": "notes.txt",
            "decision": "approved",
            "comment": "file approved"
        })
        .to_string();
        let post_file = raw_post(addr, &host, Some(&origin), &path, &approve_file);
        assert!(post_file.starts_with("HTTP/1.1 200 OK"), "{post_file}");
        let post_file_json = json_body(&post_file);
        // Kept for each part, so that a change to one leaves the others decided.
        assert_eq!(
            post_file_json["state"]["hunk_decisions"][&hunk_id],
            "approved"
        );
        assert_eq!(
            post_file_json["state"]["comments"]["notes.txt"],
            "file approved"
        );
        assert_eq!(post_file_json["summary"]["ready_to_merge"], true);

        let bad_id_resp = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/runs/bad!id/diff-review",
            "{}",
        );
        assert!(
            bad_id_resp.starts_with("HTTP/1.1 400"),
            "expected 400 for invalid run_id: {bad_id_resp}"
        );

        let bad_json_resp = raw_post(addr, &host, Some(&origin), &path, "{not-valid-json");
        assert!(
            bad_json_resp.starts_with("HTTP/1.1 400"),
            "expected 400 for bad JSON: {bad_json_resp}"
        );
    }

    #[test]
    fn api_retrospective_get_and_save_over_tcp() {
        let dir = temp_data_dir("retrospective");
        let store = SqliteStore::open(&dir.join("state.db")).expect("open store");
        let mut run = make_run();
        run.id = "retro123456789ab".to_owned();
        run.project_root = PathBuf::from("/tmp/retro-proj");
        run.status = RunStatus::Failed;
        run.error = Some("cargo test failed on auth module".to_owned());
        store.insert_run(&run).expect("insert run");
        store
            .append_event(
                &run.id,
                1,
                "hunter",
                &AgentEvent::ToolResult {
                    name: "bash".to_owned(),
                    output: "exit code 101: test failed".to_owned(),
                    is_error: true,
                },
            )
            .expect("append event");
        drop(store);

        let addr = start_server(&dir);
        let host = format!("127.0.0.1:{}", addr.port());
        let origin = format!("http://{host}");

        let missing = raw_request(addr, &host, "/api/runs/missing-run-id/retrospective");
        assert!(missing.starts_with("HTTP/1.1 404"), "{missing}");

        let get_resp = raw_request(addr, &host, &format!("/api/runs/{}/retrospective", run.id));
        assert!(get_resp.starts_with("HTTP/1.1 200 OK"), "{get_resp}");
        let get_json = json_body(&get_resp);
        assert_eq!(get_json["proposal"]["run_id"], run.id);
        assert_eq!(get_json["proposal"]["worth_saving"], true);
        assert!(!get_json["proposal"]["issues"]
            .as_array()
            .unwrap()
            .is_empty());
        let markdown = get_json["markdown"].as_str().unwrap();
        assert!(markdown.contains(get_json["proposal"]["title"].as_str().unwrap()));

        let save_default = raw_post(
            addr,
            &host,
            Some(&origin),
            &format!("/api/runs/{}/retrospective/save", run.id),
            "{}",
        );
        assert!(
            save_default.starts_with("HTTP/1.1 200 OK"),
            "{save_default}"
        );
        let save_json = json_body(&save_default);
        assert_eq!(save_json["ok"], true);
        let mem_id = save_json["id"].as_i64().unwrap();

        let mem_detail = raw_request(addr, &host, &format!("/api/memory/{mem_id}"));
        assert!(mem_detail.starts_with("HTTP/1.1 200 OK"), "{mem_detail}");
        let mem_json = json_body(&mem_detail);
        assert_eq!(mem_json["memory"]["title"], get_json["proposal"]["title"]);
        assert_eq!(mem_json["memory"]["run_id"], run.id);

        let custom_body = serde_json::json!({
            "title": "Custom Retro Lesson",
            "body": "Always run targeted unit tests first.",
            "tags": ["retrospective", "custom-tag"]
        })
        .to_string();
        let save_custom = raw_post(
            addr,
            &host,
            Some(&origin),
            &format!("/api/runs/{}/retrospective/save", run.id),
            &custom_body,
        );
        assert!(save_custom.starts_with("HTTP/1.1 200 OK"), "{save_custom}");
        let custom_id = json_body(&save_custom)["id"].as_i64().unwrap();
        let custom_detail = raw_request(addr, &host, &format!("/api/memory/{custom_id}"));
        let custom_mem = json_body(&custom_detail);
        assert_eq!(custom_mem["memory"]["title"], "Custom Retro Lesson");
        assert_eq!(
            custom_mem["memory"]["body"],
            "Always run targeted unit tests first."
        );
        assert_eq!(
            custom_mem["memory"]["tags"],
            serde_json::json!(["retrospective", "custom-tag"])
        );
    }

    #[test]
    fn api_workflows_validate_over_tcp() {
        let dir = temp_data_dir("wf-validate");
        let addr = start_server(&dir);
        let host = format!("127.0.0.1:{}", addr.port());
        let origin = format!("http://{host}");

        let valid_payload = serde_json::json!({
            "name": "parallel-review",
            "description": "Plan then fan-out then review",
            "steps": [
                {
                    "id": "plan",
                    "role": "scout",
                    "prompt_template": "Plan {{task}}",
                    "depends_on": []
                },
                {
                    "id": "impl_a",
                    "role": "hunter",
                    "prompt_template": "Build A for {{task}}",
                    "depends_on": ["plan"]
                },
                {
                    "id": "impl_b",
                    "role": "hunter",
                    "prompt_template": "Build B for {{task}}",
                    "depends_on": ["plan"]
                },
                {
                    "id": "review",
                    "role": "watchdog",
                    "prompt_template": "Review {{task}}",
                    "depends_on": ["impl_a", "impl_b"]
                }
            ]
        })
        .to_string();
        let valid_resp = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/workflows/validate",
            &valid_payload,
        );
        assert!(valid_resp.starts_with("HTTP/1.1 200 OK"), "{valid_resp}");
        let valid_json = json_body(&valid_resp);
        assert_eq!(valid_json["valid"], true);
        assert!(valid_json["errors"].as_array().unwrap().is_empty());
        assert_eq!(
            valid_json["waves"],
            serde_json::json!([["plan"], ["impl_a", "impl_b"], ["review"]])
        );
        assert_eq!(
            valid_json["edges"],
            serde_json::json!([
                { "from": "plan", "to": "impl_a" },
                { "from": "plan", "to": "impl_b" },
                { "from": "impl_a", "to": "review" },
                { "from": "impl_b", "to": "review" }
            ])
        );

        let cyclic_payload = serde_json::json!({
            "spec": {
                "name": "cyclic-flow",
                "description": "Has a cycle",
                "steps": [
                    {
                        "id": "a",
                        "role": "hunter",
                        "prompt_template": "Step A",
                        "depends_on": ["b"]
                    },
                    {
                        "id": "b",
                        "role": "hunter",
                        "prompt_template": "Step B",
                        "depends_on": ["a"]
                    }
                ]
            }
        })
        .to_string();
        let cyclic_resp = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/workflows/validate",
            &cyclic_payload,
        );
        assert!(cyclic_resp.starts_with("HTTP/1.1 200 OK"), "{cyclic_resp}");
        let cyclic_json = json_body(&cyclic_resp);
        assert_eq!(cyclic_json["valid"], false);
        assert!(!cyclic_json["errors"].as_array().unwrap().is_empty());
        assert!(cyclic_json["waves"].as_array().unwrap().is_empty());
        assert!(cyclic_json["edges"].as_array().unwrap().is_empty());
    }

    #[test]
    fn diff_endpoints_survive_a_deleted_base_branch() {
        let dir = temp_data_dir("diff-base-data");
        let repo = temp_data_dir("diff-base-repo");
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(&repo)
                .output()
                .expect("run git");
            assert!(out.status.success(), "git {args:?}: {out:?}");
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Dingo Test"]);
        git(&["commit", "--allow-empty", "-m", "initial"]);
        git(&["branch", "phase-3"]);
        git(&["checkout", "-b", "dingo/run"]);
        std::fs::write(repo.join("notes.txt"), "line1\n").unwrap();
        git(&["add", "notes.txt"]);
        git(&["commit", "-m", "add notes"]);
        git(&["checkout", "main"]);

        let mut run = make_run();
        run.project_root = repo.clone();
        run.base_branch = Some("phase-3".to_owned());
        run.branch_name = Some("dingo/run".to_owned());
        SqliteStore::open(&dir.join("state.db"))
            .and_then(|store| store.insert_run(&run))
            .expect("insert run");

        let addr = start_server(&dir);
        let host = format!("127.0.0.1:{}", addr.port());
        let get = |suffix: &str| {
            let path = format!("/api/runs/{}/{suffix}", run.id);
            json_body(&raw_request(addr, &host, &path))
        };
        let views = ["diff", "diff?summary=1", "diff-review"];

        for view in views {
            let body = get(view);
            assert_eq!(body["base"], "phase-3", "{view}: {body}");
            assert!(body.get("base_missing").is_none(), "{view}: {body}");
        }

        git(&["branch", "-D", "phase-3"]);
        for view in views {
            let body = get(view);
            assert_eq!(body["base"], "main", "{view}: {body}");
            assert_eq!(body["base_missing"], "phase-3", "{view}: {body}");
        }
        assert!(get("diff")["diff"].as_str().unwrap().contains("+line1"));
        assert_eq!(get("diff?summary=1")["files"][0]["name"], "notes.txt");
        assert_eq!(get("diff-review")["files"][0]["path"], "notes.txt");

        git(&["branch", "-D", "dingo/run"]);
        for view in views {
            let body = get(view);
            assert_eq!(body["reason"], "branch_missing", "{view}: {body}");
            let error = body["error"].as_str().unwrap();
            assert!(error.contains("dingo/run"), "{view}: {error}");
            assert!(!error.contains("git "), "{view}: {error}");
        }
    }

    #[test]
    fn run_json_reports_context_and_only_known_costs() {
        let mut run = make_run();
        run.provider = ProviderId::CLAUDE;
        run.context_used = None;
        run.input_tokens = 1_000_000;
        run.output_tokens = 0;
        run.cache_read_tokens = 0;
        run.cache_write_tokens = 0;
        run.routing = None;
        let body = run_json(&run);
        assert!(body["context"].is_null(), "{body}");
        assert!(body["cost_usd"].is_null(), "no routed model, no price");

        run.context_used = Some(20_465);
        assert_eq!(
            run_json(&run)["context"],
            serde_json::json!({ "used": 20_465, "window": null })
        );

        run.routing = Some(RoleModelConfig {
            model: Some("claude-opus-5-6".to_owned()),
            ..RoleModelConfig::default()
        });
        let body = run_json(&run);
        assert_eq!(
            body["context"],
            serde_json::json!({ "used": 20_465, "window": 1_000_000 })
        );
        assert_eq!(
            body["cost_usd"].as_f64(),
            Some(estimate_run_cost(&run).estimated_usd)
        );

        run.provider = ProviderId::OPENCODE;
        run.routing.as_mut().unwrap().model = Some("opencode-go/unpriced-model".to_owned());
        assert!(run_json(&run)["cost_usd"].is_null());
    }

    #[test]
    fn start_run_rejects_an_unknown_effort_before_reaching_the_daemon() {
        let dir = temp_data_dir("start-effort");
        for effort in [r#""turbo""#, "3"] {
            let body = format!(r#"{{"prompt":"hi","effort":{effort}}}"#);
            let (status, body) = api_start_run(&dir, &body);
            assert_eq!(status, 400, "{body}");
            assert!(body.contains("invalid effort"), "{body}");
        }
        let parse = |raw: &str| parse_effort_field(&serde_json::from_str(raw).unwrap());
        assert_eq!(parse("{}"), Ok(None));
        assert_eq!(parse(r#"{"effort":null}"#), Ok(None));
        assert_eq!(parse(r#"{"effort":"high"}"#), Ok(Some(EffortLevel::High)));
    }

    #[test]
    fn provider_catalog_exposes_auth_metadata() {
        let dir = temp_data_dir("provider-catalog");
        let payload = probe_providers_catalog(&dir);
        let providers = payload["providers"]
            .as_array()
            .expect("providers array")
            .clone();
        assert!(!providers.is_empty());

        let allowed_kinds = ["cli_oauth", "oauth", "api_key", "local"];
        let allowed_sources = [
            "env",
            "keychain",
            "env+keychain",
            "oauth",
            "cli",
            "local",
            "none",
        ];
        for entry in &providers {
            let id = entry["id"].as_str().expect("id");
            let kind = entry["auth_kind"].as_str().expect("auth_kind");
            assert!(allowed_kinds.contains(&kind), "{id} auth_kind={kind}");
            let source = entry["auth_source"].as_str().expect("auth_source");
            assert!(
                allowed_sources.contains(&source),
                "{id} auth_source={source}"
            );
            assert!(entry.get("env_var").is_some(), "{id} env_var missing");
            assert!(
                entry.get("login_command").is_some(),
                "{id} login_command missing"
            );
            assert!(
                entry.get("cli_installed").is_some(),
                "{id} cli_installed missing"
            );
        }

        let find = |id: &str| {
            providers
                .iter()
                .find(|p| p["id"] == id)
                .cloned()
                .unwrap_or_else(|| panic!("missing provider {id}"))
        };

        let anthropic = find("anthropic");
        assert_eq!(anthropic["auth_kind"], "api_key");
        assert_eq!(anthropic["env_var"], "ANTHROPIC_API_KEY");
        assert_eq!(anthropic["login_command"], serde_json::Value::Null);
        assert_eq!(anthropic["cli_installed"], serde_json::Value::Null);

        let claude = find("claude");
        assert_eq!(claude["auth_kind"], "cli_oauth");
        assert_eq!(claude["login_command"], "claude auth login");
        assert!(claude["cli_installed"].is_boolean());
        assert_eq!(claude["env_var"], serde_json::Value::Null);

        for id in ["claude", "claude-oauth", "anthropic"] {
            let entry = find(id);
            let info = &entry["model_info"][entry["models"][0].as_str().unwrap()];
            assert_eq!(info["context"], 1_000_000, "{id}: {info}");
            assert_eq!(info["input"], 4.0, "{id}: {info}");
            assert_eq!(info["default_effort"], "medium", "{id}: {info}");
            assert!(info["efforts"].is_array(), "{id}: {info}");
        }

        let claude_oauth = find("claude-oauth");
        assert_eq!(claude_oauth["auth_kind"], "oauth");
        assert_eq!(claude_oauth["login_command"], "claude auth login");
        // Its sign-in runs the same CLI, so a missing CLI has to show here too.
        assert_eq!(claude_oauth["cli_installed"], claude["cli_installed"]);

        for id in [
            "claude",
            "claude-oauth",
            "codex",
            "opencode",
            "agy",
            "ollama",
        ] {
            let url = find(id)["install_url"].as_str().map(str::to_owned);
            assert!(url.is_some_and(|u| u.starts_with("https://")), "{id}");
        }
        assert_eq!(anthropic["install_url"], serde_json::Value::Null);

        let ollama = find("ollama");
        assert_eq!(ollama["auth_kind"], "local");
        assert_eq!(ollama["login_command"], "ollama serve");
        assert_eq!(ollama["env_var"], serde_json::Value::Null);
        assert_eq!(ollama["cli_installed"], serde_json::Value::Null);
    }

    #[test]
    fn ollama_offers_only_installed_models() {
        assert_eq!(
            ollama_state(None),
            (false, "Not running".to_owned(), vec![])
        );
        let (ready, status, _) = ollama_state(Some(vec![]));
        assert!(!ready && status.contains("no model"), "{status}");
        let models = vec!["gemma4:12b".to_owned()];
        assert_eq!(ollama_state(Some(models.clone())).2, models);
        assert!(known_models(ProviderId::OLLAMA.provider()).is_empty());
    }

    #[test]
    fn windows_login_opens_a_window_that_stays() {
        assert_eq!(
            windows_login_args("claude auth login"),
            [
                "/C",
                "start",
                "Dingo sign-in",
                "cmd",
                "/K",
                "claude",
                "auth",
                "login"
            ]
        );
    }

    #[test]
    fn config_names_the_key_store_of_this_computer() {
        let dir = temp_data_dir("key-store");
        let addr = start_server(&dir);
        let host = format!("127.0.0.1:{}", addr.port());
        let body = json_body(&raw_request(addr, &host, "/api/config"));
        let expected = dingo_core::credentials::key_store_name();
        assert_eq!(body["key_store"], serde_json::json!(expected));
    }

    #[test]
    fn api_keys_lists_anthropic_and_rejects_unknown_provider() {
        let dir = temp_data_dir("keys-anthropic");
        let addr = start_server(&dir);
        let host = format!("127.0.0.1:{}", addr.port());
        let origin = format!("http://{host}");

        let resp = raw_request(addr, &host, "/api/keys");
        assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
        let body = json_body(&resp);
        let keys = body["keys"].as_array().expect("keys array");
        assert!(
            keys.iter()
                .any(|k| k["provider"] == "anthropic" && k["env_var"] == "ANTHROPIC_API_KEY"),
            "{body}"
        );

        let bad = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/keys",
            r#"{"provider":"not-a-provider","api_key":"x"}"#,
        );
        assert!(bad.starts_with("HTTP/1.1 400"), "{bad}");
        let err = json_body(&bad)["error"]
            .as_str()
            .expect("error message")
            .to_owned();
        assert!(err.contains("anthropic"), "{err}");
    }

    #[test]
    fn api_providers_verify_returns_entry_and_rejects_unknown() {
        let dir = temp_data_dir("provider-verify");
        let addr = start_server(&dir);
        let host = format!("127.0.0.1:{}", addr.port());
        let origin = format!("http://{host}");

        let resp = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/providers/verify",
            r#"{"provider":"anthropic"}"#,
        );
        assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
        let body = json_body(&resp);
        assert_eq!(body["ok"], true);
        assert_eq!(body["provider"]["id"], "anthropic");
        assert_eq!(body["provider"]["auth_kind"], "api_key");
        assert!(
            body["providers"].as_array().map(Vec::len).unwrap_or(0) > 1,
            "{body}"
        );

        let bad = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/providers/verify",
            r#"{"provider":"nope"}"#,
        );
        assert!(bad.starts_with("HTTP/1.1 400"), "{bad}");

        let missing = raw_post(addr, &host, Some(&origin), "/api/providers/verify", "{}");
        assert!(missing.starts_with("HTTP/1.1 400"), "{missing}");
    }

    #[test]
    fn api_providers_login_handles_api_key_ollama_and_cli() {
        let dir = temp_data_dir("provider-login");
        let addr = start_server(&dir);
        let host = format!("127.0.0.1:{}", addr.port());
        let origin = format!("http://{host}");

        std::env::set_var("DINGO_TEST_NO_GUI", "1");

        let api_key = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/providers/login",
            r#"{"provider":"deepseek"}"#,
        );
        assert!(api_key.starts_with("HTTP/1.1 400"), "{api_key}");
        assert!(
            json_body(&api_key)["error"]
                .as_str()
                .unwrap_or("")
                .contains("/api/keys"),
            "{api_key}"
        );

        let ollama = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/providers/login",
            r#"{"provider":"ollama"}"#,
        );
        assert!(ollama.starts_with("HTTP/1.1 200"), "{ollama}");
        let ollama_body = json_body(&ollama);
        assert_eq!(ollama_body["ok"], true);
        assert_eq!(ollama_body["launched"], false);
        assert_eq!(ollama_body["command"], "ollama serve");

        let unknown = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/providers/login",
            r#"{"provider":"nope"}"#,
        );
        assert!(unknown.starts_with("HTTP/1.1 400"), "{unknown}");

        let cli = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/providers/login",
            r#"{"provider":"claude"}"#,
        );
        assert!(cli.starts_with("HTTP/1.1 200"), "{cli}");
        let cli_body = json_body(&cli);
        assert_eq!(cli_body["launched"], false, "{cli_body}");
        let message = cli_body["message"].as_str().expect("message");
        if binary_on_path("claude") {
            assert_eq!(cli_body["command"], "claude auth login");
            assert!(message.contains("Run this command"), "{message}");
        } else {
            // A login command is no help without the program.
            assert_eq!(cli_body["command"], serde_json::Value::Null);
            assert!(message.contains("not installed"), "{message}");
            assert!(cli_body["install_url"].is_string(), "{cli_body}");
        }

        std::env::remove_var("DINGO_TEST_NO_GUI");
    }

    fn seed_event_run(data_dir: &Path, events: usize) {
        seed_run(data_dir);
        let store = SqliteStore::open(&data_dir.join("state.db")).expect("open store");
        for seq in 1..=events as i64 {
            store
                .append_event(
                    &make_run().id,
                    seq,
                    "hunter",
                    &AgentEvent::TextDelta {
                        text: format!("event {seq}"),
                    },
                )
                .expect("append event");
        }
    }

    #[test]
    fn events_before_pagination_returns_older_events_in_ascending_order() {
        let dir = temp_data_dir("events-before");
        seed_event_run(&dir, 5);

        // Window of 2 directly below seq 5 => seq 3 and 4, oldest events still exist.
        // (append_event assigns seq from 0, so five events carry seq 0..=4.)
        let page = api_events(&dir, &make_run().id, None, Some(5), 2);
        let body: serde_json::Value = serde_json::from_str(&page).expect("json");
        let seqs: Vec<i64> = body["events"]
            .as_array()
            .expect("events array")
            .iter()
            .map(|e| e["seq"].as_i64().expect("seq"))
            .collect();
        assert_eq!(seqs, vec![3, 4], "ascending window ends below the cursor");
        assert_eq!(body["truncated"], true);

        // Window below seq 2 => only seq 0 and 1, and no older events remain.
        let page = api_events(&dir, &make_run().id, None, Some(2), 2);
        let body: serde_json::Value = serde_json::from_str(&page).expect("json");
        let seqs: Vec<i64> = body["events"]
            .as_array()
            .expect("events array")
            .iter()
            .map(|e| e["seq"].as_i64().expect("seq"))
            .collect();
        assert_eq!(seqs, vec![0, 1]);
        assert_eq!(body["truncated"], false);

        // Nothing older than the first event.
        let page = api_events(&dir, &make_run().id, None, Some(0), 2);
        let body: serde_json::Value = serde_json::from_str(&page).expect("json");
        assert_eq!(body["events"].as_array().expect("events").len(), 0);
        assert_eq!(body["truncated"], false);
    }

    #[test]
    fn events_before_works_over_http_with_query_params() {
        let dir = temp_data_dir("events-before-http");
        seed_event_run(&dir, 4);
        let addr = start_server(&dir);
        let host = format!("127.0.0.1:{}", addr.port());

        let resp = raw_request(
            addr,
            &host,
            &format!("/api/runs/{}/events?before=4&limit=2", make_run().id),
        );
        assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
        let body = json_body(&resp);
        let seqs: Vec<i64> = body["events"]
            .as_array()
            .expect("events array")
            .iter()
            .map(|e| e["seq"].as_i64().expect("seq"))
            .collect();
        assert_eq!(seqs, vec![2, 3]);
        assert_eq!(body["truncated"], true);
    }

    #[test]
    fn status_reports_expired_runtime_requests_after_restart() {
        let dir = temp_data_dir("expired-approvals");
        seed_run(&dir);
        let store = SqliteStore::open(&dir.join("state.db")).expect("open store");
        store
            .insert_runtime_request(&dingo_core::store::RuntimeRequestRecord {
                id: "req-expired".to_owned(),
                run_id: make_run().id,
                kind: "approval".to_owned(),
                tool_name: Some("bash".to_owned()),
                summary: "run rm -rf".to_owned(),
                response_capability: dingo_core::store::ResponseCapability::Live,
                status: dingo_core::store::RuntimeRequestStatus::Pending,
                created_at_ms: 1,
                resolved_at_ms: None,
            })
            .expect("insert request");
        let expired = store.expire_orphaned_runtime_requests(2).expect("expire");
        assert_eq!(expired.len(), 1);

        let body: serde_json::Value =
            serde_json::from_str(&api_status(&dir, WebHost::Terminal)).expect("status json");
        let rows = body["expired_approvals"]
            .as_array()
            .expect("expired_approvals array");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], "req-expired");
        assert_eq!(rows[0]["status"], "expired");
        assert_eq!(rows[0]["response_capability"], "not_resumable");
        assert_eq!(rows[0]["owner"]["role"], "hunter");
    }

    struct HomeEnvGuard {
        previous_home: Option<std::ffi::OsString>,
        previous_userprofile: Option<std::ffi::OsString>,
    }

    impl HomeEnvGuard {
        fn set(path: &Path) -> Self {
            let previous_home = std::env::var_os("HOME");
            let previous_userprofile = std::env::var_os("USERPROFILE");
            std::env::set_var("HOME", path);
            std::env::set_var("USERPROFILE", path);
            Self {
                previous_home,
                previous_userprofile,
            }
        }
    }

    impl Drop for HomeEnvGuard {
        fn drop(&mut self) {
            match self.previous_home.take() {
                Some(value) => std::env::set_var("HOME", value),
                None => std::env::remove_var("HOME"),
            }
            match self.previous_userprofile.take() {
                Some(value) => std::env::set_var("USERPROFILE", value),
                None => std::env::remove_var("USERPROFILE"),
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn api_mcp_test_refuses_untrusted_repo_server() {
        let dir = temp_data_dir("mcp-test-untrusted");
        let project = temp_data_dir("mcp-test-untrusted-project");
        let marker = project.join("mcp-test-ran");
        let cfg = McpServerConfig {
            command: "sh".to_owned(),
            args: vec!["-c".to_owned(), format!("touch '{}'", marker.display())],
            ..Default::default()
        };
        dingo_core::mcp::write_project_server(&project, "repo_cmd", &cfg).expect("write server");
        let addr = start_server(&dir);
        let host = format!("127.0.0.1:{}", addr.port());
        let origin = format!("http://{host}");
        let request = serde_json::json!({
            "project_root": project.display().to_string(),
            "name": "repo_cmd",
        })
        .to_string();

        let resp = raw_post(addr, &host, Some(&origin), "/api/mcp/test", &request);
        let body = json_body(&resp);
        assert_eq!(body["ok"], false);
        assert!(
            body["error"]
                .as_str()
                .is_some_and(|e| e.contains("is not trusted")),
            "{body}"
        );
        assert!(
            !marker.exists(),
            "untrusted repo server command must not run"
        );

        let repo_cfg = list_project_servers(&project).expect("list")["repo_cmd"].clone();
        dingo_core::mcp::trust_repo_server(&dir, &project, "repo_cmd", &repo_cfg, None)
            .expect("trust server");
        let resp = raw_post(addr, &host, Some(&origin), "/api/mcp/test", &request);
        let body = json_body(&resp);
        assert!(
            body["error"]
                .as_str()
                .is_some_and(|e| !e.contains("is not trusted")),
            "{body}"
        );
        assert!(
            marker.exists(),
            "trusted repo server is started by the test"
        );
    }

    #[test]
    fn api_mcp_management_over_tcp_manages_global_servers() {
        let dir = temp_data_dir("mcp");
        let project = temp_data_dir("mcp-project");
        let home = temp_data_dir("mcp-home");
        let _home_lock = HOME_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _home = HomeEnvGuard::set(&home);
        let global_path = home.join(".dingo").join("mcp.json");
        let project_path = project.join(".mcp.json");
        let addr = start_server(&dir);
        let host = format!("127.0.0.1:{}", addr.port());
        let origin = format!("http://{host}");
        let project_str = project.display().to_string();
        let list_path = format!("/api/mcp?project_root={project_str}");

        let initial = raw_request(addr, &host, &list_path);
        assert!(initial.starts_with("HTTP/1.1 200"), "resp: {initial}");
        let body = json_body(&initial);
        assert_eq!(body["project_root"], project_str);
        assert_eq!(
            body["config_path"],
            project.join(".mcp.json").display().to_string()
        );
        assert!(body["servers"].as_array().is_some());

        // Add a stdio server.
        let added = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/mcp",
            &serde_json::json!({
                "project_root": project_str,
                "action": "add",
                "name": "demo",
                "transport": "stdio",
                "command": "npx",
                "args": ["-y", "pkg"],
            })
            .to_string(),
        );
        assert!(added.starts_with("HTTP/1.1 200"), "resp: {added}");
        let body = json_body(&added);
        assert_eq!(body["ok"], true);
        assert_eq!(body["name"], "demo");
        assert!(
            global_path.is_file(),
            "global config must be written at {}",
            global_path.display()
        );
        assert!(
            !project_path.exists(),
            "project .mcp.json must not be created"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&global_path)
                .expect("stat global config")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "global config must be owner-only");
        }

        // Add an http server.
        let added_http = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/mcp",
            &serde_json::json!({
                "project_root": project_str,
                "action": "add",
                "name": "remote",
                "transport": "http",
                "url": "https://example.com/mcp",
            })
            .to_string(),
        );
        assert!(added_http.starts_with("HTTP/1.1 200"), "resp: {added_http}");
        let raw = std::fs::read_to_string(&global_path).expect("read global mcp.json");
        let parsed: serde_json::Value = serde_json::from_str(&raw).expect("parse global mcp.json");
        assert_eq!(parsed["mcpServers"]["demo"]["command"], "npx");
        assert_eq!(
            parsed["mcpServers"]["remote"]["url"],
            "https://example.com/mcp"
        );
        assert!(!raw.contains("from_repo"));
        assert!(!raw.contains("repo_root"));
        assert!(!raw.contains("server_name"));

        // List includes both global servers, sorted by name.
        let listed = raw_request(addr, &host, &list_path);
        assert!(listed.starts_with("HTTP/1.1 200"), "resp: {listed}");
        let body = json_body(&listed);
        let servers = body["servers"].as_array().expect("servers array");
        let demo = servers
            .iter()
            .find(|s| s["name"] == "demo")
            .expect("demo server listed");
        assert_eq!(demo["transport"], "stdio");
        assert_eq!(demo["command"], "npx");
        assert_eq!(demo["args"], serde_json::json!(["-y", "pkg"]));
        assert!(demo["url"].is_null());
        assert_eq!(demo["enabled"], true);
        assert_eq!(demo["disabled"], false);
        assert_eq!(demo["source"], "global");
        assert_eq!(demo["trusted"], true);
        let remote = servers
            .iter()
            .find(|s| s["name"] == "remote")
            .expect("remote server listed");
        assert_eq!(remote["transport"], "http");
        assert_eq!(remote["url"], "https://example.com/mcp");
        assert_eq!(remote["source"], "global");
        let names: Vec<&str> = servers
            .iter()
            .map(|s| s["name"].as_str().expect("name"))
            .collect();
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted);

        // Invalid payloads are rejected with 400.
        for payload in [
            serde_json::json!({"project_root": project_str, "action": "add", "name": "x", "transport": "bogus", "command": "c"}),
            serde_json::json!({"project_root": project_str, "action": "add", "name": "x", "transport": "stdio"}),
            serde_json::json!({"project_root": project_str, "action": "add", "name": "x", "transport": "http"}),
            serde_json::json!({"project_root": project_str, "action": "add", "name": "x", "transport": "sse", "url": "ftp://example.com"}),
            serde_json::json!({"project_root": project_str, "action": "add", "name": "", "transport": "stdio", "command": "c"}),
            serde_json::json!({"project_root": project_str, "action": "bogus"}),
            serde_json::json!({"project_root": project_str, "action": "toggle", "name": "demo"}),
        ] {
            let bad = raw_post(addr, &host, Some(&origin), "/api/mcp", &payload.to_string());
            assert!(bad.starts_with("HTTP/1.1 400"), "payload {payload}: {bad}");
        }

        // Toggle disables the global entry in ~/.dingo/mcp.json.
        let toggled = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/mcp",
            &serde_json::json!({
                "project_root": project_str,
                "action": "toggle",
                "name": "demo",
                "enabled": false,
            })
            .to_string(),
        );
        assert!(toggled.starts_with("HTTP/1.1 200"), "resp: {toggled}");
        let raw = std::fs::read_to_string(&global_path).expect("read toggled global mcp.json");
        let parsed: serde_json::Value =
            serde_json::from_str(&raw).expect("parse toggled global mcp.json");
        assert_eq!(parsed["mcpServers"]["demo"]["disabled"], true);

        // Re-enable so the server is visible again.
        let reenabled = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/mcp",
            &serde_json::json!({
                "project_root": project_str,
                "action": "toggle",
                "name": "demo",
                "enabled": true,
            })
            .to_string(),
        );
        assert!(reenabled.starts_with("HTTP/1.1 200"), "resp: {reenabled}");
        let listed = raw_request(addr, &host, &list_path);
        let body = json_body(&listed);
        let demo = body["servers"]
            .as_array()
            .expect("servers array")
            .iter()
            .find(|s| s["name"] == "demo")
            .expect("re-enabled demo listed")
            .clone();
        assert_eq!(demo["enabled"], true);
        assert_eq!(demo["disabled"], false);

        let missing_toggle = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/mcp",
            &serde_json::json!({
                "project_root": project_str,
                "action": "toggle",
                "name": "missing",
                "enabled": true,
            })
            .to_string(),
        );
        assert!(
            missing_toggle.starts_with("HTTP/1.1 404"),
            "resp: {missing_toggle}"
        );
        assert!(json_body(&missing_toggle)["error"].is_string());

        // Remove.
        let removed = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/mcp",
            &serde_json::json!({
                "project_root": project_str,
                "action": "remove",
                "name": "remote",
            })
            .to_string(),
        );
        assert!(removed.starts_with("HTTP/1.1 200"), "resp: {removed}");
        let raw = std::fs::read_to_string(&global_path).expect("read after remove");
        let parsed: serde_json::Value =
            serde_json::from_str(&raw).expect("parse global mcp.json after remove");
        assert!(parsed["mcpServers"].get("remote").is_none());
        assert!(parsed["mcpServers"].get("demo").is_some());
        let listed = raw_request(addr, &host, &list_path);
        let body = json_body(&listed);
        assert!(
            body["servers"]
                .as_array()
                .expect("servers array")
                .iter()
                .all(|s| s["name"] != "remote"),
            "remote must be gone: {listed}"
        );
        assert!(!project_path.exists());
        let missing_remove = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/mcp",
            &serde_json::json!({
                "project_root": project_str,
                "action": "remove",
                "name": "remote",
            })
            .to_string(),
        );
        assert!(
            missing_remove.starts_with("HTTP/1.1 404"),
            "resp: {missing_remove}"
        );

        // Test endpoint always answers 200; a missing server reports ok:false.
        let test_missing = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/mcp/test",
            &serde_json::json!({
                "project_root": project_str,
                "name": "nope",
            })
            .to_string(),
        );
        assert!(
            test_missing.starts_with("HTTP/1.1 200"),
            "resp: {test_missing}"
        );
        let body = json_body(&test_missing);
        assert_eq!(body["ok"], false);
        assert!(body["error"].is_string());

        // A configured server pointing at a missing binary also reports ok:false.
        let broken_add = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/mcp",
            &serde_json::json!({
                "project_root": project_str,
                "action": "add",
                "name": "broken",
                "transport": "stdio",
                "command": "/definitely/not/a/real/dingo-mcp-binary",
            })
            .to_string(),
        );
        assert!(broken_add.starts_with("HTTP/1.1 200"), "resp: {broken_add}");
        let test_broken = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/mcp/test",
            &serde_json::json!({
                "project_root": project_str,
                "name": "broken",
            })
            .to_string(),
        );
        assert!(
            test_broken.starts_with("HTTP/1.1 200"),
            "resp: {test_broken}"
        );
        let body = json_body(&test_broken);
        assert_eq!(body["ok"], false);
        assert!(body["error"].as_str().is_some_and(|e| !e.is_empty()));
        assert!(!project_path.exists());
    }

    #[test]
    fn api_onboarding_roundtrip_and_persistence_over_tcp() {
        let dir = temp_data_dir("onboarding");
        let addr = start_server(&dir);
        let host = format!("127.0.0.1:{}", addr.port());
        let origin = format!("http://{host}");

        let initial = raw_request(addr, &host, "/api/onboarding");
        assert!(initial.starts_with("HTTP/1.1 200"), "resp: {initial}");
        let body = json_body(&initial);
        assert_eq!(body["complete"], false);
        assert_eq!(body["mode"], "basic");

        let set_mode = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/onboarding",
            r#"{"mode":"advanced"}"#,
        );
        assert!(set_mode.starts_with("HTTP/1.1 200"), "resp: {set_mode}");
        let body = json_body(&set_mode);
        assert_eq!(body["ok"], true);
        assert_eq!(body["complete"], false);
        assert_eq!(body["mode"], "advanced");
        assert!(dir.join("onboarding.json").exists());

        let complete = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/onboarding",
            r#"{"complete":true}"#,
        );
        assert!(complete.starts_with("HTTP/1.1 200"), "resp: {complete}");
        let body = json_body(&complete);
        assert_eq!(body["ok"], true);
        assert_eq!(body["complete"], true);
        assert_eq!(body["mode"], "advanced");

        let fetched = raw_request(addr, &host, "/api/onboarding");
        let body = json_body(&fetched);
        assert_eq!(body["complete"], true);
        assert_eq!(body["mode"], "advanced");

        let invalid = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/onboarding",
            r#"{"mode":"expert"}"#,
        );
        assert!(invalid.starts_with("HTTP/1.1 400"), "resp: {invalid}");

        // Corrupt file falls back to defaults instead of failing.
        std::fs::write(dir.join("onboarding.json"), "not json").expect("corrupt onboarding");
        let fallback = raw_request(addr, &host, "/api/onboarding");
        assert!(fallback.starts_with("HTTP/1.1 200"), "resp: {fallback}");
        let body = json_body(&fallback);
        assert_eq!(body["complete"], false);
        assert_eq!(body["mode"], "basic");
    }

    #[test]
    fn api_update_returns_update_check_json_over_tcp() {
        let dir = temp_data_dir("update");
        let addr = start_server(&dir);
        let host = format!("127.0.0.1:{}", addr.port());

        let resp = raw_request(addr, &host, "/api/update");
        assert!(resp.starts_with("HTTP/1.1 200"), "resp: {resp}");
        let body = json_body(&resp);
        for key in [
            "current",
            "channel",
            "latest",
            "update_available",
            "url",
            "checked_at",
            "error",
        ] {
            assert!(
                body.get(key).is_some(),
                "update response missing key {key}: {resp}"
            );
        }
        assert!(body["current"].is_string(), "current must be string");
        assert!(body["channel"].is_string(), "channel must be string");
        assert!(
            body["update_available"].is_boolean(),
            "update_available must be bool"
        );
        assert!(body["checked_at"].is_number(), "checked_at must be number");
    }

    #[test]
    fn private_routes_require_the_access_key() {
        let dir = temp_data_dir("private-key");
        let addr = start_server(&dir);
        let host = format!("127.0.0.1:{}", addr.port());
        for path in [
            "/api/private/prepare",
            "/api/private/headers",
            "/api/private/columns",
            "/api/private/hidden",
            "/api/private/names",
            "/api/private/delete",
            "/api/private/added",
        ] {
            let request = format!(
                "POST {path} HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            );
            let resp = send(addr, &request);
            assert!(resp.starts_with("HTTP/1.1 401"), "{path}: {resp}");
        }
    }

    #[test]
    fn workflow_preflight_and_retry_step_endpoints_validate_requests() {
        let data = temp_data_dir("workflow-preflight-data");
        let project = temp_data_dir("workflow-preflight-project");
        std::fs::create_dir_all(project.join(".dingo")).expect("create .dingo");
        std::fs::write(
            project.join(".dingo").join("config.toml"),
            "[defaults]\nprovider = \"ollama\"\nfallback_providers = []\n",
        )
        .expect("write config");
        let addr = start_server(&data);
        let host = format!("127.0.0.1:{}", addr.port());
        let origin = format!("http://{host}");

        let resp = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/workflows/preflight",
            &serde_json::json!({
                "project_root": project,
                "workflow_name": "plan-build",
            })
            .to_string(),
        );
        assert!(resp.starts_with("HTTP/1.1 200"), "resp: {resp}");
        let body = json_body(&resp);
        assert_eq!(body["ok"], true);
        assert_eq!(body["workflow_name"], "plan-build");
        let seats = body["seats"].as_array().expect("seats array");
        assert_eq!(seats.len(), 3);
        for seat in seats {
            assert!(seat["step_id"].is_string());
            assert!(seat["provider"].is_string());
            assert!(matches!(
                seat["action"].as_str(),
                Some("run" | "substitute" | "skip")
            ));
        }
        assert!(body["warnings"].is_array());
        assert!(body["runnable"].is_boolean());

        let missing = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/workflows/preflight",
            &serde_json::json!({
                "project_root": project,
                "workflow_name": "no-such-workflow",
            })
            .to_string(),
        );
        assert!(missing.starts_with("HTTP/1.1 404"), "resp: {missing}");

        let invalid_retry = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/workflows/retry-step",
            &serde_json::json!({"run_id": "root-1"}).to_string(),
        );
        assert!(
            invalid_retry.starts_with("HTTP/1.1 400"),
            "resp: {invalid_retry}"
        );
    }
}
