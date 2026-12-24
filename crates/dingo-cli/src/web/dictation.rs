use super::{json_error, Command, Stdio, Write};
use std::path::PathBuf;
use std::sync::Mutex;

static BUSY: Mutex<()> = Mutex::new(());

const HELPERS: [(&str, &str); 2] = [
    ("tinyasr", "dictation-tinyasr"),
    ("whisperkit", "dictation"),
];

/// The helper that ships next to Dingo in the desktop app. A command line install has none.
pub(super) fn helper_path(file_name: &str) -> Option<PathBuf> {
    let name = format!("{file_name}{}", std::env::consts::EXE_SUFFIX);
    let path = std::env::current_exe().ok()?.with_file_name(name);
    let in_app = !cfg!(target_os = "macos") || path.parent()?.ends_with("Contents/MacOS");
    (in_app && path.is_file()).then_some(path)
}

/// Whether this install can turn speech into text once a language is downloaded.
pub(super) fn bundled() -> bool {
    HELPERS.iter().any(|(_, bin)| helper_path(bin).is_some())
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

fn check_helper(file_name: &str) -> bool {
    helper_command(file_name).is_some_and(|mut cmd| {
        cmd.arg("--check")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

pub(super) fn engine() -> Option<&'static str> {
    HELPERS
        .into_iter()
        .find(|(_, bin)| check_helper(bin))
        .map(|(name, _)| name)
}

// Mono signed 16-bit PCM at 16 kHz. Never write recordings or transcripts to disk.
// Tries TinyASR directly (avoiding a redundant `--check` spawn) and falls back to WhisperKit on exit 3.
pub(super) fn transcribe(audio: &[u8]) -> (u16, String) {
    if !(3200..=960000).contains(&audio.len()) || audio.len() % 2 != 0 {
        return (400, json_error("Record between 0.1 and 30 seconds"));
    }
    let Ok(_guard) = BUSY.try_lock() else {
        return (409, json_error("Local dictation is busy"));
    };
    let failed = || (503, json_error("Local transcription failed. Try again."));
    let mut saw_missing_model = false;

    let keywords = super::voice_packs::keywords_env_value(&[]);
    for (engine_name, bin) in HELPERS {
        let Some(mut command) = helper_command(bin) else {
            continue;
        };
        if let Some(kw) = keywords.as_deref() {
            command.env("DINGO_VOICE_KEYWORDS", kw);
        }
        let Ok(mut child) = command.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn() else {
            continue;
        };
        let sent = child
            .stdin
            .take()
            .is_some_and(|mut pipe| pipe.write_all(audio).is_ok());
        let Ok(output) = child.wait_with_output() else {
            return failed();
        };
        match output.status.code() {
            Some(0) if sent => {
                if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&output.stdout) {
                    if let Some(text) = value["text"].as_str().filter(|t| !t.trim().is_empty()) {
                        let mut body = serde_json::json!({"text": text, "engine": engine_name});
                        if let Some(lang) = value["lang"].as_str() {
                            body["lang"] = serde_json::Value::String(lang.to_owned());
                        }
                        return (200, body.to_string());
                    }
                }
                return failed();
            }
            Some(3) => {
                saw_missing_model = true;
                continue;
            }
            Some(4) => return (400, json_error("No speech detected")),
            _ => return failed(),
        }
    }
    if saw_missing_model {
        (503, json_error("Local speech model not found"))
    } else {
        (503, json_error("Local dictation is unavailable"))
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
    let command = command_with_models(PathBuf::from("dictation-tinyasr"));
    let folder = command
        .get_envs()
        .find(|(name, _)| *name == "DINGO_TINYASR_DIR")
        .and_then(|(_, value)| value.map(PathBuf::from))
        .or_else(|| std::env::var_os("DINGO_TINYASR_DIR").map(PathBuf::from));
    assert!(folder.is_some_and(|path| path.ends_with("tinyasr")));
}

#[test]
fn prefers_tinyasr_over_whisperkit() {
    assert_eq!(HELPERS[0], ("tinyasr", "dictation-tinyasr"));
    assert_eq!(HELPERS[1], ("whisperkit", "dictation"));
}
