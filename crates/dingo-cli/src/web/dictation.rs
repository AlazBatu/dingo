use super::{json_error, Command, Stdio, Write};
use std::sync::Mutex;

static BUSY: Mutex<()> = Mutex::new(());

const HELPERS: [(&str, &str); 2] = [
    ("tinyasr", "dictation-tinyasr"),
    ("whisperkit", "dictation"),
];

fn helper_command(file_name: &str) -> Option<Command> {
    let path = std::env::current_exe().ok()?.with_file_name(file_name);
    if !cfg!(target_os = "macos") || !path.parent()?.ends_with("Contents/MacOS") || !path.is_file()
    {
        return None;
    }
    let mut command = Command::new(path);
    command.stderr(Stdio::null());
    Some(command)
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

#[test]
fn prefers_tinyasr_over_whisperkit() {
    assert_eq!(HELPERS[0], ("tinyasr", "dictation-tinyasr"));
    assert_eq!(HELPERS[1], ("whisperkit", "dictation"));
}
