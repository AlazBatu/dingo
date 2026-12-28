//! A page that the user runs from the file preview, in a browser of its own.
//!
//! It has the limits of an agent's browser: an empty profile, and a proxy that serves the
//! session's files and nothing else. It shares nothing with that one, neither folder nor proxy nor
//! record, and no agent can reach it.
//!
//! [`Preview`] owns the browser, and dropping it ends the browser. When Dingo dies first, the
//! program misses the calls that come every few seconds and ends itself with Chrome. The record is
//! for what is left even then: [`left_over`] finds it at the next start.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::site::Site;
use super::{
    chrome_args, command, end_processes, new_folder, run, Programs, Record, Started, NO_ANSWER,
};
use crate::permissions::PermissionPolicy;
use crate::private_workspace::is_apart;

/// How long the program and Chrome outlive Dingo. A page that hangs while it loads needs up to
/// 30 seconds of it.
const ALONE_MS: &str = "45000";
/// The first command also starts Chrome.
const START_TIMEOUT: Duration = Duration::from_secs(30);
const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);
/// It takes less than half a second, unless the page hangs.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_SIDE: u32 = 4000;
const MAX_DIALOG_CHARS: usize = 2000;
/// Said wherever a private session asks for something that would read the real files.
pub const PRIVATE: &str =
    "This session is private. Dingo does not run its pages and does not open them in your browser.";

/// The view in pixels of the page, and how many of the screen each has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct Size {
    pub width: u32,
    pub height: u32,
    pub scale: u32,
}

impl Size {
    fn arguments(self) -> [String; 5] {
        let side = |pixels: u32| pixels.clamp(100, MAX_SIDE / 2).to_string();
        [
            "set".into(),
            "viewport".into(),
            side(self.width),
            side(self.height),
            self.scale.clamp(1, 2).to_string(),
        ]
    }
}

/// A question of the page that holds it until somebody answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Dialog {
    /// `alert`, `confirm`, `prompt` or `beforeunload`.
    pub kind: String,
    pub message: String,
    /// What a prompt suggests.
    pub suggested: String,
}

/// What another process needs to end the browser.
#[derive(Serialize, Deserialize)]
struct Kept {
    /// The Dingo that runs the page.
    owner: Started,
    browser: Record,
}

pub struct Preview {
    record: Record,
    kept: PathBuf,
    scale: u32,
    site: Site,
    /// The program answers one command after the other, and they share a file.
    one_at_a_time: Mutex<()>,
}

impl Preview {
    /// Starts a browser with an empty page. `folders` are those of the session, the most specific
    /// first.
    pub fn start(
        data_dir: &Path,
        folders: &[PathBuf],
        file: &Path,
        policy: PermissionPolicy,
        size: Size,
    ) -> Result<Self, String> {
        let is_private = !folders
            .iter()
            .map(PathBuf::as_path)
            .chain([file])
            .all(|path| is_apart(data_dir, path));
        if is_private {
            return Err(PRIVATE.into());
        }
        let programs = Programs::load(data_dir)
            .ok_or("The browser is off in Dingo's settings, or Chrome is missing.")?;
        let failed = |e: std::io::Error| format!("Cannot open the page: {e}");
        let folder = folders.iter().find(|folder| file.starts_with(folder));
        let site = match folder {
            Some(folder) => Site::start(folder, policy),
            None => Site::start_alone(file, policy),
        }
        .map_err(failed)?;
        let named = match folder.and_then(|folder| file.strip_prefix(folder).ok()) {
            Some(inside) => inside.as_os_str(),
            None => file.file_name().unwrap_or_default(),
        };
        let url = site.show(&named.to_string_lossy())?;
        let record = Record {
            folder: new_folder()?,
            program: programs.driver,
            browser: programs.browser,
            proxy: site.port(),
            server: None,
            stopped: false,
        };
        // From here on, dropping it cleans up.
        let preview = Self {
            kept: kept_dir(data_dir).join(format!("{}.json", uuid::Uuid::new_v4())),
            record,
            scale: size.scale.clamp(1, 2),
            site,
            one_at_a_time: Mutex::default(),
        };
        preview.keep().map_err(failed)?;
        let script = format!(
            "const PAGE = {};\n{}",
            json!(url),
            include_str!("preview.js")
        );
        std::fs::write(preview.script(), script).map_err(failed)?;
        // The part in brackets is for whoever looks into it.
        let not_started = |why: String| format!("The page did not start. ({why})");
        preview
            .ask(&size.arguments(), START_TIMEOUT)
            .map_err(not_started)?;
        preview
            .ask(&["open", "about:blank"], ANSWER_TIMEOUT)
            .map_err(not_started)?;
        Ok(preview)
    }

    fn keep(&self) -> std::io::Result<()> {
        let pid = std::process::id();
        let kept = Kept {
            owner: Started {
                pid,
                at: crate::process::started_at(pid),
            },
            browser: self.record.clone(),
        };
        if let Some(dir) = self.kept.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&self.kept, serde_json::to_vec(&kept)?)
    }

    fn script(&self) -> PathBuf {
        self.record.folder.join("preview.js")
    }

    /// Loopback port of the stream, which gives pictures and takes [`Input::message`].
    pub fn stream_port(&self) -> Option<u16> {
        super::stream_port(&self.record.folder)
    }

    /// Sent over the stream, this opens the page. Before that, the view is empty.
    pub fn open_message() -> Value {
        json!({ "type": "input_keyboard", "eventType": "keyDown", "key": "F1", "code": "F1" })
    }

    fn command(&self, args: &[impl AsRef<std::ffi::OsStr>]) -> std::process::Command {
        let side = MAX_SIDE.to_string();
        let args_of_chrome = format!(
            "{}\n--force-device-scale-factor={}",
            chrome_args(self.record.proxy),
            self.scale
        );
        let mut cmd = command(&self.record, args);
        cmd.env("AGENT_BROWSER_ARGS", args_of_chrome)
            .env("AGENT_BROWSER_IDLE_TIMEOUT_MS", ALONE_MS)
            .env("AGENT_BROWSER_INIT_SCRIPTS", self.script())
            .env("AGENT_BROWSER_NO_AUTO_DIALOG", "1")
            .env("AGENT_BROWSER_STREAM_MAX_WIDTH", &side)
            .env("AGENT_BROWSER_STREAM_MAX_HEIGHT", &side)
            .env("AGENT_BROWSER_MAX_OUTPUT", "1000000")
            // Marks for a model, and a second fence that would hide from the proxy what the page
            // asks for.
            .env_remove("AGENT_BROWSER_CONTENT_BOUNDARIES")
            .env_remove("AGENT_BROWSER_ALLOWED_DOMAINS");
        cmd
    }

    fn ask(&self, args: &[impl AsRef<std::ffi::OsStr>], limit: Duration) -> Result<String, String> {
        let _one = self.turn();
        run(self.command(args), &self.record.folder, limit)
    }

    /// Like [`Self::ask`], for words of the user: a command line is public on this computer.
    fn ask_unseen(&self, command: &Value) -> Result<Value, String> {
        let _one = self.turn();
        let path = self.record.folder.join("in.json");
        let failed = |e: std::io::Error| e.to_string();
        std::fs::write(&path, json!([command]).to_string()).map_err(failed)?;
        let mut cmd = self.command(&["batch", "--json", "--omit-command"]);
        cmd.stdin(Stdio::from(std::fs::File::open(&path).map_err(failed)?));
        let _ = std::fs::remove_file(&path);
        let answer = run(cmd, &self.record.folder, ANSWER_TIMEOUT)?;
        let answer: Value = serde_json::from_str(&answer).map_err(|e| e.to_string())?;
        match answer[0]["error"].as_str() {
            Some(error) => Err(error.to_owned()),
            None => Ok(answer[0]["result"].clone()),
        }
    }

    fn turn(&self) -> MutexGuard<'_, ()> {
        self.one_at_a_time.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether an error means that the page never comes to rest, and not that the program refused.
    #[must_use]
    pub fn is_stuck(error: &str) -> bool {
        error == NO_ANSWER
    }

    pub fn resize(&self, size: Size) -> Result<(), String> {
        let size = Size {
            scale: self.scale,
            ..size
        };
        self.ask(&size.arguments(), ANSWER_TIMEOUT).map(drop)
    }

    /// The question the page waits with. Asking also keeps the browser alive.
    pub fn dialog(&self) -> Result<Option<Dialog>, String> {
        let answer = self.ask(&["dialog", "status", "--json"], ANSWER_TIMEOUT)?;
        let answer: Value = serde_json::from_str(&answer).map_err(|e| e.to_string())?;
        Ok(dialog_of(&answer["data"]))
    }

    pub fn answer(&self, accept: bool, text: Option<&str>) -> Result<(), String> {
        let command = match (accept, text) {
            (true, Some(text)) => json!(["dialog", "accept", text]),
            (true, None) => json!(["dialog", "accept"]),
            (false, _) => json!(["dialog", "dismiss"]),
        };
        self.ask_unseen(&command).map(drop)
    }

    pub fn paste(&self, text: &str) -> Result<(), String> {
        self.ask_unseen(&json!(["keyboard", "inserttext", text]))
            .map(drop)
    }

    /// The selected text of the page.
    pub fn selection(&self) -> Result<String, String> {
        const SELECTED: &str = "(() => { const at = document.activeElement; \
            if (at && at.type === 'password') return ''; \
            return at && typeof at.selectionStart === 'number' \
            ? at.value.slice(at.selectionStart, at.selectionEnd) : String(getSelection()); })()";
        let answer = self.ask_unseen(&json!(["eval", SELECTED]))?;
        Ok(answer["result"].as_str().unwrap_or_default().to_owned())
    }

    /// Addresses the page asked for and did not get, since the last call.
    pub fn take_refused(&self) -> Vec<String> {
        self.site.take_refused()
    }
}

impl Drop for Preview {
    fn drop(&mut self) {
        end_processes(&self.record, CLOSE_TIMEOUT);
        let _ = std::fs::remove_file(&self.kept);
    }
}

fn dialog_of(status: &Value) -> Option<Dialog> {
    let words = |name: &str| {
        let text = status[name].as_str().unwrap_or_default();
        text.chars().take(MAX_DIALOG_CHARS).collect::<String>()
    };
    (status["hasDialog"] == true).then(|| Dialog {
        kind: words("type"),
        message: words("message"),
        suggested: words("defaultPrompt"),
    })
}

fn kept_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("browser-previews")
}

/// Browsers of a Dingo that is gone. Find them before this process opens a page of its own, since
/// Reload keeps the process.
pub struct LeftOver(Vec<(PathBuf, Record)>);

pub fn left_over(data_dir: &Path) -> LeftOver {
    let files = std::fs::read_dir(kept_dir(data_dir));
    let kept = files.into_iter().flatten().flatten().filter_map(|entry| {
        let kept: Kept = serde_json::from_slice(&std::fs::read(entry.path()).ok()?).ok()?;
        let Started { pid, at } = kept.owner;
        let is_at_work = pid != std::process::id()
            && crate::process::is_process_alive(pid)
            && crate::process::started_at(pid) == at;
        (!is_at_work).then(|| (entry.path(), kept.browser))
    });
    LeftOver(kept.collect())
}

impl LeftOver {
    pub fn end(self) {
        for (path, record) in self.0 {
            end_processes(&record, CLOSE_TIMEOUT);
            let _ = std::fs::remove_file(path);
        }
    }
}

const ALT: u8 = 1;
const CTRL: u8 = 2;
const META: u8 = 4;
const SHIFT: u8 = 8;

/// What the user does in the picture. Only these reach the page, each built anew.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Input {
    Move {
        x: f64,
        y: f64,
        /// With the left button down.
        held: bool,
        modifiers: u8,
    },
    Button {
        x: f64,
        y: f64,
        button: Button,
        down: bool,
        clicks: u8,
        modifiers: u8,
    },
    Wheel {
        x: f64,
        y: f64,
        dx: f64,
        dy: f64,
        modifiers: u8,
    },
    Key {
        key: String,
        code: String,
        down: bool,
        modifiers: u8,
    },
    /// Text without a key of its own, such as an accent that took two keys.
    Text {
        text: String,
    },
    Paste {
        text: String,
    },
    Resize(Size),
    Answer {
        accept: bool,
        text: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Button {
    Left,
    Middle,
    Right,
}

impl Input {
    /// The message for the stream. `None` for what takes a command instead.
    pub fn message(&self) -> Option<Value> {
        let mouse = |event: &str, x: f64, y: f64, modifiers: u8| json!({ "type": "input_mouse", "eventType": event, "x": x, "y": y, "modifiers": modifiers });
        Some(match self {
            Self::Move {
                x,
                y,
                held,
                modifiers,
            } => {
                let mut message = mouse("mouseMoved", *x, *y, *modifiers);
                if *held {
                    message["button"] = json!("left");
                    message["buttons"] = json!(1);
                }
                message
            }
            Self::Button {
                x,
                y,
                button,
                down,
                clicks,
                modifiers,
            } => {
                let event = if *down {
                    "mousePressed"
                } else {
                    "mouseReleased"
                };
                let mut message = mouse(event, *x, *y, *modifiers);
                message["button"] = json!(button);
                message["clickCount"] = json!(clicks);
                message
            }
            Self::Wheel {
                x,
                y,
                dx,
                dy,
                modifiers,
            } => {
                let mut message = mouse("mouseWheel", *x, *y, *modifiers);
                message["deltaX"] = json!(dx);
                message["deltaY"] = json!(dy);
                message
            }
            Self::Key {
                key,
                code,
                down,
                modifiers,
            } => key_message(key, code, *down, *modifiers),
            Self::Text { text } => {
                json!({ "type": "input_keyboard", "eventType": "char", "text": text })
            }
            Self::Paste { .. } | Self::Resize(_) | Self::Answer { .. } => return None,
        })
    }
}

fn key_message(key: &str, code: &str, down: bool, modifiers: u8) -> Value {
    let is_sign = key.chars().count() == 1;
    // Option and AltGr write a sign of their own, such as `@` on a Turkish keyboard.
    let writes =
        is_sign && modifiers & META == 0 && (modifiers & CTRL == 0 || modifiers & ALT != 0);
    let modifiers = if writes { modifiers & SHIFT } else { modifiers };
    let event = if down { "keyDown" } else { "keyUp" };
    let mut message = json!({
        "type": "input_keyboard", "eventType": event, "key": key, "code": code, "modifiers": modifiers,
    });
    if down {
        if writes {
            message["text"] = json!(key);
        } else if key == "Enter" {
            message["text"] = json!("\r");
        }
        if let Some(edit) = mac_edit(key, modifiers) {
            message["commands"] = json!([edit]);
        }
    }
    message
}

/// On a Mac the system turns these keys into edits, and a browser without a window has none of it.
/// Elsewhere Chrome does it itself, with Ctrl.
fn mac_edit(key: &str, modifiers: u8) -> Option<String> {
    let shift = modifiers & SHIFT != 0;
    let is = |modifier| modifiers & !SHIFT == modifier;
    if is(META) {
        let edit = match key.to_ascii_lowercase().as_str() {
            "a" => "selectAll",
            "c" => "copy",
            "x" => "cut",
            "z" if shift => "redo",
            "z" => "undo",
            "backspace" => "deleteToBeginningOfLine",
            _ => "",
        };
        if !edit.is_empty() {
            return Some(edit.into());
        }
    }
    let go = match key {
        "ArrowLeft" if is(META) => "moveToBeginningOfLine",
        "ArrowRight" if is(META) => "moveToEndOfLine",
        "ArrowUp" if is(META) => "moveToBeginningOfDocument",
        "ArrowDown" if is(META) => "moveToEndOfDocument",
        "Backspace" if is(ALT) => return Some("deleteWordBackward".into()),
        "ArrowLeft" if is(ALT) => "moveWordLeft",
        "ArrowRight" if is(ALT) => "moveWordRight",
        _ => return None,
    };
    let select = if shift { "AndModifySelection" } else { "" };
    Some(format!("{go}{select}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sent(input: Value) -> Value {
        let input: Input = serde_json::from_value(input).unwrap();
        input.message().unwrap()
    }

    fn key(key: &str, modifiers: u8) -> Value {
        sent(json!({"type": "key", "key": key, "code": "", "down": true, "modifiers": modifiers}))
    }

    #[test]
    fn a_key_writes_its_sign_unless_it_is_a_shortcut() {
        for sign in ["a", "ş", "İ", " "] {
            assert_eq!(key(sign, 0)["text"], sign);
        }
        assert_eq!(key("Enter", 0)["text"], "\r");
        // Option or AltGr with Q.
        for modifiers in [ALT, ALT | CTRL] {
            let at = key("@", modifiers);
            assert_eq!((&at["text"], &at["modifiers"]), (&json!("@"), &json!(0)));
        }
        for (name, modifiers) in [("a", CTRL), ("a", META), ("Tab", 0), ("Backspace", 0)] {
            assert!(key(name, modifiers)["text"].is_null(), "{name}");
        }
    }

    #[test]
    fn the_editing_keys_of_a_mac_edit() {
        for (name, modifiers, edit) in [
            ("a", META, "selectAll"),
            ("z", META, "undo"),
            ("Z", META | SHIFT, "redo"),
            (
                "ArrowLeft",
                META | SHIFT,
                "moveToBeginningOfLineAndModifySelection",
            ),
            ("ArrowRight", ALT, "moveWordRight"),
            ("Backspace", ALT, "deleteWordBackward"),
        ] {
            assert_eq!(key(name, modifiers)["commands"], json!([edit]), "{name}");
        }
        for (name, modifiers) in [
            ("a", 0),
            ("a", CTRL),
            ("ArrowLeft", 0),
            ("ArrowLeft", SHIFT),
        ] {
            assert!(key(name, modifiers)["commands"].is_null(), "{name}");
        }
    }

    #[test]
    fn only_known_input_is_understood() {
        for raw in [
            json!({"type": "config", "maxFps": 1}),
            json!({"type": "key", "key": "a", "code": "", "down": true, "modifiers": 0, "commands": ["paste"]}),
            json!({"type": "input_mouse", "eventType": "mousePressed", "x": 1, "y": 1}),
            json!({"type": "button", "x": 1, "y": 1, "button": "back", "down": true, "clicks": 1, "modifiers": 0}),
            json!({}),
        ] {
            assert!(
                serde_json::from_value::<Input>(raw.clone()).is_err(),
                "{raw}"
            );
        }
        let resize = json!({"type": "resize", "width": 9, "height": 90_000, "scale": 7});
        let Input::Resize(size) = serde_json::from_value(resize).unwrap() else {
            panic!("not a size");
        };
        assert_eq!(size.arguments()[2..], ["100", "2000", "2"]);
    }

    #[cfg(unix)]
    #[test]
    fn only_the_browsers_of_a_dingo_that_is_gone_are_left_over() {
        let dir = std::env::temp_dir().join(format!("dingo-left-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(kept_dir(&dir)).unwrap();
        let mut other = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let own = std::process::id();
        for (name, pid) in [
            ("working", other.id()),
            ("reloaded", own),
            ("gone", 999_999_999),
        ] {
            let at = crate::process::started_at(pid);
            let kept = Kept {
                owner: Started { pid, at },
                browser: Record {
                    folder: dir.join(name),
                    program: "/bin/echo".into(),
                    browser: "/bin/echo".into(),
                    proxy: 9,
                    server: None,
                    stopped: false,
                },
            };
            let path = kept_dir(&dir).join(format!("{name}.json"));
            std::fs::write(path, serde_json::to_vec(&kept).unwrap()).unwrap();
        }
        left_over(&dir).end();
        let left = |name: &str| kept_dir(&dir).join(format!("{name}.json")).exists();
        assert_eq!(
            [left("working"), left("reloaded"), left("gone")],
            [true, false, false]
        );
        let _ = other.kill();
        let _ = other.wait();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
