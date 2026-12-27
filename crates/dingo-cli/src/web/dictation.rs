use super::{json_error, Command, Stdio, Write};
use std::path::PathBuf;
use std::sync::Mutex;

static BUSY: Mutex<()> = Mutex::new(());

/// The program that turns speech into text.
pub(super) const HELPER: &str = "dictation-tinyasr";

/// The helper that ships next to Dingo in the desktop app. A command line install has none.
pub(super) fn helper_path(file_name: &str) -> Option<PathBuf> {
    let name = format!("{file_name}{}", std::env::consts::EXE_SUFFIX);
    let path = std::env::current_exe().ok()?.with_file_name(name);
    let in_app = !cfg!(target_os = "macos") || path.parent()?.ends_with("Contents/MacOS");
    (in_app && path.is_file()).then_some(path)
}

/// Whether this install can turn speech into text once a language is downloaded.
pub(super) fn bundled() -> bool {
    helper_path(HELPER).is_some()
}

pub(super) fn helper_command(file_name: &str) -> Option<Command> {
    helper_path(file_name).map(command_with_models)
}

fn command_with_models(helper: PathBuf) -> Command {
    let mut command = Command::new(helper);
    // The helper looks under HOME by itself, which Windows does not set.
    if std::env::var_os("DINGO_TINYASR_DIR").is_none() {
        if let Some(root) = super::voice_packs::models_root() {
            command.env("DINGO_TINYASR_DIR", root.join("tinyasr"));
        }
    }
    command.stderr(Stdio::null());
    command
}

/// Whether a language is downloaded, so that dictation can start.
pub(super) fn ready() -> bool {
    helper_command(HELPER).is_some_and(|mut cmd| {
        cmd.arg("--check")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

// Mono signed 16-bit PCM at 16 kHz. Never write recordings or transcripts to disk.
pub(super) fn transcribe(audio: &[u8]) -> (u16, String) {
    if !(3200..=960000).contains(&audio.len()) || audio.len() % 2 != 0 {
        return (400, json_error("Record between 0.1 and 30 seconds"));
    }
    let Ok(_guard) = BUSY.try_lock() else {
        return (409, json_error("Local dictation is busy"));
    };
    let Some(mut command) = helper_command(HELPER) else {
        return (503, json_error("Local dictation is unavailable"));
    };
    if let Some(keywords) = super::voice_packs::keywords_env_value(&[]) {
        command.env("DINGO_VOICE_KEYWORDS", keywords);
    }
    let failed = || (503, json_error("Local transcription failed. Try again."));
    let Ok(mut child) = command.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn() else {
        return failed();
    };
    let sent = child
        .stdin
        .take()
        .is_some_and(|mut pipe| pipe.write_all(audio).is_ok());
    let Ok(output) = child.wait_with_output() else {
        return failed();
    };
    match output.status.code() {
        Some(0) if sent => {}
        Some(3) => {
            let message = "No speech language is downloaded. Add one in Settings, Voice.";
            return (503, json_error(message));
        }
        Some(4) => return (400, json_error("No speech detected")),
        _ => return failed(),
    }
    let said = serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap_or_default();
    let Some(text) = said["text"].as_str().filter(|t| !t.trim().is_empty()) else {
        return failed();
    };
    let mut body = serde_json::json!({ "text": text });
    if let Some(lang) = said["lang"].as_str() {
        body["lang"] = lang.into();
    }
    (200, body.to_string())
}

/// Longer than a recording can be. After that the sound comes back by itself, in case the page that
/// turned it off is gone.
const QUIET_AT_MOST: std::time::Duration = std::time::Duration::from_secs(40);

/// Turns off the sound of this computer while somebody speaks, so that the microphone does not
/// hear the music it plays.
struct Quiet {
    /// Whether Dingo turned the sound off, and has to turn it on again.
    muted: bool,
    /// Counts the recordings, so that the time limit of an earlier one does not end a later one.
    recording: u64,
}

static QUIET: Mutex<Quiet> = Mutex::new(Quiet {
    muted: false,
    recording: 0,
});

impl Quiet {
    /// Returns the number of the recording while the sound is off because of Dingo.
    fn begin(&mut self, volume: impl Fn(&str) -> Option<String>) -> Option<u64> {
        // What the user muted stays muted. A device without a mute answers `missing value`.
        if !self.muted && volume("output muted of (get volume settings)")? == "false" {
            self.muted = volume("set volume output muted true").is_some();
        }
        self.recording += 1;
        self.muted.then_some(self.recording)
    }

    /// `recording` is `None` when the user has finished, whichever one it was.
    fn end(&mut self, recording: Option<u64>, volume: impl Fn(&str) -> Option<String>) {
        let is_present = recording.map_or(true, |number| number == self.recording);
        if self.muted && is_present && volume("set volume output muted false").is_some() {
            self.muted = false;
        }
    }
}

pub(super) const CAN_QUIET: bool = cfg!(target_os = "macos");

fn volume(script: &str) -> Option<String> {
    if !CAN_QUIET {
        return None;
    }
    let output = Command::new("/usr/bin/osascript")
        .args(["-e", script])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let said = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    output.status.success().then_some(said)
}

/// Turns the sound off for a recording, or on again. Returns whether it is off because of that.
pub(super) fn set_quiet(on: bool) -> bool {
    let mut quiet = QUIET.lock().unwrap_or_else(|p| p.into_inner());
    if !on {
        quiet.end(None, volume);
        return false;
    }
    let Some(recording) = quiet.begin(volume) else {
        return false;
    };
    std::thread::spawn(move || {
        std::thread::sleep(QUIET_AT_MOST);
        let mut quiet = QUIET.lock().unwrap_or_else(|p| p.into_inner());
        quiet.end(Some(recording), volume);
    });
    true
}

#[test]
fn the_sound_is_off_only_while_somebody_speaks() {
    use std::cell::RefCell;
    let sound = RefCell::new("false".to_owned());
    let volume = |script: &str| {
        match script {
            "set volume output muted true" => *sound.borrow_mut() = "true".to_owned(),
            "set volume output muted false" => *sound.borrow_mut() = "false".to_owned(),
            _ => return Some(sound.borrow().clone()),
        }
        Some(String::new())
    };
    let mut quiet = Quiet {
        muted: false,
        recording: 0,
    };
    let first = quiet.begin(volume).expect("the sound was on");
    assert_eq!(*sound.borrow(), "true");
    quiet.end(None, volume);
    assert_eq!(*sound.borrow(), "false");

    // The time limit of the first recording does not end the second.
    let second = quiet.begin(volume).unwrap();
    quiet.end(Some(first), volume);
    assert_eq!(*sound.borrow(), "true");
    quiet.end(Some(second), volume);
    assert_eq!(*sound.borrow(), "false");

    for before in ["true", "missing value"] {
        *sound.borrow_mut() = before.to_owned();
        assert_eq!(quiet.begin(volume), None, "{before}");
        quiet.end(None, volume);
        assert_eq!(*sound.borrow(), before, "it stays as the user had it");
    }
}

#[test]
fn rejects_invalid_pcm_before_launch() {
    for size in [0, 3198, 3201, 960002] {
        assert_eq!(transcribe(&vec![0; size]).0, 400);
    }
}

/// Without this the helper finds no language on Windows, neither for dictation nor for meetings.
#[test]
fn tells_the_helper_where_the_languages_are() {
    let command = command_with_models(PathBuf::from(HELPER));
    let folder = command
        .get_envs()
        .find(|(name, _)| *name == "DINGO_TINYASR_DIR")
        .and_then(|(_, value)| value.map(PathBuf::from))
        .or_else(|| std::env::var_os("DINGO_TINYASR_DIR").map(PathBuf::from));
    assert!(folder.is_some_and(|path| path.ends_with("tinyasr")));
}
