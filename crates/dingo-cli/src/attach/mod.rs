//! Multi-session, multi-subagent interactive TUI client (`dingo` / `dingo attach`).

pub(crate) use dingo_core::transport::LocalStream;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyModifiers};
use dingo_core::adapter::{AgentEvent, CliKind};
use dingo_core::config::{discover_roles, ProjectConfig};
use dingo_core::docs::{check_project_docs, load_docs_gate, resolve_docs_gate};
use dingo_core::engine::{RunProgress, RunStatus};
use dingo_core::goals::{format_goal_iteration_summary, GoalIterationOutcome};
use dingo_core::mcp::discover_mcp_servers;
use dingo_core::permissions::{load_permission_policy, ApprovalRequest, PermissionMode};
use dingo_core::quota::{format_header_quota_badge, format_quota_lines, QuotaSnapshot};
use dingo_core::server::{compute_cache_hit_pct, socket_path, ClientRequest, ServerMessage};
use dingo_core::skills::{discover_skills, load_skill};
use dingo_core::store::{MemoryKind, RunRecord, StoredEvent, TodoStatus};
use dingo_core::workflows::{discover_workflows, load_workflow};
use dingo_core::workspace::VerificationResult;
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap};

use crate::tui::{PanicHookGuard, TerminalGuard};

mod art;
mod clipboard;
mod commands;
mod filerefs;
mod input;
mod keys;
mod login;
mod mouse;
mod paste_image;
mod protocol;
mod state;
mod text;
mod theme;
mod transcript;
mod tree;
mod view;

pub(crate) use self::art::*;
pub(crate) use self::clipboard::*;
pub(crate) use self::commands::*;
pub(crate) use self::filerefs::*;
pub(crate) use self::input::*;
pub(crate) use self::keys::*;
pub(crate) use self::login::*;
pub(crate) use self::mouse::*;
pub(crate) use self::paste_image::*;
pub(crate) use self::protocol::*;
pub(crate) use self::state::*;
pub(crate) use self::text::*;
pub(crate) use self::transcript::*;
pub(crate) use self::tree::*;
pub(crate) use self::view::*;

/// Exponential backoff schedule for daemon reconnects.
fn reconnect_backoff(attempt: u32) -> Duration {
    match attempt {
        0 | 1 => Duration::from_millis(250),
        2 => Duration::from_millis(500),
        3 => Duration::from_secs(1),
        4 => Duration::from_secs(2),
        _ => Duration::from_secs(5),
    }
}

/// Spawns a reader thread that forwards decoded daemon messages over `tx`.
fn spawn_reader(stream: LocalStream, tx: mpsc::Sender<ReaderMsg>) {
    thread::spawn(move || {
        let reader = BufReader::new(stream);
        for line in reader.lines() {
            match line {
                Ok(raw) => {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if let Some(msg) = decode_server_line(trimmed) {
                        if tx.send(ReaderMsg::Server(Box::new(msg))).is_err() {
                            return;
                        }
                    }
                }
                Err(err) => {
                    let _ = tx.send(ReaderMsg::Disconnected(err.to_string()));
                    return;
                }
            }
        }
        let _ = tx.send(ReaderMsg::Disconnected(
            "daemon closed connection".to_owned(),
        ));
    });
}

/// Connects to the running Dingo daemon and launches the interactive multi-subagent TUI.
pub fn run_attach(project_root: &Path, data_dir: &Path) -> Result<(), String> {
    let sock = socket_path(data_dir);
    let stream = LocalStream::connect(&sock)
        .map_err(|e| format!("cannot connect to daemon at {}: {e}", sock.display()))?;
    configure_write_timeout(&stream)?;
    let mut writer = stream
        .try_clone()
        .map_err(|e| format!("cannot clone daemon socket: {e}"))?;
    let _ = configure_write_timeout(&writer);

    let (tx, rx) = mpsc::channel::<ReaderMsg>();
    spawn_reader(stream, tx.clone());

    let default_worker = ProjectConfig::load_from_dir(project_root)
        .ok()
        .flatten()
        .map(|cfg| cfg.defaults.worker())
        .unwrap_or_else(dingo_core::config::default_worker);

    // Install the terminal-restoring panic hook before raw mode is enabled.
    let _panic_hook = PanicHookGuard::install();
    let mut guard = TerminalGuard::enter().map_err(|e| format!("TUI init error: {e}"))?;
    let mut state = AttachState::new(project_root.to_path_buf(), default_worker)
        .with_data_dir(data_dir.to_path_buf());

    if !state.send_or_warn(&mut writer, &ClientRequest::Snapshot { limit: Some(200) }) {
        return Err(state
            .status_msg
            .take()
            .unwrap_or_else(|| "cannot reach Dingo daemon".to_owned()));
    }
    state.send_or_warn(&mut writer, &ClientRequest::GetQuota { refresh: false });

    let mut reconnect_attempt: u32 = 0;
    let mut next_reconnect_at: Option<Instant> = None;
    let mut last_spinner = Instant::now();
    let mut last_mascot = Instant::now();

    loop {
        while let Ok(msg) = rx.try_recv() {
            match msg {
                ReaderMsg::Server(server_msg) => {
                    state.apply_server_message(*server_msg, &mut writer)
                }
                ReaderMsg::Disconnected(reason) => {
                    if !state.reconnecting {
                        state.connected = false;
                        state.reconnecting = true;
                        state.banner = Some(format!("Disconnected: {reason}"));
                        state.dirty = true;
                        reconnect_attempt = 0;
                        next_reconnect_at = Some(Instant::now());
                    }
                }
            }
        }

        // Spin the activity indicator only while a run is active so an idle
        // TUI stays redraw-free.
        if !state.active_run_ids.is_empty() && last_spinner.elapsed() >= Duration::from_millis(200)
        {
            state.spinner_frame = state.spinner_frame.wrapping_add(1);
            state.dirty = true;
            last_spinner = Instant::now();
        }
        if last_mascot.elapsed() >= Duration::from_millis(700) {
            state.mascot_frame = state.mascot_frame.wrapping_add(1);
            if state.is_subagent_pane_visible(state.last_terminal_width)
                && matches!(state.subagent_view, SubagentViewMode::Graph)
            {
                state.dirty = true;
            }
            last_mascot = Instant::now();
        }

        if state.reconnecting {
            let now = Instant::now();
            let due = next_reconnect_at.map(|at| now >= at).unwrap_or(true);
            if due {
                match LocalStream::connect(&sock) {
                    Ok(stream) => {
                        let _ = configure_write_timeout(&stream);
                        match stream.try_clone() {
                            Ok(cloned) => {
                                writer = cloned;
                                let _ = configure_write_timeout(&writer);
                                spawn_reader(stream, tx.clone());
                                state.connected = true;
                                state.reconnecting = false;
                                state.status_msg = None;
                                state.banner = Some("Reconnected to daemon".to_owned());
                                state.dirty = true;
                                reconnect_attempt = 0;
                                next_reconnect_at = None;
                                state.loaded_runs.clear();
                                state.pending_approvals.clear();
                                state.send_or_warn(
                                    &mut writer,
                                    &ClientRequest::Snapshot { limit: Some(200) },
                                );
                                if let Some(run_id) = state.selected_run_id() {
                                    state.loaded_runs.insert(run_id.clone());
                                    state.send_or_warn(
                                        &mut writer,
                                        &ClientRequest::GetEvents { run_id },
                                    );
                                }
                            }
                            Err(err) => {
                                state.banner = Some(format!("Reconnect failed: {err}"));
                                state.dirty = true;
                                reconnect_attempt = reconnect_attempt.saturating_add(1);
                                next_reconnect_at =
                                    Some(Instant::now() + reconnect_backoff(reconnect_attempt));
                            }
                        }
                    }
                    Err(err) => {
                        reconnect_attempt = reconnect_attempt.saturating_add(1);
                        let delay = reconnect_backoff(reconnect_attempt);
                        state.banner = Some(format!(
                            "Reconnecting to daemon (attempt {reconnect_attempt}) in {}ms: {err}",
                            delay.as_millis()
                        ));
                        state.dirty = true;
                        next_reconnect_at = Some(Instant::now() + delay);
                    }
                }
            }
        }

        // Banners are transient: drop one that has been visible for 8 seconds.
        state.expire_banner_if_stale(Instant::now());

        if state.dirty {
            guard
                .terminal
                .draw(|frame| draw_attach_ui(frame, &mut state))
                .map_err(|e| format!("TUI draw error: {e}"))?;
            state.dirty = false;
        }

        let poll_delay = if state.reconnecting {
            Duration::from_millis(50)
        } else {
            Duration::from_millis(100)
        };
        if event::poll(poll_delay).map_err(|e| format!("TUI poll error: {e}"))? {
            match event::read().map_err(|e| format!("TUI read error: {e}"))? {
                Event::Key(key) => {
                    state.dirty = true;
                    if handle_key_event(key, &mut state, &mut writer) {
                        break;
                    }
                }
                Event::Paste(text) => {
                    state.dirty = true;
                    let cleaned = text.replace("\r\n", " ").replace(['\r', '\n'], " ");
                    if state.login.is_some() {
                        login_paste(&mut state, &cleaned);
                    } else if state.pending_approvals.is_empty()
                        && state.confirm_merge.is_none()
                        && state.confirm_delete.is_none()
                        && state.confirm_rewind.is_none()
                    {
                        match state.focus {
                            FocusPane::Sessions if state.session_search_editing => {
                                state.session_query.insert_str(&cleaned);
                                keys::snap_selection_to_filter(&mut state, &mut writer);
                            }
                            FocusPane::Subagent
                                if matches!(state.subagent_view, SubagentViewMode::Chat(_)) =>
                            {
                                state.subagent_input.insert_str(&cleaned);
                            }
                            _ => {
                                state.history_idx = None;
                                state.slash_selected_idx = 0;
                                state.slash_dismissed = false;
                                state.input_buf.insert_str(&cleaned);
                                if state.focus == FocusPane::Sessions {
                                    state.focus = FocusPane::Chat;
                                    state.banner = None;
                                }
                            }
                        }
                    }
                }
                Event::Resize(_, _) => {
                    state.dirty = true;
                }
                Event::Mouse(mouse) => {
                    state.dirty = true;
                    handle_mouse_event(&mut state, mouse, &mut writer);
                }
                _ => {}
            }
        }
    }

    drop(guard);
    Ok(())
}

#[cfg(test)]
mod tests;
