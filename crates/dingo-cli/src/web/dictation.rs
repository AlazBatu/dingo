use super::sound::{Output, Speaker};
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

/// The page asks again every 20 seconds while somebody speaks. After this time the sound comes back by
/// itself, in case that page is gone.
const QUIET_AT_MOST: std::time::Duration = std::time::Duration::from_secs(40);

/// Turns off the sound of this computer while somebody speaks, so that the microphone does not
/// hear the music it plays.
struct Quiet<O> {
    /// What Dingo turned off and has to turn on again. More than one when somebody changes to
    /// another device meanwhile.
    muted: Vec<O>,
    /// Counts the recordings, so that the time limit of an earlier one does not end a later one.
    recording: u64,
}

static QUIET: Mutex<Quiet<Speaker>> = Mutex::new(Quiet {
    muted: Vec::new(),
    recording: 0,
});

impl<O: Output> Quiet<O> {
    /// Returns the number of the recording while the sound is off because of Dingo.
    fn begin(&mut self) -> Option<u64> {
        // What the user muted stays muted, and a device without a mute is left alone.
        self.muted.extend(
            O::current()
                .filter(|output| output.is_muted() == Some(false) && output.set_muted(true)),
        );
        self.recording += 1;
        (!self.muted.is_empty()).then_some(self.recording)
    }

    /// `recording` is `None` when the user has finished, whichever one it was.
    fn end(&mut self, recording: Option<u64>) {
        if recording.map_or(true, |number| number == self.recording) {
            self.muted.retain(|output| !output.set_muted(false));
        }
    }
}

/// Turns the sound off for a recording, or on again. Returns whether it is off because of that.
pub(super) fn set_quiet(on: bool) -> bool {
    let mut quiet = QUIET.lock().unwrap_or_else(|p| p.into_inner());
    if !on {
        quiet.end(None);
        return false;
    }
    let Some(recording) = quiet.begin() else {
        return false;
    };
    std::thread::spawn(move || {
        std::thread::sleep(QUIET_AT_MOST);
        let mut quiet = QUIET.lock().unwrap_or_else(|p| p.into_inner());
        quiet.end(Some(recording));
    });
    true
}

#[test]
fn the_sound_is_off_only_while_somebody_speaks() {
    use std::cell::{Cell, RefCell};

    thread_local! {
        /// Two devices: whether each is muted, and `None` for one without a mute.
        static DEVICES: RefCell<[Option<bool>; 2]> = const { RefCell::new([Some(false); 2]) };
        static IN_USE: Cell<usize> = const { Cell::new(0) };
        static ANSWERS: Cell<bool> = const { Cell::new(true) };
    }
    struct Device(usize);
    impl Output for Device {
        fn current() -> Option<Self> {
            Some(Device(IN_USE.get()))
        }
        fn is_muted(&self) -> Option<bool> {
            DEVICES.with_borrow(|devices| devices[self.0])
        }
        fn set_muted(&self, muted: bool) -> bool {
            if ANSWERS.get() {
                DEVICES.with_borrow_mut(|devices| devices[self.0] = Some(muted));
            }
            ANSWERS.get()
        }
    }
    let devices = || DEVICES.with_borrow(|devices| *devices);
    let mut quiet = Quiet::<Device> {
        muted: Vec::new(),
        recording: 0,
    };

    let first = quiet.begin().expect("the sound was on");
    assert_eq!(devices(), [Some(true), Some(false)]);
    quiet.end(None);
    assert_eq!(devices(), [Some(false); 2]);

    // The time limit of the first recording does not end the second.
    let second = quiet.begin().unwrap();
    quiet.end(Some(first));
    assert_eq!(devices()[0], Some(true));
    quiet.end(Some(second));
    assert_eq!(devices()[0], Some(false));

    // A page that asks again keeps the sound off, and the time limit of its first request is over.
    let asked = quiet.begin().unwrap();
    let again = quiet.begin().unwrap();
    quiet.end(Some(asked));
    assert_eq!(devices()[0], Some(true));
    quiet.end(Some(again));
    assert_eq!(devices()[0], Some(false));

    // Somebody plugs in headphones: the speakers come back too.
    quiet.begin().unwrap();
    IN_USE.set(1);
    quiet.begin().unwrap();
    assert_eq!(devices(), [Some(true); 2]);
    quiet.end(None);
    assert_eq!(devices(), [Some(false); 2]);

    // A device that does not answer gets its sound back at the next chance.
    let third = quiet.begin().unwrap();
    ANSWERS.set(false);
    quiet.end(None);
    ANSWERS.set(true);
    assert_eq!(devices()[1], Some(true));
    quiet.end(Some(third));
    assert_eq!(devices()[1], Some(false));

    for before in [Some(true), None] {
        DEVICES.set([before; 2]);
        assert_eq!(quiet.begin(), None, "{before:?}");
        quiet.end(None);
        assert_eq!(devices(), [before; 2], "it stays as the user had it");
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
