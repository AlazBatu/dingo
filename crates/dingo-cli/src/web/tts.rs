use super::voice_packs::venv_python;
use super::{json_error, Command, Stdio, Write};
use std::path::PathBuf;
use std::sync::Mutex;

static BUSY: Mutex<()> = Mutex::new(());

pub(super) const VOICES: [&str; 10] = ["F1", "F2", "F3", "F4", "F5", "M1", "M2", "M3", "M4", "M5"];
const DEFAULT_VOICE: &str = "F1";
const MAX_TEXT_CHARS: usize = 2000;
const HELPER_SCRIPT: &str = include_str!("tts_helper.py");

fn python_bin() -> Option<PathBuf> {
    if let Some(custom) = std::env::var_os("DINGO_TTS_PYTHON") {
        let path = PathBuf::from(custom);
        if path.is_file() {
            return Some(path);
        }
    }
    let home = crate::home_dir()?;
    #[cfg(target_os = "macos")]
    let candidates = [
        venv_python(&home.join("Library/Application Support/Dingo/tts-venv")),
        venv_python(&home.join(".local/share/dingo/tts-venv")),
    ];
    #[cfg(not(target_os = "macos"))]
    let candidates = [venv_python(&home.join(".local/share/dingo/tts-venv"))];
    candidates.into_iter().find(|p| p.is_file())
}

fn model_present() -> bool {
    let Some(home) = crate::home_dir() else {
        return false;
    };
    home.join(".cache/supertonic3/onnx/tts.json").is_file()
}

pub(super) fn available() -> bool {
    python_bin().is_some() && model_present()
}

pub(super) fn clean_for_speech(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_fence = false;
    for line in raw.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        // Strip leading markdown heading / list markers.
        let line = trimmed.trim_start_matches('#').trim_start();
        let line = line
            .strip_prefix("- ")
            .or_else(|| line.strip_prefix("* "))
            .unwrap_or(line);
        // Drop backticks and bold/italic markers so voices don't spell punctuation.
        for ch in line.chars() {
            if !matches!(ch, '`' | '*') {
                out.push(ch);
            }
        }
        out.push(' ');
    }
    let collapsed = out.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(MAX_TEXT_CHARS).collect()
}

pub(super) fn detect_lang(text: &str) -> &'static str {
    if text.chars().any(|c| {
        matches!(
            c,
            'ç' | 'ğ' | 'ı' | 'ö' | 'ş' | 'ü' | 'Ç' | 'Ğ' | 'İ' | 'Ö' | 'Ş' | 'Ü'
        )
    }) {
        return "tr";
    }
    let lower = text.to_lowercase();
    let tr_words = [
        "bir", "ve", "bu", "icin", "gibi", "daha", "olarak", "ama", "var", "yok",
    ];
    let hits = lower
        .split(|c: char| !c.is_alphabetic())
        .filter(|w| tr_words.contains(w))
        .count();
    if hits >= 2 {
        "tr"
    } else {
        "en"
    }
}

// Local Supertonic 3 synthesis via stdin/stdout JSON -> WAV bytes. Never writes audio to disk.
pub(super) fn synthesize(body: &str) -> Result<Vec<u8>, (u16, String)> {
    let parsed: serde_json::Value =
        serde_json::from_str(body).map_err(|_| (400, json_error("Invalid JSON body")))?;
    let raw_text = parsed["text"].as_str().unwrap_or("");
    let text = clean_for_speech(raw_text);
    if text.is_empty() {
        return Err((400, json_error("No readable text in message")));
    }
    let voice = parsed["voice"].as_str().unwrap_or(DEFAULT_VOICE);
    if !VOICES.contains(&voice) {
        return Err((400, json_error("Unsupported voice preset")));
    }
    let lang = match parsed["lang"].as_str().unwrap_or("auto") {
        "tr" => "tr",
        "en" => "en",
        _ => detect_lang(&text),
    };

    let Ok(_guard) = BUSY.try_lock() else {
        return Err((409, json_error("Local speech synthesis is busy")));
    };
    let Some(python) = python_bin() else {
        return Err((503, json_error("Local Supertonic TTS is unavailable")));
    };
    if !model_present() {
        return Err((503, json_error("Local Supertonic model not found")));
    }

    let payload = serde_json::json!({
        "text": text,
        "voice": voice,
        "lang": lang,
    })
    .to_string();

    let failed = || (503, json_error("Local speech synthesis failed. Try again."));
    let mut child = Command::new(python)
        .env("PYTHONUTF8", "1")
        .args(["-c", HELPER_SCRIPT])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| failed())?;

    let sent = child
        .stdin
        .take()
        .is_some_and(|mut pipe| pipe.write_all(payload.as_bytes()).is_ok());
    let output = child.wait_with_output().map_err(|_| failed())?;
    if !sent || !output.status.success() || !output.stdout.starts_with(b"RIFF") {
        return Err(failed());
    }
    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_code_fences_and_markdown() {
        let raw = "## Summary\n- Checked `dictation.rs`!\n```rust\nlet x = 1;\n```\n**Done**.";
        assert_eq!(clean_for_speech(raw), "Summary Checked dictation.rs! Done.");
    }

    #[test]
    fn detects_turkish_and_english() {
        assert_eq!(detect_lang("Mikrofon testi geçti."), "tr");
        assert_eq!(detect_lang("Build finished cleanly."), "en");
    }

    #[test]
    fn rejects_empty_and_bad_voice() {
        assert_eq!(
            synthesize(r#"{"text":"```rust\n1\n```"}"#).unwrap_err().0,
            400
        );
        assert_eq!(
            synthesize(r#"{"text":"hello","voice":"INVALID"}"#)
                .unwrap_err()
                .0,
            400
        );
    }
}
