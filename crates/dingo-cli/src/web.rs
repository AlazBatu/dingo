//! Local full-featured web UI for Dingo orchestration (`dingo web` / `/web`).
//!
//! Serves a single embedded 3-column Dingo application plus REST JSON endpoints
//! over a loopback-only `TcpListener`. Read endpoints query SQLite directly for
//! low latency; mutating endpoints bridge to the Dingo daemon over `dingo.sock`
//! (auto-starting the daemon when needed).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use dingo_core::adapter::CliKind;
use dingo_core::clock::now_ms;
use dingo_core::config::{discover_roles, EffortLevel, ProjectConfig};
use dingo_core::cost::build_cost_dashboard;
use dingo_core::diff_review::{
    load_diff_review, parse_unified_diff, save_diff_review, summarize_review, DiffFile,
    DiffReviewState, ReviewDecision,
};
use dingo_core::engine::RunStatus;
use dingo_core::inbox::{enqueue_message, load_inbox, pending_lane_counts, DeliveryLane};
use dingo_core::maintenance::{
    compute_maintenance_status, load_maintenance_config, load_maintenance_history,
    maintenance_config_path, record_maintenance_result, run_maintenance_check,
    save_maintenance_config, MaintenanceCategory, MaintenanceConfig,
};
use dingo_core::perf_score::build_perf_report;
use dingo_core::permissions::{ApprovalRequest, PermissionMode};
use dingo_core::retrospective::{
    format_retrospective_memory, generate_retrospective, RetrospectiveProposal,
};
use dingo_core::server::{
    is_daemon_running, load_persisted_role_overrides, socket_path, ClientEnvelope, ClientRequest,
    ServerEnvelope, ServerMessage, PROTOCOL_VERSION,
};
use dingo_core::skill_recommend::recommend_skills;
use dingo_core::skills::{
    discover_skills, format_prioritized_skills_prompt, load_project_skill_preferences,
    resolve_skill_groups, save_project_skill_preferences, skill_scope, SkillPreferences,
};
use dingo_core::store::{MemoryEntry, MemoryKind, RunRecord};
use dingo_core::workflows::{self, WorkflowSpec};
use dingo_core::workspace::{branch_file_stats, diff_worktree_branch};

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

/// Serves the Dingo web UI until the process is stopped.
pub fn run_web(data_dir: &Path, port: u16) -> Result<(), String> {
    let listener = bind_listener(port).map_err(|e| format!("cannot bind 127.0.0.1:{port}: {e}"))?;
    let local = listener.local_addr().map_err(|e| e.to_string())?;
    println!("Dingo web UI listening on http://{local}/ (Ctrl-C to stop)");
    serve(listener, data_dir);
    Ok(())
}

/// A background web server bound in this process, with the flag its accept
/// loop polls so `/web stop` can retire it.
struct BgWeb {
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
    let (done_tx, done) = std::sync::mpsc::channel();
    thread::spawn(move || {
        serve_with_stop(listener, &dir, Some(stop_for_loop));
        let _ = done_tx.send(());
    });

    let mut guard = bg_web_slot()
        .lock()
        .map_err(|_| "web server state lock poisoned".to_owned())?;
    *guard = Some(BgWeb {
        addr: local,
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
    let _ = TcpStream::connect_timeout(&server.addr, Duration::from_millis(500));
    // Wait until the accept loop has dropped the listener, so an immediate
    // `/web` on the same port does not race the old socket.
    let _ = server.done.recv_timeout(STOP_WAIT);
    Ok(true)
}

/// Best-effort open of `url` in the system default browser (detached).
pub fn open_in_browser(url: &str) {
    #[cfg(target_os = "macos")]
    let cmd = ("open", vec![url]);
    #[cfg(target_os = "linux")]
    let cmd = ("xdg-open", vec![url]);
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let cmd: (&str, Vec<&str>) = ("", vec![]);

    if cmd.0.is_empty() {
        return;
    }
    let _ = Command::new(cmd.0)
        .args(&cmd.1)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

/// Accepts connections forever, spawning one thread per connection.
fn serve(listener: TcpListener, data_dir: &Path) {
    serve_with_stop(listener, data_dir, None);
}

struct WebConnGuard {
    active: Arc<AtomicUsize>,
}

impl Drop for WebConnGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Accept loop variant that exits once `stop` is set (background server).
fn serve_with_stop(listener: TcpListener, data_dir: &Path, stop: Option<Arc<AtomicBool>>) {
    let port = listener
        .local_addr()
        .map(|a| a.port())
        .unwrap_or(DEFAULT_PORT);
    let active = Arc::new(AtomicUsize::new(0));
    for incoming in listener.incoming() {
        if stop
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
        {
            break;
        }
        let Ok(mut stream) = incoming else {
            continue;
        };
        let prev = active.fetch_add(1, Ordering::AcqRel);
        if prev >= MAX_CONCURRENT_WEB_REQUESTS {
            active.fetch_sub(1, Ordering::AcqRel);
            respond_json(
                &mut stream,
                503,
                &json_error("web server busy; retry shortly"),
            );
            continue;
        }
        let guard = WebConnGuard {
            active: Arc::clone(&active),
        };
        let data_dir = data_dir.to_path_buf();
        thread::spawn(move || {
            let _guard = guard;
            let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
            handle_connection(stream, &data_dir, port);
        });
    }
}

fn handle_connection(mut stream: TcpStream, data_dir: &Path, port: u16) {
    let request = match read_http_request(&mut stream) {
        ReadRequestResult::Ok(req) => req,
        ReadRequestResult::PayloadTooLarge => {
            respond_json(
                &mut stream,
                413,
                &json_error("request payload exceeds maximum allowed size"),
            );
            return;
        }
        ReadRequestResult::BadRequest => {
            respond_json(&mut stream, 400, &json_error("malformed HTTP request"));
            return;
        }
        ReadRequestResult::Closed => return,
    };

    // DNS-rebinding protection: only our own loopback host may address this server.
    let host = request.host.as_deref().unwrap_or("");
    if !host_is_allowed(host, port) {
        respond(
            &mut stream,
            403,
            "Forbidden",
            "text/plain; charset=utf-8",
            "forbidden",
        );
        return;
    }

    // CSRF protection for mutating requests: if Origin is present, it must match our loopback origin.
    if matches!(request.method.as_str(), "POST" | "PUT" | "DELETE") {
        if let Some(ref origin) = request.origin {
            if !origin_is_allowed(origin, port) {
                respond(
                    &mut stream,
                    403,
                    "Forbidden",
                    "application/json; charset=utf-8",
                    &json_error("cross-origin request blocked"),
                );
                return;
            }
        }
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

    match (request.method.as_str(), route(&request.path)) {
        ("GET", Route::Index) => {
            respond(
                &mut stream,
                200,
                "OK",
                "text/html; charset=utf-8",
                INDEX_HTML,
            );
        }
        ("GET", Route::Status) => {
            respond_json(&mut stream, 200, &api_status(data_dir));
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
            let body = api_events(data_dir, &run_id, parse_after(&request.query));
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
        ("POST", Route::Compact(run_id)) => {
            let (status, body) = api_compact_run(data_dir, &run_id);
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
        ("POST", Route::Attachments(run_id)) => {
            let (status, body) = api_run_attachment(data_dir, &run_id, &request.body_bytes);
            respond_json(&mut stream, status, &body);
        }
        ("POST", Route::DraftAttachment) => {
            let (status, body) = api_draft_attachment(data_dir, &request.body_bytes);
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
            respond_json(&mut stream, 200, &api_list_files(&request.query));
        }
        ("POST", Route::Reload) => {
            respond_json(&mut stream, 200, r#"{"ok":true,"reloading":true}"#);
            drop(stream);
            schedule_web_self_reload(port);
        }
        ("POST", Route::Keys) => {
            let (status, body) = api_set_key(&request.body);
            respond_json(&mut stream, status, &body);
        }
        ("GET", Route::Skills) => {
            respond_json(&mut stream, 200, &api_list_skills(data_dir, &request.query));
        }
        ("POST", Route::Skills) => {
            let (status, body) = api_save_skills(data_dir, &request.body);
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
        ("GET", Route::Quota) => {
            respond_json(&mut stream, 200, &api_quota(data_dir, &request.query));
        }
        ("GET", Route::Backlog) => {
            respond_json(&mut stream, 200, &api_backlog(data_dir, &request.query));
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
         Content-Security-Policy: default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; connect-src 'self'; base-uri 'none'; frame-ancestors 'none'\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\
         \r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

/// Writes a full HTTP/1.1 response and closes the connection.
fn respond(stream: &mut TcpStream, status: u16, reason: &str, content_type: &str, body: &str) {
    respond_bytes(stream, status, reason, content_type, body.as_bytes());
}

enum ReadRequestResult {
    Ok(Request),
    PayloadTooLarge,
    BadRequest,
    Closed,
}

struct Request {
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

/// Reads an HTTP/1.1 request head plus optional `Content-Length` body.
fn read_http_request(stream: &mut TcpStream) -> ReadRequestResult {
    let mut buf: Vec<u8> = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    let header_end;
    loop {
        if buf.len() > MAX_HEADER_BYTES {
            return ReadRequestResult::BadRequest;
        }
        let Ok(n) = stream.read(&mut chunk) else {
            return ReadRequestResult::Closed;
        };
        if n == 0 {
            return ReadRequestResult::Closed;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
    }

    let Ok(head) = std::str::from_utf8(&buf[..header_end]) else {
        return ReadRequestResult::BadRequest;
    };
    let Some((mut req, content_length)) = parse_request_head(head) else {
        return ReadRequestResult::BadRequest;
    };
    if content_length > body_limit_for(&req.path) {
        return ReadRequestResult::PayloadTooLarge;
    }

    let mut body_bytes = buf[header_end..].to_vec();
    while body_bytes.len() < content_length {
        let remaining = content_length - body_bytes.len();
        let to_read = remaining.min(chunk.len());
        let Ok(n) = stream.read(&mut chunk[..to_read]) else {
            return ReadRequestResult::Closed;
        };
        if n == 0 {
            break;
        }
        body_bytes.extend_from_slice(&chunk[..n]);
    }
    body_bytes.truncate(content_length);
    req.body_bytes = body_bytes;
    req.body = std::str::from_utf8(&req.body_bytes)
        .map(str::to_owned)
        .unwrap_or_default();
    ReadRequestResult::Ok(req)
}

/// Attachment routes accept raw image bodies up to 10 MiB; everything else is JSON-sized.
fn body_limit_for(path: &str) -> usize {
    match route(path) {
        Route::Attachments(_) | Route::DraftAttachment => MAX_ATTACHMENT_BODY_BYTES,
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
    Cancel(String),
    Merge(String),
    Compact(String),
    Rewind(String),
    Fork(String),
    Rename(String),
    Delete(String),
    Inbox(String),
    Steer(String),
    MergeQueue,
    WorkflowDetail(String),
    WorkflowEdit(String, WorkflowAction),
    GoalRun,
    Approve(String),
    Attachments(String),
    DraftAttachment,
    AttachmentFile(String, String),
    Settings,
    Memory,
    MemoryDetail(i64),
    MemoryUpdate(i64),
    MemoryDelete(i64),
    Keys,
    Files,
    Reload,
    Skills,
    SkillsRecommend,
    Maintenance,
    MaintenanceRun,
    MaintenanceConfig,
    Providers,
    Quota,
    Backlog,
    Costs,
    Performance,
    DiffReview(String),
    Retrospective(String),
    RetrospectiveSave(String),
    WorkflowValidate,
    NotFound,
}

fn route(path: &str) -> Route {
    match path {
        "/" => return Route::Index,
        "/api/status" => return Route::Status,
        "/api/config" => return Route::Config,
        "/api/runs" => return Route::Runs,
        "/api/runs/search" => return Route::RunsSearch,
        "/api/merge-queue" => return Route::MergeQueue,
        "/api/goal" => return Route::GoalRun,
        "/api/settings" => return Route::Settings,
        "/api/memory" => return Route::Memory,
        "/api/keys" => return Route::Keys,
        "/api/files" => return Route::Files,
        "/api/reload" => return Route::Reload,
        "/api/skills" => return Route::Skills,
        "/api/skills/recommend" => return Route::SkillsRecommend,
        "/api/maintenance" => return Route::Maintenance,
        "/api/maintenance/run" => return Route::MaintenanceRun,
        "/api/maintenance/config" => return Route::MaintenanceConfig,
        "/api/providers" => return Route::Providers,
        "/api/quota" => return Route::Quota,
        "/api/backlog" => return Route::Backlog,
        "/api/costs" => return Route::Costs,
        "/api/performance" => return Route::Performance,
        "/api/workflows/validate" => return Route::WorkflowValidate,
        "/api/attachments" => return Route::DraftAttachment,
        _ => {}
    }
    if let Some(rest) = path.strip_prefix("/api/memory/") {
        let mut parts = rest.split('/');
        let id_str = parts.next().unwrap_or_default();
        if let Ok(id) = id_str.parse::<i64>() {
            return match (parts.next(), parts.next()) {
                (None, _) => Route::MemoryDetail(id),
                (Some("update"), None) => Route::MemoryUpdate(id),
                (Some("delete"), None) => Route::MemoryDelete(id),
                _ => Route::NotFound,
            };
        }
        return Route::NotFound;
    }
    if let Some(rest) = path.strip_prefix("/api/attachments/") {
        let mut parts = rest.split('/');
        let bucket = parts.next().unwrap_or_default();
        let file = parts.next().unwrap_or_default();
        if !bucket.is_empty() && !file.is_empty() && parts.next().is_none() {
            return Route::AttachmentFile(bucket.to_owned(), file.to_owned());
        }
        return Route::NotFound;
    }
    if let Some(rest) = path.strip_prefix("/api/workflows/") {
        let mut parts = rest.split('/');
        let name = parts.next().unwrap_or_default();
        if dingo_core::config::validate_role_name(name).is_err() {
            return Route::NotFound;
        }
        return match (parts.next(), parts.next()) {
            (None, _) => Route::WorkflowDetail(name.to_owned()),
            (Some("save"), None) => Route::WorkflowEdit(name.to_owned(), WorkflowAction::Save),
            (Some("revert"), None) => Route::WorkflowEdit(name.to_owned(), WorkflowAction::Revert),
            _ => Route::NotFound,
        };
    }
    if let Some(rest) = path.strip_prefix("/api/runs/") {
        if let Some(run_id) = rest.strip_suffix("/attachments") {
            return Route::Attachments(run_id.to_owned());
        }
        if let Some(run_id) = rest.strip_suffix("/events") {
            return Route::Events(run_id.to_owned());
        }
        if let Some(run_id) = rest.strip_suffix("/diff-review") {
            return Route::DiffReview(run_id.to_owned());
        }
        if let Some(run_id) = rest.strip_suffix("/diff") {
            return Route::Diff(run_id.to_owned());
        }
        if let Some(run_id) = rest.strip_suffix("/retrospective/save") {
            return Route::RetrospectiveSave(run_id.to_owned());
        }
        if let Some(run_id) = rest.strip_suffix("/retrospective") {
            return Route::Retrospective(run_id.to_owned());
        }
        if let Some(run_id) = rest.strip_suffix("/details") {
            return Route::Details(run_id.to_owned());
        }
        if let Some(run_id) = rest.strip_suffix("/workflow") {
            return Route::RunWorkflow(run_id.to_owned());
        }
        if let Some(run_id) = rest.strip_suffix("/follow") {
            return Route::Follow(run_id.to_owned());
        }
        if let Some(run_id) = rest.strip_suffix("/cancel") {
            return Route::Cancel(run_id.to_owned());
        }
        if let Some(run_id) = rest.strip_suffix("/merge") {
            return Route::Merge(run_id.to_owned());
        }
        if let Some(run_id) = rest.strip_suffix("/compact") {
            return Route::Compact(run_id.to_owned());
        }
        if let Some(run_id) = rest.strip_suffix("/rewind") {
            return Route::Rewind(run_id.to_owned());
        }
        if let Some(run_id) = rest.strip_suffix("/fork") {
            return Route::Fork(run_id.to_owned());
        }
        if let Some(run_id) = rest.strip_suffix("/rename") {
            return Route::Rename(run_id.to_owned());
        }
        if let Some(run_id) = rest.strip_suffix("/delete") {
            return Route::Delete(run_id.to_owned());
        }
        if let Some(run_id) = rest.strip_suffix("/inbox") {
            if !run_id.is_empty() {
                return Route::Inbox(run_id.to_owned());
            }
            return Route::NotFound;
        }
        if let Some(run_id) = rest.strip_suffix("/steer") {
            if !run_id.is_empty() {
                return Route::Steer(run_id.to_owned());
            }
            return Route::NotFound;
        }
    }
    if let Some(req_id) = path.strip_prefix("/api/approvals/") {
        if !req_id.is_empty() && !req_id.contains('/') {
            return Route::Approve(req_id.to_owned());
        }
    }
    Route::NotFound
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

fn current_cwd() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn json_error(message: &str) -> String {
    serde_json::json!({ "error": message }).to_string()
}

// ---------------------------------------------------------------------------
// Daemon IPC Bridge
// ---------------------------------------------------------------------------

fn write_daemon_envelope(
    stream: &mut UnixStream,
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

fn daemon_call_once(
    data_dir: &Path,
    req_id: &str,
    ping_id: &str,
    payload: &[u8],
    timeout: Duration,
) -> Result<Vec<ServerMessage>, (bool, String)> {
    let mut stream = UnixStream::connect(socket_path(data_dir)).map_err(|e| {
        (
            is_transient_socket_error(&e),
            format!("cannot connect to dingo daemon: {e}"),
        )
    })?;
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    stream.write_all(payload).map_err(|e| {
        (
            is_transient_socket_error(&e),
            format!("daemon write failed: {e}"),
        )
    })?;
    stream.flush().map_err(|e| {
        (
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
                    return Err((true, "daemon closed socket before replying".into()));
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
                        return Err((false, message.clone()));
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
    Err((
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
        Err((true, _)) => {
            ensure_daemon(data_dir)?;
            daemon_call_once(data_dir, &req_id, &ping_id, payload.as_bytes(), timeout)
                .map_err(|(_, msg)| msg)
        }
        Err((false, msg)) => Err(msg),
    }
}

/// Collects currently pending permission approval requests from the running daemon.
fn fetch_pending_approvals(
    data_dir: &Path,
) -> (bool, Vec<ApprovalRequest>, Option<PermissionMode>) {
    if !is_daemon_running(data_dir) {
        return (false, Vec::new(), None);
    }
    let Ok(mut stream) = UnixStream::connect(socket_path(data_dir)) else {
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

fn api_status(data_dir: &Path) -> String {
    let (daemon_running, pending_approvals, active_mode) = fetch_pending_approvals(data_dir);
    let pending_approvals: Vec<_> = pending_approvals
        .into_iter()
        .map(|req| {
            let mut item = serde_json::json!(req);
            if let Ok(run) = resolve_run(data_dir, &req.run_id) {
                item["owner"] = serde_json::json!({
                    "name": run.display_name(), "project_root": run.project_root,
                    "role": run.role_name, "worker": run.worker.binary_name()
                });
            }
            item
        })
        .collect();
    let cwd = current_cwd();
    static STARTUP_BUILD_ID: OnceLock<String> = OnceLock::new();
    let web_update_available = std::env::current_exe()
        .ok()
        .map(|exe| {
            let startup_id = STARTUP_BUILD_ID
                .get_or_init(|| dingo_core::selfdev::build_id_for_path(&exe).unwrap_or_default());
            !startup_id.is_empty()
                && dingo_core::selfdev::check_installed_binary_update(&exe, startup_id)
                    .is_update_available()
        })
        .unwrap_or(false);
    let daemon_stale = daemon_running && crate::is_daemon_stale(data_dir);
    let update_available = web_update_available || daemon_stale;
    let active_runs = count_active_runs(data_dir);
    serde_json::json!({
        "daemon_running": daemon_running,
        "daemon_stale": daemon_stale,
        "permission_mode": active_mode.unwrap_or_else(||dingo_core::permissions::load_permission_policy(&cwd).mode),
        "cwd": cwd,
        "git_hash": env!("DINGO_GIT_HASH"),
        "update_available": update_available,
        "active_runs": active_runs,
        "pending_approvals": pending_approvals,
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
                "worker": r.worker.map(|w| w.binary_name()),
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

    let workers = [
        CliKind::Claude,
        CliKind::ClaudeOauth,
        CliKind::Agy,
        CliKind::Antigravity,
        CliKind::Codex,
        CliKind::OpenCode,
        CliKind::Refuseless,
        CliKind::Anthropic,
        CliKind::OpenAi,
        CliKind::OpenRouter,
        CliKind::DeepSeek,
        CliKind::Ollama,
    ]
    .iter()
    .map(|w| w.binary_name())
    .collect::<Vec<_>>();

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
    for role_name in ["orchestrator", "worker", "reviewer", "planner"] {
        let (mut rw, mut rm) = cfg.resolve_role_with_file(&project_root, role_name);
        let mut eff = cfg
            .roles
            .get(role_name)
            .and_then(|r| r.effort)
            .or(cfg.defaults.effort);
        if let Some(ov) = persisted_overrides.get(role_name) {
            if let Some(w) = ov.worker {
                if w != rw && ov.model.is_none() {
                    rm = None;
                }
                rw = w;
            }
            if let Some(ref m) = ov.model {
                let trimmed = m.trim();
                rm = (!trimmed.is_empty()).then(|| trimmed.to_owned());
            }
            if ov.effort.is_some() {
                eff = ov.effort;
            }
        }
        role_routing.insert(
            role_name.to_owned(),
            serde_json::json!({
                "worker": rw.binary_name(),
                "model": rm,
                "effort": eff,
            }),
        );
    }
    let (default_worker, default_model) = cfg.resolve_role_with_file(&project_root, "orchestrator");
    let cached_providers = cached_providers_snapshot();

    let souls = dingo_core::souls::discover_souls(&project_root);

    serde_json::json!({
        "cwd": project_root,
        "daemon_running": is_daemon_running(data_dir),
        "default_worker": default_worker.binary_name(),
        "default_model": default_model,
        "role_routing": role_routing,
        "providers": cached_providers,
        "default_workflow": cfg.default_workflow_name(),
        "workers": workers,
        "roles": roles,
        "workflows": workflows,
        "skills": skills,
        "souls": souls,
        "permission_modes": ["auto", "ask", "read-only"],
        "effort_levels": ["low", "medium", "high", "xhigh"],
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
    let home = std::env::var_os("HOME")?;
    let raw =
        std::fs::read_to_string(PathBuf::from(home).join(".codex").join("config.toml")).ok()?;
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

fn env_or_keychain(env_var: &str, provider: &str) -> bool {
    let in_env = std::env::var(env_var)
        .ok()
        .is_some_and(|v| !v.trim().is_empty());
    in_env || dingo_core::providers::read_provider_api_key(provider).is_some()
}

fn dedup_models(mut list: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    list.retain(|m| {
        let k = m.trim().to_ascii_lowercase();
        !k.is_empty() && seen.insert(k)
    });
    list
}

fn fallback_models_for(provider: &str) -> Vec<String> {
    let slice: &[&str] = match provider {
        "claude" | "claude-oauth" | "anthropic" => &[
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "claude-haiku-5-5",
            "claude-sonnet-4-5",
            "claude-opus-4-5",
        ],
        "codex" | "openai" => &["gpt-6.3-astra", "gpt-6-luna", "gpt-5.4", "o3", "o4-mini"],
        "agy" => &[
            "gemini-4-neon-high",
            "gemini-4-neon-xhigh",
            "gemini-4-carbon-high",
            "gemini-4-hydrogen-high",
            "claude-opus-5-5-high",
        ],
        "antigravity" => &[
            "gemini-3.8-flash-tiered",
            "gemini-3.5-flash-lite",
            "gemini-3-pro-high",
        ],
        "opencode" => &[
            "opencode-go/claude-haiku-5-5",
            "opencode-go/gpt-6-luna",
            "opencode-go/gemini-4-argon",
            "opencode-go/deepseek-v4-pro",
        ],
        "openrouter" => &[
            "anthropic/claude-sonnet-5-5",
            "openai/gpt-6.3-astra",
            "google/gemini-3-pro",
            "deepseek/deepseek-v4-pro",
        ],
        "deepseek" => &["deepseek-reasoner", "deepseek-chat"],
        "refuseless" => &[
            "deepseek-v4.1-flash-abliterated-fast",
            "deepseek-v4.1-flash-abliterated",
            "deepseek-v4.1-flash-fast",
            "kimi-k3.1-pro-abliterated",
            "kimi-k3.1-pro",
            "kimi-3.1-pro-fast",
            "glm-5.3-abliterated",
            "glm-5.3-flash-abliterated",
            "qwen4-35b-abliterated",
            "qwen4-35b",
            "minimax-m3.1-flash",
            "ergo-1.0",
        ],
        "ollama" => &["qwen2.5-coder:14b", "qwen2.5-coder:32b", "llama3.3"],
        _ => &[],
    };
    slice.iter().map(|s| (*s).to_owned()).collect()
}

fn probe_providers_catalog(data_dir: &Path) -> serde_json::Value {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let quota = crate::open_store(data_dir)
        .ok()
        .map(|store| dingo_core::quota::collect_quota_snapshot(&store));

    let has_claude_creds = home
        .as_ref()
        .is_some_and(|h| h.join(".claude").join(".credentials.json").is_file())
        || dingo_core::providers::resolve_claude_tokens().is_ok();
    let has_antigravity_creds = dingo_core::providers::resolve_antigravity_token().is_ok();
    let has_codex_auth = home
        .as_ref()
        .is_some_and(|h| h.join(".codex").join("auth.json").is_file())
        || std::env::var("OPENAI_API_KEY")
            .ok()
            .is_some_and(|v| !v.trim().is_empty());
    let codex_cfg_model = read_codex_configured_model();

    let ollama_up = TcpStream::connect_timeout(
        &SocketAddr::from(([127, 0, 0, 1], 11434)),
        Duration::from_millis(120),
    )
    .is_ok();

    let live_models = |provider_key: &str| -> Vec<String> {
        quota
            .as_ref()
            .and_then(|snap| snap.provider(provider_key))
            .map(|p| p.models.iter().map(|m| m.id.clone()).collect())
            .unwrap_or_default()
    };

    let agy_live = live_models("agy");
    let opencode_live = live_models("opencode");
    let antigravity_live = live_models("antigravity");

    let specs: &[(&str, &str)] = &[
        ("claude", "Claude Code CLI"),
        ("claude-oauth", "Claude OAuth"),
        ("codex", "Codex CLI"),
        ("opencode", "OpenCode CLI"),
        ("agy", "Antigravity CLI"),
        ("antigravity", "Antigravity OAuth"),
        ("anthropic", "Anthropic API"),
        ("openai", "OpenAI API"),
        ("openrouter", "OpenRouter"),
        ("deepseek", "DeepSeek API"),
        ("refuseless", "Refuseless"),
        ("ollama", "Ollama Local"),
    ];

    let mut entries = Vec::with_capacity(specs.len());
    for (id, label) in specs {
        let (available, status, mut models, is_live) = match *id {
            "claude" => {
                let cli = binary_on_path("claude");
                let ok =
                    cli && (has_claude_creds || env_or_keychain("ANTHROPIC_API_KEY", "anthropic"));
                let st = if ok {
                    "Logged in · CLI ready"
                } else if cli {
                    "CLI found · not logged in"
                } else {
                    "CLI not installed"
                };
                (ok, st.to_owned(), fallback_models_for("claude"), false)
            }
            "claude-oauth" => {
                let st = if has_claude_creds {
                    "Logged in · OAuth"
                } else {
                    "Not logged in"
                };
                (
                    has_claude_creds,
                    st.to_owned(),
                    fallback_models_for("claude-oauth"),
                    false,
                )
            }
            "codex" => {
                let cli = binary_on_path("codex");
                let ok = cli && has_codex_auth;
                let mut ms = Vec::new();
                if let Some(ref m) = codex_cfg_model {
                    ms.push(m.clone());
                }
                ms.extend(fallback_models_for("codex"));
                let st = match (ok, codex_cfg_model.as_deref()) {
                    (true, Some(m)) => format!("Logged in · {m}"),
                    (true, None) => "Logged in · CLI ready".to_owned(),
                    (false, _) if cli => "CLI found · not logged in".to_owned(),
                    _ => "CLI not installed".to_owned(),
                };
                (ok, st, ms, ok && codex_cfg_model.is_some())
            }
            "opencode" => {
                let cli = binary_on_path("opencode");
                let ok = cli && !opencode_live.is_empty();
                let st = if ok {
                    format!("Live · {} models", opencode_live.len())
                } else if cli {
                    "CLI found · no models".to_owned()
                } else {
                    "CLI not installed".to_owned()
                };
                let ms = if ok {
                    opencode_live.clone()
                } else {
                    fallback_models_for("opencode")
                };
                (ok, st, ms, ok)
            }
            "agy" => {
                let cli = binary_on_path("agy");
                let ok = cli && (!agy_live.is_empty() || has_antigravity_creds);
                let live = ok && !agy_live.is_empty();
                let st = if live {
                    format!("Live · {} models", agy_live.len())
                } else if ok {
                    "Logged in · CLI ready".to_owned()
                } else if cli {
                    "CLI found · not logged in".to_owned()
                } else {
                    "CLI not installed".to_owned()
                };
                let ms = if live {
                    agy_live.clone()
                } else {
                    fallback_models_for("agy")
                };
                (ok, st, ms, live)
            }
            "antigravity" => {
                let ok = has_antigravity_creds;
                let live = ok && !antigravity_live.is_empty();
                let st = if live {
                    format!("Live · {} models", antigravity_live.len())
                } else if ok {
                    "Logged in · OAuth".to_owned()
                } else {
                    "Not logged in".to_owned()
                };
                let ms = if live {
                    antigravity_live.clone()
                } else {
                    fallback_models_for("antigravity")
                };
                (ok, st, ms, live)
            }
            "anthropic" | "openai" | "openrouter" | "deepseek" | "refuseless" => {
                let env_var = match *id {
                    "anthropic" => "ANTHROPIC_API_KEY",
                    "openai" => "OPENAI_API_KEY",
                    "openrouter" => "OPENROUTER_API_KEY",
                    "deepseek" => "DEEPSEEK_API_KEY",
                    _ => "REFUSELESS_API_KEY",
                };
                let ok = env_or_keychain(env_var, id);
                (
                    ok,
                    if ok { "API key set" } else { "API key missing" }.to_owned(),
                    fallback_models_for(id),
                    false,
                )
            }
            "ollama" => (
                ollama_up,
                if ollama_up {
                    "Local server running"
                } else {
                    "Not running"
                }
                .to_owned(),
                fallback_models_for("ollama"),
                false,
            ),
            _ => (false, "Unavailable".to_owned(), Vec::new(), false),
        };
        models = dedup_models(models);
        entries.push(serde_json::json!({
            "id": id,
            "label": label,
            "available": available,
            "status": status,
            "live": is_live,
            "models": models,
        }));
    }

    serde_json::json!({ "providers": entries })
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
    payload.to_string()
}

fn run_json(run: &RunRecord) -> serde_json::Value {
    serde_json::json!({
        "id": run.id,
        "parent_run_id": run.parent_run_id,
        "name": run.display_name(),
        "status": run.status.as_str(),
        "role": run.role_name,
        "worker": run.worker.binary_name(),
        "routing": run.routing,
        "reviewer": run.reviewer.map(|r| r.binary_name()),
        "project_root": run.project_root,
        "prompt": run.prompt,
        "tokens": {
            "in": run.input_tokens,
            "out": run.output_tokens,
            "cache_read": run.cache_read_tokens,
            "cache_write": run.cache_write_tokens
        },
        "branch": run.branch_name,
        "base_branch": run.base_branch,
        "created_at_ms": run.created_at_ms,
        "updated_at_ms": run.updated_at_ms,
        "summary": run.summary,
        "error": run.error,
    })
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
    match store.list_runs(limit) {
        Ok(runs) => {
            let items: Vec<serde_json::Value> = runs.iter().map(run_json).collect();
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

fn api_events(data_dir: &Path, run_id: &str, after: Option<i64>) -> String {
    let run = match resolve_run(data_dir, run_id) {
        Ok(run) => run,
        Err(err) => return json_error(&err),
    };
    let store = match crate::open_store(data_dir) {
        Ok(store) => store,
        Err(err) => return json_error(&err),
    };
    let events = match after {
        Some(seq) => store.list_events_after(&run.id, seq),
        None => store.list_events(&run.id),
    };
    match events {
        Ok(mut events) => {
            let truncated = events.len() > MAX_EVENTS_PER_RESPONSE;
            if truncated {
                if after.is_none() {
                    let drop_count = events.len() - MAX_EVENTS_PER_RESPONSE;
                    events.drain(..drop_count);
                } else {
                    events.truncate(MAX_EVENTS_PER_RESPONSE);
                }
            }
            serde_json::json!({ "run_id": run.id, "events": events, "truncated": truncated })
                .to_string()
        }
        Err(err) => json_error(&err.to_string()),
    }
}

fn map_inbox_io_err(err: std::io::Error) -> (u16, String) {
    let status = if err.kind() == std::io::ErrorKind::InvalidInput {
        400
    } else {
        500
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
    let message = match enqueue_message(
        data_dir,
        run_id,
        &message_id,
        DeliveryLane::Steer,
        &text,
        wake_on_restart,
        now_ms(),
    ) {
        Ok(message) => message,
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

fn collect_run_diff(run: &RunRecord) -> Result<String, String> {
    match (run.base_branch.as_deref(), run.branch_name.as_deref()) {
        (Some(base), Some(branch)) => diff_worktree_branch(&run.project_root, base, branch, false)
            .map(|diff| truncate_diff_utf8(diff, MAX_DIFF_BYTES))
            .map_err(|err| err.to_string()),
        _ => Ok(String::new()),
    }
}

fn api_diff(data_dir: &Path, run_id: &str, summary: bool) -> String {
    let run = match resolve_run(data_dir, run_id) {
        Ok(run) => run,
        Err(err) => return json_error(&err),
    };
    if summary {
        let files = match (run.base_branch.as_deref(), run.branch_name.as_deref()) {
            (Some(base), Some(branch)) => {
                match branch_file_stats(&run.project_root, base, branch) {
                    Ok(files) => files,
                    Err(err) => return json_error(&err.to_string()),
                }
            }
            _ => Vec::new(),
        };
        return serde_json::json!({ "run_id": run.id, "files": files }).to_string();
    }
    let diff = match collect_run_diff(&run) {
        Ok(diff) => diff,
        Err(err) => return json_error(&err),
    };
    serde_json::json!({ "run_id": run.id, "diff": diff }).to_string()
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
    serde_json::json!({
        "run_id": run.id,
        "verifications": verifications,
        "todos": todos,
        "checkpoints": checkpoints,
    })
    .to_string()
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

fn schedule_web_self_reload(port: u16) {
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(180));
        let target_exe = std::env::current_exe().ok().map(|cur| {
            match dingo_core::selfdev::check_installed_binary_update(&cur, "") {
                dingo_core::selfdev::BuildStatus::Updated { path, .. } => path,
                _ => cur,
            }
        });
        let Some(exe) = target_exe else {
            return;
        };
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            let _ = std::process::Command::new(exe)
                .args(["web", "--port", &port.to_string()])
                .exec();
        }
    });
}

fn api_list_files(query: &str) -> String {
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
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(&project_root)
        .args(["ls-files", "--cached", "--others", "--exclude-standard"])
        .output();
    let files: Vec<String> = match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
            .lines()
            .filter(|line| !line.is_empty())
            .filter(|line| q.is_empty() || line.to_ascii_lowercase().contains(&q))
            .take(limit)
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    };
    serde_json::json!({ "files": files }).to_string()
}

fn api_quota(data_dir: &Path, query: &str) -> String {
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

fn api_run_workflow_graph(data_dir: &Path, run_id: &str) -> String {
    let store = match crate::open_store(data_dir) {
        Ok(store) => store,
        Err(err) => return json_error(&err),
    };
    let workflow = match store.find_workflow_run_for_session(run_id) {
        Ok(wf) => wf,
        Err(err) => return json_error(&err.to_string()),
    };
    let Some(wf) = workflow else {
        return serde_json::json!({ "workflow": null }).to_string();
    };
    let now = dingo_core::clock::now_ms();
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
        "workflow": {
            "id": wf.id,
            "workflow_name": wf.workflow_name,
            "task": wf.task,
            "status": wf.status,
            "created_at_ms": wf.created_at_ms,
            "finished_at_ms": wf.finished_at_ms,
            "steps": steps,
        }
    })
    .to_string()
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

    let result = if q.trim().is_empty() {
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
            serde_json::json!({
                "project_root": project_root,
                "memories": enriched,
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

fn parse_cli_kind(raw: &str) -> Option<CliKind> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() || s == "default" {
        return None;
    }
    serde_json::from_value::<CliKind>(serde_json::Value::String(s)).ok()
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

fn api_start_run(data_dir: &Path, body: &str) -> (u16, String) {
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
    let project_root = val
        .get("project_root")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(current_cwd);
    let worker = val
        .get("worker")
        .and_then(|v| v.as_str())
        .and_then(parse_cli_kind);
    let reviewer = val
        .get("reviewer")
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
        .map(str::to_owned);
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

    let req = ClientRequest::Start {
        project_root,
        prompt,
        worker,
        reviewer,
        no_review,
        auto_merge,
        parent_run_id,
        role_name,
        isolated_worktree,
        model,
    };

    match daemon_call(data_dir, req, Duration::from_secs(10)) {
        Ok(msgs) => {
            let run_id = msgs.into_iter().find_map(|m| match m {
                ServerMessage::Started { run_id } => Some(run_id),
                _ => None,
            });
            (
                201,
                serde_json::json!({ "ok": true, "run_id": run_id }).to_string(),
            )
        }
        Err(err) => (500, json_error(&err)),
    }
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
                prompt,
                no_review,
            }
        }
        Some(_) => return (400, json_error("Invalid message_id")),
        None => ClientRequest::Follow {
            run_id: run.id.clone(),
            prompt,
            no_review,
        },
    };
    match daemon_call(data_dir, req, Duration::from_secs(10)) {
        Ok(_) => (
            200,
            serde_json::json!({ "ok": true, "run_id": run.id }).to_string(),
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
            (
                200,
                serde_json::json!({ "ok": true, "run_id": run.id, "summary": summary }).to_string(),
            )
        }
        Err(err) => (500, json_error(&err)),
    }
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
    let run = match resolve_run(data_dir, run_id) {
        Ok(r) => r,
        Err(err) => return (404, json_error(&err)),
    };
    match daemon_call(
        data_dir,
        ClientRequest::Rewind {
            run_id: run.id.clone(),
            steps,
        },
        Duration::from_secs(15),
    ) {
        Ok(msgs) => {
            let info = msgs.into_iter().find_map(|m| match m {
                ServerMessage::Rewound {
                    commit_sha, label, ..
                } => Some((commit_sha, label)),
                _ => None,
            });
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
                ServerMessage::Forked { new_run, .. } => Some(run_json(&new_run)),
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
        Ok(_) => (
            200,
            serde_json::json!({ "ok": true, "run_id": run.id }).to_string(),
        ),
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

    match daemon_call(
        data_dir,
        ClientRequest::RunWorkflow {
            project_root,
            workflow_name,
            task,
            parent_run_id,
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
    let worker = val
        .get("worker")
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
            worker,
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

    if let Some(eff_val) = val.get("effort") {
        let effort = eff_val.as_str().and_then(parse_effort_level);
        if !eff_val.is_null() && effort.is_none() {
            return (400, json_error("invalid effort"));
        }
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

    if let Some(enabled) = val.get("reviewer_enabled").and_then(|v| v.as_bool()) {
        if let Err(err) = daemon_call(
            data_dir,
            ClientRequest::SetReviewerEnabled { enabled },
            Duration::from_secs(5),
        ) {
            return (500, json_error(&err));
        }
        applied.push("reviewer_enabled");
    }

    if let Some(rm) = val.get("role_model").and_then(|v| v.as_object()) {
        let role = rm
            .get("role")
            .and_then(|v| v.as_str())
            .unwrap_or("orchestrator")
            .to_owned();
        let worker = rm
            .get("worker")
            .and_then(|v| v.as_str())
            .and_then(parse_cli_kind);
        if rm.get("worker").is_some_and(|v| !v.is_null()) && worker.is_none() {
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
                Some(run) if role.eq_ignore_ascii_case(&run.role_name) => {
                    let Some(worker) = worker else {
                        return (400, json_error("invalid backend"));
                    };
                    ClientRequest::SetRunModel {
                        run_id: run.id.clone(),
                        worker,
                        model,
                    }
                }
                _ => ClientRequest::SetRoleModel {
                    role,
                    worker,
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

fn api_list_keys() -> String {
    const PROVIDERS: &[(&str, &str)] = &[
        ("refuseless", "REFUSELESS_API_KEY"),
        ("openai", "OPENAI_API_KEY"),
        ("openrouter", "OPENROUTER_API_KEY"),
        ("deepseek", "DEEPSEEK_API_KEY"),
    ];
    let keys: Vec<serde_json::Value> = PROVIDERS
        .iter()
        .map(|(name, env_var)| {
            let in_env = std::env::var(env_var)
                .ok()
                .is_some_and(|v| !v.trim().is_empty());
            let in_keychain = dingo_core::providers::read_provider_api_key(name).is_some();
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
    let provider = match raw_provider.as_str() {
        "refuseless" | "refuse-less" => "refuseless",
        "openai" => "openai",
        "openrouter" => "openrouter",
        "deepseek" => "deepseek",
        other => {
            return (
                400,
                json_error(&format!(
                    "unknown provider '{other}' (supported: refuseless, openai, openrouter, deepseek)"
                )),
            );
        }
    };
    let clear = val.get("clear").and_then(|v| v.as_bool()).unwrap_or(false);
    if clear {
        return match dingo_core::providers::delete_provider_api_key(provider) {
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
    match dingo_core::providers::write_provider_api_key(provider, api_key) {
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
    let prompt_preview = format_prioritized_skills_prompt(&skills, &prefs, 12);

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
    Ok(serde_json::json!({
        "project_root": project_root,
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
    let cfg = match load_maintenance_config(&project_root) {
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
    match store.add_memory(
        &project_root,
        run_id,
        kind,
        &title,
        &mem_body,
        &tags,
        &files,
        pinned,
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
    save_attachment(data_dir, &run.id, bytes)
}

/// Saves raw image bytes for the new-session draft (`/api/attachments`).
fn api_draft_attachment(data_dir: &Path, bytes: &[u8]) -> (u16, String) {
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

fn load_parsed_diff_and_review(
    data_dir: &Path,
    run_id: &str,
) -> Result<(Vec<DiffFile>, DiffReviewState), (u16, String)> {
    if !is_valid_diff_review_run_id(run_id) {
        return Err((
            400,
            json_error("invalid run_id: use ASCII letters, digits, '-' or '_'"),
        ));
    }
    let run = resolve_run_checked(data_dir, run_id)?;
    let diff = collect_run_diff(&run).map_err(|err| (500, json_error(&err)))?;
    let files = parse_unified_diff(&diff);
    let state = load_diff_review(data_dir, &run.id).map_err(map_diff_review_io_err)?;
    Ok((files, state))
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
    let (files, state) = match load_parsed_diff_and_review(data_dir, run_id) {
        Ok(pair) => pair,
        Err(err) => return err,
    };
    let summary = summarize_review(&files, &state);
    (
        200,
        serde_json::json!({
            "files": files,
            "state": state,
            "summary": summary,
        })
        .to_string(),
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

    let (files, mut state) = match load_parsed_diff_and_review(data_dir, run_id) {
        Ok(pair) => pair,
        Err(err) => return err,
    };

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
                state.file_decisions.insert(fp.clone(), dec);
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

    state.updated_at_ms = now_ms();
    if let Err(err) = save_diff_review(data_dir, &state) {
        return map_diff_review_io_err(err);
    }
    let summary = summarize_review(&files, &state);
    (
        200,
        serde_json::json!({
            "state": state,
            "summary": summary,
        })
        .to_string(),
    )
}

fn compute_run_retrospective(
    data_dir: &Path,
    run_id: &str,
) -> Result<(RunRecord, RetrospectiveProposal, String), (u16, String)> {
    let run = resolve_run_checked(data_dir, run_id)?;
    let store = crate::open_store(data_dir).map_err(|err| (500, json_error(&err)))?;
    let mut events = store
        .list_events(&run.id)
        .map_err(|err| (500, json_error(&err.to_string())))?;
    if events.len() > RETROSPECTIVE_EVENT_LIMIT {
        let drop_count = events.len() - RETROSPECTIVE_EVENT_LIMIT;
        events.drain(..drop_count);
    }
    let proposal = generate_retrospective(&run, &events);
    let markdown = format_retrospective_memory(&proposal);
    Ok((run, proposal, markdown))
}

fn api_get_retrospective(data_dir: &Path, run_id: &str) -> (u16, String) {
    match compute_run_retrospective(data_dir, run_id) {
        Ok((_run, proposal, markdown)) => (
            200,
            serde_json::json!({
                "proposal": proposal,
                "markdown": markdown,
            })
            .to_string(),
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
mod tests {
    use super::*;
    use std::net::SocketAddr;
    use std::path::PathBuf;

    use dingo_core::adapter::{AgentEvent, CliKind};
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
            r#"{"role_model":{"role":"worker","worker":"not-a-backend"}}"#,
        );
        assert_eq!(status, 400);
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
        assert!(matches!(route("/api/goal"), Route::GoalRun));
        assert!(matches!(route("/api/approvals/req-1"), Route::Approve(id) if id == "req-1"));
        assert!(matches!(route("/api/attachments"), Route::DraftAttachment));
        assert!(matches!(route("/api/runs/x/attachments"), Route::Attachments(id) if id == "x"));
        assert!(matches!(route("/api/settings"), Route::Settings));
        assert!(matches!(route("/api/memory"), Route::Memory));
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
            "id=\"composer-queue\"",
            "id=\"composer-queue-list\"",
            "dingo.composer.queue.v1",
            "RUN_BUSY_STATUSES",
            "function enqueueMessage(",
            "function flushQueues(",
            "Queued",
            "Sending…",
            "Delivery unverified",
        ] {
            assert!(
                INDEX_HTML.contains(needle),
                "web UI must ship the queue contract: {needle}"
            );
        }
        let queue = INDEX_HTML
            .find("id=\"composer-queue\"")
            .expect("queue host");
        let input = INDEX_HTML
            .find("id=\"main-input\"")
            .expect("composer input");
        assert!(
            queue < input,
            "the queue must render above the composer input"
        );
        assert!(
            INDEX_HTML.contains("localStorage.setItem(QUEUE_STORAGE_KEY"),
            "queued messages must survive a reload"
        );
        assert!(
            INDEX_HTML.contains("var mode = canStop ? 'stop' : (busy ? 'queue' : 'send')")
                && INDEX_HTML.contains("mode === 'queue' ? 'Queue message' : 'Send message'"),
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

        assert!(
            stop_background_server().expect("stop running server"),
            "running server must report stopped"
        );
        // The port is released by the time stop returns, so it can be rebound at once.
        let rebound = TcpListener::bind(addr).expect("port is free right after stop");
        drop(rebound);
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
            id: "run1234567890abcd".to_owned(),
            parent_run_id: None,
            role_name: "worker".to_owned(),
            project_root: PathBuf::from("/tmp/dummy"),
            prompt: "test prompt".to_owned(),
            worker: CliKind::OpenCode,
            reviewer: None,
            status: RunStatus::Completed,
            merge_policy: MergePolicy::ManualApproval,
            input_tokens: 10,
            output_tokens: 20,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            session_id: None,
            compacted_context: None,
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
                "worker",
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

    fn start_server(data_dir: &Path) -> SocketAddr {
        let listener = bind_listener(0).expect("bind ephemeral");
        let addr = listener.local_addr().expect("local addr");
        let data_dir = data_dir.to_path_buf();
        thread::spawn(move || serve(listener, &data_dir));
        addr
    }

    fn raw_request(addr: SocketAddr, host: &str, path: &str) -> String {
        let mut stream = TcpStream::connect(addr).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set timeout");
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
        )
        .expect("write request");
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
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set timeout");
        let origin_hdr = origin
            .map(|o| format!("Origin: {o}\r\n"))
            .unwrap_or_default();
        write!(
            stream,
            "POST {path} HTTP/1.1\r\nHost: {host}\r\n{origin_hdr}Content-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .expect("write post head");
        stream.write_all(body).expect("write post body");
        let mut out = String::new();
        stream.read_to_string(&mut out).expect("read response");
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
    fn api_inbox_and_steer_roundtrip_over_tcp() {
        let dir = temp_data_dir("inbox-steer");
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
            r#"{"id":"msg-1","body":"  focus on tests  ","wake_on_restart":true}"#,
        );
        assert!(posted.starts_with("HTTP/1.1 200"), "resp: {posted}");
        let body = json_body(&posted);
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
                run.updated_at_ms = index as i64;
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
        assert!(cfg.contains("\"workers\""), "cfg: {cfg}");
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
        assert!(resp.contains(&saved.display().to_string()), "resp: {resp}");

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
        assert!(
            INDEX_HTML.contains("<span class=\"btn-label\">"),
            "toolbar labels must collapse before they collide at 390px"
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
            INDEX_HTML.contains("row.setAttribute('role', 'treeitem')"),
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
                && INDEX_HTML.contains(r#"for="effort-select""#),
            "the toolbar settings labels must name their selects"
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
        edit["spec"]["steps"][0]["worker"] = "codex".into();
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
        assert_eq!(loaded.steps[0].worker, Some(CliKind::Codex));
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
                role: "planner".into(),
                depends_on: vec![],
                wave: 0,
                ord: 0,
            },
            dingo_core::store::NewWorkflowStep {
                step_id: "audit_a".into(),
                role: "reviewer".into(),
                depends_on: vec!["plan".into()],
                wave: 1,
                ord: 1,
            },
            dingo_core::store::NewWorkflowStep {
                step_id: "audit_b".into(),
                role: "reviewer".into(),
                depends_on: vec!["plan".into()],
                wave: 1,
                ord: 2,
            },
            dingo_core::store::NewWorkflowStep {
                step_id: "merge".into(),
                role: "worker".into(),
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
        let run_res = raw_post(
            addr,
            &host,
            Some(&origin),
            "/api/maintenance/run",
            &run_body,
        );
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
        run_a.worker = CliKind::Claude;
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
        run_b.worker = CliKind::Codex;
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
        assert_eq!(
            post_file_json["state"]["file_decisions"]["notes.txt"],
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
                "worker",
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
                    "role": "planner",
                    "prompt_template": "Plan {{task}}",
                    "depends_on": []
                },
                {
                    "id": "impl_a",
                    "role": "worker",
                    "prompt_template": "Build A for {{task}}",
                    "depends_on": ["plan"]
                },
                {
                    "id": "impl_b",
                    "role": "worker",
                    "prompt_template": "Build B for {{task}}",
                    "depends_on": ["plan"]
                },
                {
                    "id": "review",
                    "role": "reviewer",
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
                        "role": "worker",
                        "prompt_template": "Step A",
                        "depends_on": ["b"]
                    },
                    {
                        "id": "b",
                        "role": "worker",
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
}
