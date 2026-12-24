//! Entering and leaving the terminal, and asking it for its background.

use std::io::{self, Stdout, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once};

use crossterm::cursor::Show;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;

static PANIC_HOOK_INSTALLED: Once = Once::new();
static ACTIVE_TERMINAL_GUARDS: AtomicUsize = AtomicUsize::new(0);

fn restore_terminal() {
    let _ = disable_raw_mode();
    let _ = execute!(
        io::stdout(),
        PopKeyboardEnhancementFlags,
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
        super::theme::set_background(background_is_dark());
        ACTIVE_TERMINAL_GUARDS.fetch_add(1, Ordering::SeqCst);
        let mut stdout = io::stdout();
        if let Err(err) = execute!(
            stdout,
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste,
            // Terminals that know it then tell Shift+Enter from Enter. Others ignore it.
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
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
            PopKeyboardEnhancementFlags,
            DisableBracketedPaste,
            DisableMouseCapture,
            LeaveAlternateScreen,
            Show
        );
        let _ = self.terminal.show_cursor();
        ACTIVE_TERMINAL_GUARDS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Whether the terminal has a dark background, or `None` when it does not say.
///
/// Call it in raw mode and before the first event is read, because the answer arrives on
/// standard input.
fn background_is_dark() -> Option<bool> {
    if let Some(dark) = std::env::var("COLORFGBG")
        .ok()
        .as_deref()
        .and_then(dark_from_colorfgbg)
    {
        return Some(dark);
    }
    let mut out = io::stdout();
    // The second question is one every terminal answers, so that one without a color answer
    // does not make us wait.
    out.write_all(b"\x1b]11;?\x1b\\\x1b[c").ok()?;
    out.flush().ok()?;
    dark_from_osc11(&read_terminal_answer()?)
}

/// `COLORFGBG` ends with the background's color number, for example `15;0`.
fn dark_from_colorfgbg(value: &str) -> Option<bool> {
    let background: u8 = value.rsplit(';').next()?.trim().parse().ok()?;
    Some(matches!(background, 0..=6 | 8))
}

/// Reads `rgb:RRRR/GGGG/BBBB` out of an OSC 11 answer.
fn dark_from_osc11(answer: &str) -> Option<bool> {
    let rgb = answer.split("rgb:").nth(1)?;
    let mut parts = rgb
        .split(|c: char| !c.is_ascii_hexdigit())
        .take(3)
        .map(|part| {
            let max = 16f32.powi(part.len() as i32) - 1.0;
            Some(u32::from_str_radix(part, 16).ok()? as f32 / max)
        });
    let (r, g, b) = (parts.next()??, parts.next()??, parts.next()??);
    Some(0.2126 * r + 0.7152 * g + 0.0722 * b < 0.5)
}

#[cfg(unix)]
fn read_terminal_answer() -> Option<String> {
    use std::time::{Duration, Instant};
    let deadline = Instant::now() + Duration::from_millis(200);
    let mut answer = Vec::new();
    // The last answer has the form `ESC [ ? ... c`.
    while !(answer.ends_with(b"c") && answer.windows(3).any(|w| w == b"\x1b[?")) {
        let left = deadline.checked_duration_since(Instant::now())?;
        let mut fd = libc::pollfd {
            fd: libc::STDIN_FILENO,
            events: libc::POLLIN,
            revents: 0,
        };
        let mut chunk = [0u8; 128];
        // SAFETY: `fd` and `chunk` are valid for the length given with them.
        let n = unsafe {
            if libc::poll(&mut fd, 1, left.as_millis() as libc::c_int) <= 0 {
                return None;
            }
            libc::read(libc::STDIN_FILENO, chunk.as_mut_ptr().cast(), chunk.len())
        };
        if n <= 0 {
            return None;
        }
        answer.extend_from_slice(&chunk[..n as usize]);
    }
    Some(String::from_utf8_lossy(&answer).into_owned())
}

#[cfg(not(unix))]
fn read_terminal_answer() -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_background_from_both_sources() {
        assert_eq!(dark_from_colorfgbg("15;0"), Some(true));
        assert_eq!(dark_from_colorfgbg("0;default;15"), Some(false));
        assert_eq!(dark_from_colorfgbg("nonsense"), None);
        assert_eq!(
            dark_from_osc11("\x1b]11;rgb:1e1e/1e1e/1e1e\x07"),
            Some(true)
        );
        assert_eq!(
            dark_from_osc11("\x1b]11;rgb:ff/ff/f0\x1b\\\x1b[?62c"),
            Some(false)
        );
        assert_eq!(dark_from_osc11("\x1b[?62c"), None);
    }
}
