//! Who may use the web API, how the key reaches their browser, and how the
//! server restarts without losing it.
//!
//! The loopback port is open to every account on the machine, so the key is the
//! only thing that separates the person who started Dingo from anyone else. It
//! must never appear in argv, a query string, a log, or an unauthenticated
//! response. Other accounts can read all of those.

use std::io::{BufRead, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use dingo_core::selfdev::{build_id_for_path, check_installed_binary_update, BuildStatus};

/// Set when the parent process sends the key on stdin. [`RESTARTED`] marks our
/// own restart of a terminal server; any other value means the desktop app.
pub(crate) const KEY_STDIN_ENV: &str = "DINGO_EDITOR_STDIN";
const RESTARTED: &str = "restarted";

/// Lets the reload response reach the browser before the process is replaced.
const RESTART_DELAY: Duration = Duration::from_millis(180);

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

/// What owns the process the server runs in. This decides what Reload may do.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum WebHost {
    /// `dingo web` started by a person.
    Terminal,
    /// `dingo web` started as the desktop app's sidecar.
    Desktop,
    /// A thread inside the terminal app (`/web`).
    Tui,
}

impl WebHost {
    /// Restarting replaces the whole process. That would end a TUI session, and
    /// on Windows the desktop app would lose track of its sidecar.
    pub(super) fn can_restart(self) -> bool {
        match self {
            Self::Terminal => true,
            Self::Desktop => cfg!(unix),
            Self::Tui => false,
        }
    }

    /// Whether a restart would load a different build than the running one.
    pub(super) fn update_available(self, exe: &Path, startup_build_id: &str) -> bool {
        if startup_build_id.is_empty() {
            return false;
        }
        match self {
            Self::Desktop => build_id_for_path(exe).is_ok_and(|id| id != startup_build_id),
            Self::Terminal | Self::Tui => {
                check_installed_binary_update(exe, startup_build_id).is_update_available()
            }
        }
    }

    fn restart_binary(self) -> std::io::Result<PathBuf> {
        let current = std::env::current_exe()?;
        if self == Self::Terminal {
            if let BuildStatus::Updated { path, .. } = check_installed_binary_update(&current, "") {
                return Ok(path);
            }
        }
        Ok(current)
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
            let host = if parent == RESTARTED {
                WebHost::Terminal
            } else {
                WebHost::Desktop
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
                 a terminal, or set {KEY_STDIN_ENV}=1 and send your own UUID key on stdin."
            );
        }
        listening();
        Ok(access)
    }
}

/// Opens the private link in the default browser. The browser gets the path of
/// an owner-only file, because its command line is visible to other accounts.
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
    open_with_system(page.as_os_str());
    Ok(())
}

/// Best-effort open of `target` with the system default application (detached).
fn open_with_system(target: &std::ffi::OsStr) {
    let mut command = if cfg!(target_os = "macos") {
        Command::new("open")
    } else if cfg!(windows) {
        let mut command = Command::new("cmd");
        command.args(["/C", "start", ""]);
        command
    } else {
        Command::new("xdg-open")
    };
    let _ = command
        .arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

pub(super) fn forget_browser_link(data_dir: &Path) {
    let _ = std::fs::remove_file(data_dir.join(LINK_FILE));
}

/// Restarts `dingo web` on the same port with the same key.
pub(super) fn schedule_restart(access: WebAccess, port: u16) {
    thread::spawn(move || {
        thread::sleep(RESTART_DELAY);
        if let Err(err) = restart(access, port) {
            eprintln!("Dingo web UI could not restart: {err}");
        }
    });
}

fn restart(access: WebAccess, port: u16) -> std::io::Result<()> {
    let mut command = Command::new(access.host.restart_binary()?);
    command.args(["web", "--port", &port.to_string()]).env(
        KEY_STDIN_ENV,
        if access.host == WebHost::Desktop {
            "1"
        } else {
            RESTARTED
        },
    );
    replace_process(command, &format!("{}\n", access.key.0))
}

/// Replaces this process with `command` and gives it `input` on stdin.
#[cfg(unix)]
fn replace_process(mut command: Command, input: &str) -> std::io::Result<()> {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt;
    let (mut sender, receiver) = UnixStream::pair()?;
    sender.write_all(input.as_bytes())?;
    drop(sender);
    Err(command.stdin(OwnedFd::from(receiver)).exec())
}

#[cfg(not(unix))]
fn replace_process(mut command: Command, input: &str) -> std::io::Result<()> {
    let mut child = command.stdin(Stdio::piped()).spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(input.as_bytes())?;
    }
    std::process::exit(0)
}
