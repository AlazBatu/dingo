//! Who may use the web API, how the key reaches their browser, and how the
//! server restarts without losing it.
//!
//! The loopback port is open to every account on the machine, so the key is the
//! only thing that separates the person who started Dingo from anyone else. It
//! must never appear in argv, a query string, a log, or an unauthenticated
//! response. Other accounts can read all of those.

use std::io::{BufRead, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
#[cfg(not(windows))]
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use dingo_core::selfdev::{build_id_for_path, check_installed_binary_update, BuildStatus};

use super::handover;

/// Set when the key arrives on stdin. The desktop app sets it to [`DESKTOP`]. Any
/// other value means a person or a script that starts the server without a terminal.
pub(crate) const KEY_STDIN_ENV: &str = "DINGO_EDITOR_STDIN";
const DESKTOP: &str = "desktop";

/// Local page that sends the browser to the private link.
const LINK_FILE: &str = "web-open.html";

#[derive(Clone, Copy)]
pub(super) struct AccessKey(uuid::Uuid);

impl AccessKey {
    pub(super) fn generate() -> Self {
        Self(uuid::Uuid::new_v4())
    }

    pub(super) fn parse(text: &str) -> Option<Self> {
        uuid::Uuid::parse_str(text.trim()).ok().map(Self)
    }

    /// The key as a request header carries it.
    pub(super) fn header(self) -> String {
        self.0.to_string()
    }

    fn from_stdin() -> Result<Self, String> {
        let mut line = String::new();
        std::io::stdin()
            .lock()
            .read_line(&mut line)
            .map_err(|e| e.to_string())?;
        Self::parse(&line).ok_or_else(|| "invalid editor credential".to_owned())
    }

    /// Compares every byte, so the response time does not reveal a partial match.
    pub(super) fn matches(self, offered: Self) -> bool {
        let difference = self
            .0
            .as_bytes()
            .iter()
            .zip(offered.0.as_bytes())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b));
        std::hint::black_box(difference) == 0
    }

    /// The link that opens the UI. Browsers never send the fragment to a server.
    pub(super) fn private_link(self, addr: SocketAddr) -> String {
        format!("http://{addr}/#bot-editor={}", self.0)
    }
}

/// The program file and its build as they were when the server started.
pub(super) struct RunningBinary {
    path: PathBuf,
    build_id: String,
}

/// The first call fixes the answer, so the server makes it when it starts. Linux
/// reports a replaced program as "<path> (deleted)", and asking only then would
/// fail just when there is an update to load.
pub(super) fn running_binary() -> Option<&'static RunningBinary> {
    static RUNNING: OnceLock<Option<RunningBinary>> = OnceLock::new();
    RUNNING
        .get_or_init(|| {
            let path = std::env::current_exe().ok()?;
            let build_id = build_id_for_path(&path).ok()?;
            Some(RunningBinary { path, build_id })
        })
        .as_ref()
}

/// What owns the process the server runs in. This decides what Reload may do.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum WebHost {
    /// `dingo web` started by a person or a script.
    Terminal,
    /// `dingo web` started as the desktop app's sidecar.
    Desktop,
    /// A thread inside the terminal app (`/web`).
    Tui,
}

impl WebHost {
    /// Restarting replaces the whole process, which would end a TUI session. It
    /// also needs Unix, where the new process can take over the open port.
    pub(super) fn can_restart(self) -> bool {
        match self {
            Self::Terminal | Self::Desktop => cfg!(unix),
            Self::Tui => false,
        }
    }

    /// Whether a restart would load a different build than the running one.
    pub(super) fn update_available(self) -> bool {
        let Some(RunningBinary { path, build_id }) = running_binary() else {
            return false;
        };
        match self {
            Self::Desktop => build_id_for_path(path).is_ok_and(|id| id != *build_id),
            Self::Terminal | Self::Tui => {
                check_installed_binary_update(path, build_id).is_update_available()
            }
        }
    }

    fn restart_binary(self) -> Option<PathBuf> {
        let current = &running_binary()?.path;
        if self == Self::Terminal {
            if let BuildStatus::Updated { path, .. } = check_installed_binary_update(current, "") {
                return Some(path);
            }
        }
        Some(current.clone())
    }
}

#[derive(Clone, Copy)]
pub(super) struct WebAccess {
    pub(super) key: AccessKey,
    pub(super) host: WebHost,
}

impl WebAccess {
    pub(super) fn new(host: WebHost) -> Self {
        Self {
            key: AccessKey::generate(),
            host,
        }
    }

    /// Resolves the key for `dingo web` and tells the person how to get in.
    pub(super) fn for_command(addr: SocketAddr) -> Result<Self, String> {
        use std::io::IsTerminal;
        let listening = || println!("Dingo web UI listening on http://{addr}/ (Ctrl-C to stop)");
        if let Some(parent) = std::env::var_os(KEY_STDIN_ENV) {
            let host = if parent == DESKTOP {
                WebHost::Desktop
            } else {
                WebHost::Terminal
            };
            let key = AccessKey::from_stdin()?;
            listening();
            return Ok(Self { key, host });
        }
        let access = Self::new(WebHost::Terminal);
        if std::io::stderr().is_terminal() {
            eprintln!("Dingo web UI is running (Ctrl-C to stop). Open this private link:");
            eprintln!("  {}", access.key.private_link(addr));
            if std::io::stdout().is_terminal() {
                return Ok(access);
            }
        } else {
            eprintln!(
                "The private link is shown only in a terminal, never in a log. Run `dingo web` in \
                 a terminal, or set {KEY_STDIN_ENV}=1 and send a new random UUID on stdin for \
                 each start. The README shows how."
            );
        }
        listening();
        Ok(access)
    }

    /// Replaces this process with the newest build, on the same port and with the
    /// same key and `data_dir`. Returns only when that failed.
    pub(super) fn restart(self, listener: &TcpListener, data_dir: &Path) -> std::io::Error {
        let port = match listener.local_addr() {
            Ok(addr) => addr.port(),
            Err(err) => return err,
        };
        let Some(program) = self.host.restart_binary() else {
            return std::io::Error::other("cannot locate the dingo binary");
        };
        let mut command = crate::dingo_at(program, data_dir);
        command.args(["web", "--port", &port.to_string()]).env(
            KEY_STDIN_ENV,
            if self.host == WebHost::Desktop {
                DESKTOP
            } else {
                "1"
            },
        );
        handover::replace_process(command, &format!("{}\n", self.key.0), listener)
    }
}

/// Opens the private link in the default browser.
///
/// Every account can read the opener's command line, so it gets the path of an
/// owner-only file instead of the link. A single-use code in a plain URL would
/// not help: another account can poll `ps`, redeem the code before the browser
/// has started, and get the key. The cost is that some setups cannot open the
/// file, such as a sandboxed browser that may not read hidden folders. Callers
/// must therefore also show the link.
pub(super) fn open_in_browser(data_dir: &Path, link: &str) -> std::io::Result<()> {
    let page = data_dir.join(LINK_FILE);
    let _ = std::fs::remove_file(&page);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(&page)?.write_all(
        format!(
            "<!doctype html><meta charset=\"utf-8\"><title>Dingo</title>\
             <script>location.replace({link:?})</script>\n"
        )
        .as_bytes(),
    )?;
    let _ = open_page(&page);
    Ok(())
}

/// Opens an HTML file in the user's default browser and does not wait for it. On Windows and Linux
/// that is the program for HTML files, which is the browser unless somebody changed it. No shell
/// reads the path, and it is absolute, so it cannot be taken for an option.
pub(super) fn open_page(file: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        let wide = |text: &std::ffi::OsStr| text.encode_wide().chain([0]).collect::<Vec<u16>>();
        let (verb, file) = (wide("open".as_ref()), wide(file.as_os_str()));
        // SAFETY: both texts end with a zero and live until the call is over.
        let answer = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                verb.as_ptr(),
                file.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        // Up to 32 is an error, by its documentation.
        if answer as usize <= 32 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let mut command = if cfg!(target_os = "macos") {
            let mut command = Command::new("open");
            if let Some(browser) = default_browser() {
                command.arg("-a").arg(browser);
            }
            command
        } else {
            Command::new("xdg-open")
        };
        command
            .arg(file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(drop)
    }
}

/// The app for web addresses. A Mac can have another one for HTML files, such as an editor.
#[cfg(not(windows))]
fn default_browser() -> Option<String> {
    const ASK: &str = "ObjC.import('AppKit'); $.NSWorkspace.sharedWorkspace\
        .URLForApplicationToOpenURL($.NSURL.URLWithString('https://example.com')).path.js";
    let answer = Command::new("/usr/bin/osascript")
        .args(["-l", "JavaScript", "-e", ASK])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let app = String::from_utf8(answer.stdout).ok()?.trim().to_owned();
    app.starts_with('/').then_some(app)
}

pub(super) fn forget_browser_link(data_dir: &Path) {
    let _ = std::fs::remove_file(data_dir.join(LINK_FILE));
}
