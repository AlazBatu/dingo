//! Native `ratatui` terminal interface for live orchestration runs.

use std::io::{self, Stdout};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, Once};
use std::thread;
use std::time::{Duration, Instant};

use crossterm::cursor::Show;
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use dingo_core::adapter::{adapter_for_with_model_effort, AgentEvent, CliKind};
use dingo_core::config::EffortLevel;
use dingo_core::engine::{RunOptions, RunProgress, RunStatus};
use dingo_core::server::compute_cache_hit_pct;
use dingo_core::store::{RunRecord, SqliteStore};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use ratatui::Terminal;

const CANCEL_JOIN_TIMEOUT: Duration = Duration::from_secs(5);
const ENGINE_DISCONNECTED_MSG: &str = "Engine thread terminated unexpectedly (disconnected)";

static PANIC_HOOK_INSTALLED: Once = Once::new();
static ACTIVE_TERMINAL_GUARDS: AtomicUsize = AtomicUsize::new(0);

fn restore_terminal() {
    let _ = disable_raw_mode();
    let _ = execute!(
        io::stdout(),
        DisableBracketedPaste,
        DisableMouseCapture,
        LeaveAlternateScreen,
        Show
    );
}

fn install_terminal_panic_hook() {
    PANIC_HOOK_INSTALLED.call_once(|| {
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |panic_info| {
            if ACTIVE_TERMINAL_GUARDS.load(Ordering::SeqCst) > 0 {
                restore_terminal();
            }
            prev_hook(panic_info);
        }));
    });
}

#[allow(deprecated)] // `PanicInfo` is the MSRV-compatible alias for `PanicHookInfo`.
type PanicHook = Box<dyn Fn(&std::panic::PanicInfo<'_>) + Sync + Send + 'static>;

/// Installs a terminal-restoring panic hook for the duration of its lifetime and
/// restores the previously installed hook on drop.
pub(crate) struct PanicHookGuard {
    previous: Arc<Mutex<Option<PanicHook>>>,
}

impl PanicHookGuard {
    pub(crate) fn install() -> Self {
        let previous: Arc<Mutex<Option<PanicHook>>> =
            Arc::new(Mutex::new(Some(std::panic::take_hook())));
        let previous_for_hook = Arc::clone(&previous);
        std::panic::set_hook(Box::new(move |panic_info| {
            restore_terminal();
            let prev = previous_for_hook
                .lock()
                .ok()
                .and_then(|mut slot| slot.take());
            if let Some(prev) = prev {
                prev(panic_info);
            }
        }));
        Self { previous }
    }
}

impl Drop for PanicHookGuard {
    fn drop(&mut self) {
        let prev = self.previous.lock().ok().and_then(|mut slot| slot.take());
        if let Some(prev) = prev {
            std::panic::set_hook(prev);
        }
    }
}

pub(crate) struct TerminalGuard {
    pub(crate) terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl TerminalGuard {
    pub(crate) fn enter() -> io::Result<Self> {
        install_terminal_panic_hook();
        enable_raw_mode()?;
        ACTIVE_TERMINAL_GUARDS.fetch_add(1, Ordering::SeqCst);
        let mut stdout = io::stdout();
        if let Err(err) = execute!(
            stdout,
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste
        ) {
            restore_terminal();
            ACTIVE_TERMINAL_GUARDS.fetch_sub(1, Ordering::SeqCst);
            return Err(err);
        }
        let backend = CrosstermBackend::new(stdout);
        match Terminal::new(backend) {
            Ok(terminal) => Ok(Self { terminal }),
            Err(err) => {
                restore_terminal();
                ACTIVE_TERMINAL_GUARDS.fetch_sub(1, Ordering::SeqCst);
                Err(err)
            }
        }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(
            self.terminal.backend_mut(),
            DisableBracketedPaste,
            DisableMouseCapture,
            LeaveAlternateScreen,
            Show
        );
        let _ = self.terminal.show_cursor();
        ACTIVE_TERMINAL_GUARDS.fetch_sub(1, Ordering::SeqCst);
    }
}

#[allow(clippy::large_enum_variant)]
enum UiMsg {
    Progress(RunProgress),
    Finished(Result<RunRecord, String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyAction {
    Continue,
    Quit,
    ForceQuit,
}

#[derive(Clone, Copy)]
enum LogTag {
    Status,
    Worktree,
    Worker,
    Reviewer,
    Verify,
    Error,
}

struct TuiState {
    prompt: String,
    worker: CliKind,
    reviewer: Option<CliKind>,
    status: RunStatus,
    attempt: u32,
    max_attempts: u32,
    branch: Option<String>,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    logs: Vec<(LogTag, String)>,
    scroll: usize,
    last_max_scroll: usize,
    auto_scroll: bool,
    cancelling_since: Option<Instant>,
    exit_on_finish: bool,
    finished: Option<Result<RunRecord, String>>,
}

impl TuiState {
    fn new(options: &RunOptions) -> Self {
        Self {
            prompt: options.prompt.clone(),
            worker: options.worker,
            reviewer: options.reviewer,
            status: RunStatus::Queued,
            attempt: 1,
            max_attempts: options.max_retries.saturating_add(1),
            branch: None,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            logs: Vec::new(),
            scroll: 0,
            last_max_scroll: 0,
            auto_scroll: true,
            cancelling_since: None,
            exit_on_finish: false,
            finished: None,
        }
    }

    fn is_cancelling(&self) -> bool {
        self.cancelling_since.is_some() && self.finished.is_none()
    }

    fn begin_cancel(&mut self, now: Instant) {
        if self.cancelling_since.is_none() {
            self.cancelling_since = Some(now);
            self.logs
                .push((LogTag::Status, "[status] Cancelling run...".to_owned()));
        }
        self.exit_on_finish = true;
    }

    fn drain_messages(&mut self, rx: &mpsc::Receiver<UiMsg>) {
        loop {
            match rx.try_recv() {
                Ok(UiMsg::Progress(p)) => self.apply_progress(p),
                Ok(UiMsg::Finished(res)) => {
                    match &res {
                        Ok(record) => self.status = record.status,
                        Err(err) => {
                            self.status = RunStatus::Failed;
                            self.logs.push((LogTag::Error, format!("[error] {err}")));
                        }
                    }
                    self.cancelling_since = None;
                    self.finished = Some(res);
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    if self.finished.is_none() {
                        self.status = RunStatus::Failed;
                        self.cancelling_since = None;
                        self.logs
                            .push((LogTag::Error, format!("[error] {ENGINE_DISCONNECTED_MSG}")));
                        self.finished = Some(Err(ENGINE_DISCONNECTED_MSG.to_owned()));
                    }
                    break;
                }
            }
        }
    }

    fn apply_progress(&mut self, progress: RunProgress) {
        match progress {
            RunProgress::RunStarted { .. } => {}
            RunProgress::StatusChanged {
                status,
                attempt,
                max_attempts,
            } => {
                self.status = status;
                self.attempt = attempt;
                self.max_attempts = max_attempts;
                self.logs.push((
                    LogTag::Status,
                    format!(
                        "[status] {} (attempt {}/{})",
                        status.as_str(),
                        attempt,
                        max_attempts
                    ),
                ));
            }
            RunProgress::WorktreeCreated { path, branch } => {
                self.branch = Some(branch.clone());
                self.logs.push((
                    LogTag::Worktree,
                    format!("[worktree] {branch} at {}", path.display()),
                ));
            }
            RunProgress::Agent { role, event } => {
                let tag = if dingo_core::role_id_for_name(&role) == "watchdog" {
                    LogTag::Reviewer
                } else {
                    LogTag::Worker
                };
                let role = dingo_core::role_display_name(&role);
                match event {
                    AgentEvent::Started { cli, model, .. } => {
                        let detail = match model {
                            Some(m) => format!("[{role}] started {cli} ({m})"),
                            None => format!("[{role}] started {cli}"),
                        };
                        self.logs.push((tag, detail));
                    }
                    AgentEvent::TextDelta { text } => {
                        for line in text.lines() {
                            self.logs.push((tag, format!("[{role}] {line}")));
                        }
                    }
                    AgentEvent::ToolCall { name, .. } => {
                        self.logs.push((tag, format!("[{role}] tool_call: {name}")));
                    }
                    AgentEvent::ToolResult { name, is_error, .. } => {
                        self.logs.push((
                            tag,
                            format!("[{role}] tool_result: {name} (error={is_error})"),
                        ));
                    }
                    AgentEvent::Usage {
                        input_tokens,
                        output_tokens,
                        cache_read_tokens,
                        cache_write_tokens,
                        ..
                    } => {
                        self.input_tokens = self.input_tokens.saturating_add(input_tokens);
                        self.output_tokens = self.output_tokens.saturating_add(output_tokens);
                        self.cache_read_tokens =
                            self.cache_read_tokens.saturating_add(cache_read_tokens);
                        self.cache_write_tokens =
                            self.cache_write_tokens.saturating_add(cache_write_tokens);
                        self.logs.push((
                            tag,
                            format!(
                                "[{role}] usage: in={input_tokens} out={output_tokens} cache_read={cache_read_tokens}"
                            ),
                        ));
                    }
                    AgentEvent::Completed { .. } => {
                        self.logs.push((tag, format!("[{role}] completed")));
                    }
                    AgentEvent::Failed { message } => {
                        self.logs
                            .push((LogTag::Error, format!("[{role}] failed: {message}")));
                    }
                    AgentEvent::Thinking { .. } | AgentEvent::Unknown => {}
                }
            }
            RunProgress::Verification(res) => {
                let outcome = if res.passed { "PASS" } else { "FAIL" };
                let tag = if res.passed {
                    LogTag::Verify
                } else {
                    LogTag::Error
                };
                self.logs.push((
                    tag,
                    format!(
                        "[verify] [{outcome}] {} (exit {})",
                        res.command, res.exit_code
                    ),
                ));
            }
            RunProgress::ReviewOutcome { approved, feedback } => {
                if approved {
                    self.logs
                        .push((LogTag::Reviewer, "[review] VERDICT: APPROVE".to_owned()));
                } else {
                    let msg = feedback.unwrap_or_else(|| "rejected".to_owned());
                    self.logs
                        .push((LogTag::Error, format!("[review] VERDICT: REJECT: {msg}")));
                }
            }
        }
    }
}

fn handle_key_event(state: &mut TuiState, key: KeyEvent, cancel_flag: &AtomicBool) -> KeyAction {
    if key.kind == KeyEventKind::Release {
        return KeyAction::Continue;
    }

    if key.modifiers.contains(KeyModifiers::CONTROL) {
        match key.code {
            KeyCode::Char('c') | KeyCode::Char('C') => {
                if state.finished.is_some() {
                    return KeyAction::Quit;
                }
                if state.is_cancelling() {
                    return KeyAction::ForceQuit;
                }
                cancel_flag.store(true, Ordering::SeqCst);
                state.begin_cancel(Instant::now());
                return KeyAction::Continue;
            }
            KeyCode::Char('q') | KeyCode::Char('Q') => {
                if state.finished.is_some() {
                    return KeyAction::Quit;
                }
                if state.is_cancelling() {
                    return KeyAction::ForceQuit;
                }
                cancel_flag.store(true, Ordering::SeqCst);
                state.begin_cancel(Instant::now());
                return KeyAction::Quit;
            }
            _ => {}
        }
    }

    match key.code {
        KeyCode::Up | KeyCode::Char('k') => {
            state.auto_scroll = false;
            state.scroll = state.scroll.saturating_sub(1);
        }
        KeyCode::Down | KeyCode::Char('j') => {
            state.scroll = state.scroll.saturating_add(1);
            if state.scroll >= state.last_max_scroll {
                state.auto_scroll = true;
            }
        }
        KeyCode::PageUp => {
            state.auto_scroll = false;
            state.scroll = state.scroll.saturating_sub(10);
        }
        KeyCode::PageDown => {
            state.scroll = state.scroll.saturating_add(10);
            if state.scroll >= state.last_max_scroll {
                state.auto_scroll = true;
            }
        }
        _ => {}
    }

    KeyAction::Continue
}

fn handle_mouse_event(state: &mut TuiState, mouse: MouseEvent) {
    match mouse.kind {
        MouseEventKind::ScrollUp => {
            state.auto_scroll = false;
            state.scroll = state.scroll.saturating_sub(3);
        }
        MouseEventKind::ScrollDown => {
            state.scroll = state.scroll.saturating_add(3);
            if state.scroll >= state.last_max_scroll {
                state.auto_scroll = true;
            }
        }
        _ => {}
    }
}

/// Runs `execute_run` in a background thread and renders live progress in a `ratatui` TUI.
pub fn run_with_tui(
    data_dir: PathBuf,
    options: RunOptions,
    worker_model: Option<String>,
    reviewer_model: Option<String>,
    worker_effort: Option<EffortLevel>,
    reviewer_effort: Option<EffortLevel>,
) -> Result<RunRecord, String> {
    let mut guard = TerminalGuard::enter().map_err(|e| format!("TUI init error: {e}"))?;
    let mut state = TuiState::new(&options);

    let cancel_flag = options
        .cancel_flag
        .clone()
        .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
    let (tx, rx) = mpsc::channel::<UiMsg>();
    let mut worker_options = options.clone();
    worker_options.cancel_flag = Some(Arc::clone(&cancel_flag));

    let handle = thread::spawn(move || {
        let store = match SqliteStore::open(&data_dir.join("state.db")) {
            Ok(s) => s,
            Err(err) => {
                let _ = tx.send(UiMsg::Finished(Err(err.to_string())));
                return;
            }
        };

        let worker = adapter_for_with_model_effort(
            worker_options.worker,
            worker_model.as_deref(),
            worker_effort,
        );
        let reviewer = worker_options
            .reviewer
            .map(|k| adapter_for_with_model_effort(k, reviewer_model.as_deref(), reviewer_effort));
        let result = dingo_core::engine::execute_run_with_routing(
            &store,
            worker.as_ref(),
            reviewer.as_deref(),
            &worker_options,
            Some(dingo_core::config::RoleModelConfig {
                worker: Some(worker_options.worker),
                model: worker_model,
                effort: worker_effort,
            }),
            &mut |progress| {
                let _ = tx.send(UiMsg::Progress(progress));
            },
        )
        .map_err(|e| e.to_string());

        let _ = tx.send(UiMsg::Finished(result));
    });

    let mut forced_exit = false;
    let mut cancel_timed_out = false;

    loop {
        state.drain_messages(&rx);

        if state.exit_on_finish && state.finished.is_some() {
            break;
        }
        if let Some(since) = state.cancelling_since {
            if since.elapsed() >= CANCEL_JOIN_TIMEOUT {
                cancel_timed_out = true;
                break;
            }
        }

        if let Err(err) = guard.terminal.draw(|frame| draw_ui(frame, &mut state)) {
            cancel_flag.store(true, Ordering::SeqCst);
            return Err(format!("TUI draw error: {err}"));
        }

        match event::poll(Duration::from_millis(50)) {
            Ok(true) => match event::read() {
                Ok(Event::Key(key)) => match handle_key_event(&mut state, key, &cancel_flag) {
                    KeyAction::Continue => {}
                    KeyAction::Quit => {
                        if state.finished.is_some() {
                            break;
                        }
                        // Active run: `handle_key_event` set `cancel_flag`, `cancelling_since`,
                        // and `exit_on_finish`. Stay in the loop up to `CANCEL_JOIN_TIMEOUT` so
                        // the UI renders "Cancelling run..." while the engine cleans up.
                    }
                    KeyAction::ForceQuit => {
                        forced_exit = true;
                        break;
                    }
                },
                Ok(Event::Mouse(mouse)) => handle_mouse_event(&mut state, mouse),
                Ok(_) => {}
                Err(err) => {
                    cancel_flag.store(true, Ordering::SeqCst);
                    return Err(format!("TUI read error: {err}"));
                }
            },
            Ok(false) => {}
            Err(err) => {
                cancel_flag.store(true, Ordering::SeqCst);
                return Err(format!("TUI poll error: {err}"));
            }
        }
    }

    drop(guard);

    state.drain_messages(&rx);

    if state.finished.is_some() || handle.is_finished() {
        let _ = handle.join();
    }

    if let Some(result) = state.finished {
        return result;
    }

    if cancel_timed_out {
        return Err("run cancelled by user (timed out waiting for engine to stop)".to_owned());
    }

    if forced_exit {
        return Err("run aborted by user".to_owned());
    }

    Err("run thread exited without returning a run record".to_owned())
}

fn footer_text(state: &TuiState) -> String {
    if state.is_cancelling() {
        return " Cancelling run... | Press Ctrl+C again to force exit | Ctrl+Q: quit".to_owned();
    }
    match &state.finished {
        Some(Ok(record)) => format!(
            " Finished ({}) | ↑/↓/j/k scroll | Ctrl+Q: quit",
            record.status.as_str()
        ),
        Some(Err(err)) => format!(" ERROR: {err} | ↑/↓/j/k scroll | Ctrl+Q: quit"),
        None => " Running... | ↑/↓/j/k scroll | Ctrl+C: cancel run | Ctrl+Q: quit".to_owned(),
    }
}

fn draw_ui(frame: &mut ratatui::Frame<'_>, state: &mut TuiState) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(4),
            Constraint::Min(6),
            Constraint::Length(3),
        ])
        .split(frame.area());

    let reviewer_label = state
        .reviewer
        .map(|r| r.to_string())
        .unwrap_or_else(|| "none".to_owned());
    let branch_label = state.branch.as_deref().unwrap_or("none");
    let status_label = if state.is_cancelling() {
        "cancelling"
    } else {
        state.status.as_str()
    };

    let header_lines = vec![
        Line::from(vec![
            Span::styled(
                " Dingo ",
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(format!(
                "  status: {} (attempt {}/{})  |  backend: {}  |  reviewer: {}",
                status_label, state.attempt, state.max_attempts, state.worker, reviewer_label
            )),
        ]),
        Line::from(format!(
            " prompt: {}  |  branch: {}  |  tokens: in={} out={}  |  cache: {}",
            truncate(&state.prompt, 40),
            branch_label,
            state.input_tokens,
            state.output_tokens,
            compute_cache_hit_pct(
                state.input_tokens,
                state.cache_read_tokens,
                state.cache_write_tokens
            )
            .map(|pct| format!("{pct}%"))
            .unwrap_or_else(|| "-".to_owned()),
        )),
    ];
    let header = Paragraph::new(header_lines).block(
        Block::default()
            .borders(Borders::ALL)
            .title("Orchestration"),
    );
    frame.render_widget(header, chunks[0]);

    let mut log_lines: Vec<Line<'_>> = state
        .logs
        .iter()
        .map(|(tag, text)| {
            let color = match tag {
                LogTag::Status => Color::Cyan,
                LogTag::Worktree => Color::Blue,
                LogTag::Worker => Color::Reset,
                LogTag::Reviewer => Color::Magenta,
                LogTag::Verify => Color::Green,
                LogTag::Error => Color::Red,
            };
            Line::from(Span::styled(text.as_str(), Style::default().fg(color)))
        })
        .collect();

    let inner_height = chunks[1].height.saturating_sub(2) as usize;
    let inner_width = chunks[1].width.saturating_sub(2).max(1);
    let wrapped_count = Paragraph::new(log_lines.clone())
        .wrap(Wrap { trim: false })
        .line_count(inner_width);
    let max_scroll = wrapped_count.saturating_sub(inner_height);
    state.last_max_scroll = max_scroll;
    if state.auto_scroll || state.scroll > max_scroll {
        state.scroll = max_scroll;
    }

    let (visible, render_scroll) =
        crate::attach::prepare_scroll(&log_lines, inner_width, state.scroll, frame.area().bottom());
    let skipped = log_lines.len() - visible.len();
    log_lines.drain(..skipped);
    let logs_widget = Paragraph::new(log_lines)
        .block(Block::default().borders(Borders::ALL).title("Event Stream"))
        .wrap(Wrap { trim: false })
        .scroll((render_scroll, 0));
    frame.render_widget(logs_widget, chunks[1]);

    let footer_style = if state.is_cancelling() {
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    } else if matches!(state.finished, Some(Err(_))) {
        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    };
    let footer = Paragraph::new(Span::styled(footer_text(state), footer_style))
        .block(Block::default().borders(Borders::ALL));
    frame.render_widget(footer, chunks[2]);
}

fn truncate(input: &str, max_chars: usize) -> String {
    let single = input.split_whitespace().collect::<Vec<_>>().join(" ");
    if single.chars().count() <= max_chars {
        single
    } else {
        let mut out: String = single.chars().take(max_chars.saturating_sub(3)).collect();
        out.push_str("...");
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dingo_core::permissions::PermissionPolicy;
    use dingo_core::workspace::MergePolicy;

    fn sample_options() -> RunOptions {
        RunOptions {
            actor: dingo_core::actor::ActorContext::user(),
            project_root: PathBuf::from("/tmp/project"),
            data_dir: PathBuf::from("/tmp/data"),
            parent_run_id: None,
            role_name: "worker".to_owned(),
            prompt: "test prompt".to_owned(),
            worker: CliKind::Claude,
            reviewer: None,
            merge_policy: MergePolicy::ManualApproval,
            isolated_worktree: false,
            max_retries: 1,
            max_tool_calls: 10,
            verify_commands: Vec::new(),
            role_instructions: None,
            reviewer_instructions: None,
            cancel_flag: None,
            permission_policy: PermissionPolicy::default(),
            approval_handler: None,
        }
    }

    #[test]
    fn disconnected_channel_transitions_to_error_done_state() {
        let mut state = TuiState::new(&sample_options());
        let (tx, rx) = mpsc::channel::<UiMsg>();

        tx.send(UiMsg::Progress(RunProgress::StatusChanged {
            status: RunStatus::Running,
            attempt: 1,
            max_attempts: 2,
        }))
        .unwrap();
        state.drain_messages(&rx);
        assert_eq!(state.status, RunStatus::Running);
        assert!(state.finished.is_none());

        // Simulate engine thread panic/crash dropping the sender without sending Finished.
        drop(tx);
        state.drain_messages(&rx);

        assert_eq!(state.status, RunStatus::Failed);
        assert!(!state.is_cancelling());
        match &state.finished {
            Some(Err(msg)) => assert!(
                msg.contains("disconnected"),
                "expected disconnected message, got: {msg}"
            ),
            other => panic!("expected Some(Err(_)), got {other:?}"),
        }
        assert!(footer_text(&state).contains("ERROR:"));
        assert!(footer_text(&state).contains("Ctrl+Q: quit"));
    }

    #[test]
    fn ctrl_c_sets_cancel_flag_without_immediate_exit_on_first_press() {
        let mut state = TuiState::new(&sample_options());
        let cancel_flag = AtomicBool::new(false);
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);

        let first = handle_key_event(&mut state, ctrl_c, &cancel_flag);
        assert_eq!(first, KeyAction::Continue);
        assert!(cancel_flag.load(Ordering::SeqCst));
        assert!(state.is_cancelling());
        assert!(state.exit_on_finish);
        assert!(footer_text(&state).contains("Cancelling run..."));

        // Second Ctrl+C while cancelling forces an immediate clean exit.
        let second = handle_key_event(&mut state, ctrl_c, &cancel_flag);
        assert_eq!(second, KeyAction::ForceQuit);

        // Ctrl+C when already finished exits cleanly.
        let mut finished_state = TuiState::new(&sample_options());
        finished_state.finished = Some(Err("done".to_owned()));
        let after_done = handle_key_event(&mut finished_state, ctrl_c, &AtomicBool::new(false));
        assert_eq!(after_done, KeyAction::Quit);
    }

    #[test]
    fn ctrl_q_triggers_quit_and_plain_q_does_not() {
        let mut state = TuiState::new(&sample_options());
        let cancel_flag = AtomicBool::new(false);

        let plain_q = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE);
        assert_eq!(
            handle_key_event(&mut state, plain_q, &cancel_flag),
            KeyAction::Continue
        );
        assert!(!cancel_flag.load(Ordering::SeqCst));
        assert!(!state.is_cancelling());

        // Ctrl+Q while active sets cancel_flag and triggers quit.
        let ctrl_q = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL);
        assert_eq!(
            handle_key_event(&mut state, ctrl_q, &cancel_flag),
            KeyAction::Quit
        );
        assert!(cancel_flag.load(Ordering::SeqCst));
        assert!(state.is_cancelling());
        assert!(state.exit_on_finish);

        // Plain 'q' still does NOT quit even after the run finishes.
        let mut finished_state = TuiState::new(&sample_options());
        finished_state.finished = Some(Err("done".to_owned()));
        let finished_flag = AtomicBool::new(false);
        assert_eq!(
            handle_key_event(&mut finished_state, plain_q, &finished_flag),
            KeyAction::Continue
        );
        assert_eq!(
            handle_key_event(&mut finished_state, ctrl_q, &finished_flag),
            KeyAction::Quit
        );
        assert!(!finished_flag.load(Ordering::SeqCst));
    }

    #[test]
    fn long_event_stream_renders_the_last_row() {
        let mut state = TuiState::new(&sample_options());
        state.logs = (0..70_000)
            .map(|i| (LogTag::Worker, format!("row {i}")))
            .collect();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| draw_ui(frame, &mut state)).unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(screen.contains("row 69999"));
    }

    #[test]
    fn long_event_stream_renders_the_row_at_a_manual_scroll_offset() {
        let mut state = TuiState::new(&sample_options());
        state.logs = (0..70_000)
            .map(|i| (LogTag::Worker, format!("row {i}")))
            .collect();
        state.auto_scroll = false;
        state.scroll = 65_600;
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| draw_ui(frame, &mut state)).unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(screen.contains("row 65600"));
        assert!(!screen.contains("row 69999"));
    }

    #[test]
    fn scroll_state_is_usize_so_very_long_runs_do_not_stall() {
        let mut state = TuiState::new(&sample_options());
        let cancel_flag = AtomicBool::new(false);
        state.last_max_scroll = 70_000;
        state.scroll = 65_530;
        state.auto_scroll = false;

        let down = KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE);
        handle_key_event(&mut state, down, &cancel_flag);
        assert_eq!(state.scroll, 65_531);
        assert!(!state.auto_scroll);

        state.scroll = 69_999;
        let page_down = KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE);
        handle_key_event(&mut state, page_down, &cancel_flag);
        assert_eq!(state.scroll, 70_009);
        assert!(state.auto_scroll, "passing the max re-enables live follow");
    }

    #[test]
    fn footer_reflects_ctrl_c_cancel_and_ctrl_q_quit() {
        let state = TuiState::new(&sample_options());
        let footer = footer_text(&state);
        assert!(footer.contains("Ctrl+C: cancel run"));
        assert!(footer.contains("Ctrl+Q: quit"));
    }
}
