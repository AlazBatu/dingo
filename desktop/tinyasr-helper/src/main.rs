mod speaker;

use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::exit;

use speaker::SpeakerTracker;
use tinyasr::{DEFAULT_BEAM, Event, Models, Options, Session, Transcription, Word, lid};

const MIN_BYTES: usize = 3200; // 0.1 s @ 16 kHz s16le mono
const MAX_BYTES: usize = 960_000; // 30 s @ 16 kHz s16le mono
const STREAM_CHUNK_BYTES: usize = 6400; // 0.2 s @ 16 kHz s16le mono
const SILENCE_THRESHOLD: f32 = 0.003;
const THREADS: usize = 4;

struct Pack {
    langs: Vec<String>,
    file: PathBuf,
}

fn models_dir() -> Option<PathBuf> {
    if let Some(custom) = env::var_os("DINGO_TINYASR_DIR") {
        let p = PathBuf::from(custom);
        if p.is_dir() {
            return Some(p);
        }
    }
    let home = PathBuf::from(env::var_os("HOME")?);
    #[cfg(target_os = "macos")]
    let candidates = [
        home.join("Library/Application Support/Dingo/Models/tinyasr"),
        home.join(".local/share/dingo/models/tinyasr"),
    ];
    #[cfg(not(target_os = "macos"))]
    let candidates = [home.join(".local/share/dingo/models/tinyasr")];
    candidates.into_iter().find(|p| p.is_dir())
}

// Dynamically discover every installed `.tzf` pack in `dir`.
// Filename stems encode the pack's ISO codes (e.g. `en-es-it-pt.tzf`, `fr-de.tzf`, `tr-az.tzf`).
// English-containing packs are prioritized first so English stays the global default.
fn available_packs(dir: &Path) -> Vec<Pack> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut packs = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() || path.extension().and_then(|s| s.to_str()) != Some("tzf") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let langs: Vec<String> = stem
            .split('-')
            .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphabetic()))
            .map(|s| s.to_ascii_lowercase())
            .collect();
        if !langs.is_empty() {
            packs.push(Pack { langs, file: path });
        }
    }
    packs.sort_by(|a, b| {
        let a_en = a.langs.iter().any(|l| l == "en");
        let b_en = b.langs.iter().any(|l| l == "en");
        b_en.cmp(&a_en).then_with(|| a.file.cmp(&b.file))
    });
    packs
}

fn find_pack_for_lang<'a>(packs: &'a [Pack], lang: &str) -> Option<&'a Pack> {
    packs
        .iter()
        .find(|p| p.langs.iter().any(|l| l.eq_ignore_ascii_case(lang)))
}

fn all_languages(packs: &[Pack]) -> Vec<String> {
    let mut out = Vec::new();
    for p in packs {
        for l in &p.langs {
            if !out.iter().any(|x| x == l) {
                out.push(l.clone());
            }
        }
    }
    out
}

fn pick_language(dir: &Path, vad_path: &Path, samples: &[f32], packs: &[Pack]) -> (String, usize) {
    let langs = all_languages(packs);
    let default_lang = langs.first().cloned().unwrap_or_else(|| "en".to_owned());
    if langs.len() <= 1 {
        return (default_lang, 0);
    }
    let lid_path = dir.join("tinylid.bin");
    if !lid_path.is_file() {
        return (default_lang, 0);
    }
    let Ok(mut detector) = lid::Model::from_file(&lid_path) else {
        return (default_lang, 0);
    };
    if let Ok(vad_bytes) = fs::read(vad_path) {
        let _ = detector.set_vad(&vad_bytes);
    }
    detector.set_threads(THREADS);
    let speech = detector.speech(samples);
    let clip = speech
        .as_deref()
        .filter(|s| s.len() >= 1600)
        .unwrap_or(samples);
    let probs = detector.predict_parallel(clip, lid::Mode::Fast);
    let allowed: Vec<&str> = langs.iter().map(String::as_str).collect();
    let restricted = detector.restrict(&probs, &allowed);
    if let Some((detected, _)) = detector.top(&restricted, 1).first() {
        // tinylid may return a subtag like "uz-Cyrl" or exact base code.
        let base = detected.split('-').next().unwrap_or(detected);
        if let Some((idx, _)) = packs
            .iter()
            .enumerate()
            .find(|(_, p)| p.langs.iter().any(|l| l.eq_ignore_ascii_case(base)))
        {
            return (base.to_ascii_lowercase(), idx);
        }
    }
    (default_lang, 0)
}

fn resolve_model_lang<'a>(models: &'a Models, wanted: &str) -> Vec<&'a str> {
    let model_langs = models.langs();
    let exact: Vec<&str> = model_langs
        .iter()
        .copied()
        .filter(|l| l.eq_ignore_ascii_case(wanted))
        .collect();
    if !exact.is_empty() {
        return exact;
    }
    // Match script/region variants like "uz_latin" / "zh_hans" / "ku_kurmanji".
    let prefixed: Vec<&str> = model_langs
        .iter()
        .copied()
        .filter(|l| {
            l.to_ascii_lowercase()
                .starts_with(&format!("{}_", wanted.to_ascii_lowercase()))
                || l.to_ascii_lowercase()
                    .starts_with(&format!("{}-", wanted.to_ascii_lowercase()))
        })
        .collect();
    if !prefixed.is_empty() {
        return prefixed;
    }
    model_langs.into_iter().take(1).collect()
}

fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn format_words(words: &[Word]) -> String {
    let mut text = String::new();
    for w in words {
        if !text.is_empty() && !w.join {
            text.push(' ');
        }
        text.push_str(&w.text);
    }
    text.trim().to_owned()
}

fn emit_events(
    events: Vec<Event>,
    stdout: &mut impl Write,
    last_partial: &mut String,
    mut tracker: Option<&mut SpeakerTracker>,
) {
    for event in events {
        match event {
            Event::Commit(words) | Event::Replace(words) => {
                let text = format_words(&words);
                if text.is_empty() {
                    continue;
                }
                let start = words.first().map(|w| w.start).unwrap_or(0.0);
                let end = words.last().map(|w| w.end).unwrap_or(start);
                last_partial.clear();
                let speaker_field = tracker
                    .as_deref_mut()
                    .and_then(|t| t.identify(start, end))
                    .map(|sp| format!(",\"speaker\":\"{}\"", escape_json(&sp)))
                    .unwrap_or_default();
                let line = format!(
                    "{{\"type\":\"commit\",\"start\":{start:.2},\"end\":{end:.2}{speaker_field},\"text\":\"{}\"}}\n",
                    escape_json(&text)
                );
                let _ = stdout.write_all(line.as_bytes());
                let _ = stdout.flush();
            }
            Event::Partial { open, tail } => {
                let mut combined = Vec::with_capacity(open.len() + tail.len());
                combined.extend_from_slice(&open);
                combined.extend_from_slice(&tail);
                let text = format_words(&combined);
                if text == *last_partial {
                    continue;
                }
                *last_partial = text.clone();
                let line = format!(
                    "{{\"type\":\"partial\",\"text\":\"{}\"}}\n",
                    escape_json(&text)
                );
                let _ = stdout.write_all(line.as_bytes());
                let _ = stdout.flush();
            }
            Event::Language(_) | Event::Eou { .. } => {}
        }
    }
}

const CONTEXT_BIAS_SCORE: f32 = 1.5;
const MAX_KEYWORDS: usize = 200;

fn load_keywords_env() -> Vec<String> {
    let Ok(raw) = env::var("DINGO_VOICE_KEYWORDS") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for part in raw.split([',', '\n', ';']) {
        let trimmed = part.trim();
        if trimmed.chars().count() < 2 || trimmed.chars().count() > 64 {
            continue;
        }
        if !out
            .iter()
            .any(|existing: &String| existing.eq_ignore_ascii_case(trimmed))
        {
            out.push(trimmed.to_owned());
        }
        if out.len() >= MAX_KEYWORDS {
            break;
        }
    }
    out
}

fn speaker_model_path(tinyasr_dir: &Path) -> Option<PathBuf> {
    let parent = tinyasr_dir.parent()?;
    let candidate = parent.join("speaker/wespeaker_resnet34.onnx");
    if candidate.is_file() {
        Some(candidate)
    } else {
        None
    }
}

fn run_stream(
    dir: &Path,
    packs: &[Pack],
    vad_path: &Path,
    requested_lang: Option<&str>,
    diarize: bool,
) {
    let (pack, wanted) = match requested_lang {
        Some(lang) => match find_pack_for_lang(packs, lang) {
            Some(p) => (p, lang.to_ascii_lowercase()),
            None => match packs.first() {
                Some(p) => (p, p.langs[0].clone()),
                None => exit(3),
            },
        },
        None => match packs.first() {
            Some(p) => (p, p.langs[0].clone()),
            None => exit(3),
        },
    };

    let Ok(mut models) = Models::load_file(&pack.file, vad_path) else {
        exit(5);
    };
    models.set_threads(THREADS);
    let active_langs = resolve_model_lang(&models, &wanted);
    let mut session = Session::new(&models, &active_langs, Options::default());
    let keywords = load_keywords_env();
    if !keywords.is_empty() {
        let refs: Vec<&str> = keywords.iter().map(String::as_str).collect();
        session.set_context_phrases(&refs, CONTEXT_BIAS_SCORE);
    }

    let mut tracker = if diarize {
        speaker_model_path(dir).and_then(|p| SpeakerTracker::try_load(&p))
    } else {
        None
    };

    let ready = format!(
        "{{\"type\":\"ready\",\"lang\":\"{}\",\"engine\":\"tinyasr\",\"diarize\":{}}}\n",
        escape_json(&wanted),
        tracker.is_some()
    );
    let mut stdout = io::stdout().lock();
    let _ = stdout.write_all(ready.as_bytes());
    let _ = stdout.flush();

    let mut stdin = io::stdin().lock();
    let mut buf = [0u8; STREAM_CHUNK_BYTES];
    let mut carry: Option<u8> = None;
    let mut last_partial = String::new();
    let mut last_level_pct: i32 = -1;
    let mut level_tick: u32 = 0;

    loop {
        match stdin.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let mut bytes = Vec::with_capacity(n + 1);
                if let Some(b) = carry.take() {
                    bytes.push(b);
                }
                bytes.extend_from_slice(&buf[..n]);
                if bytes.len() % 2 == 1 {
                    carry = bytes.pop();
                }
                if bytes.is_empty() {
                    continue;
                }
                let samples: Vec<f32> = bytes
                    .chunks_exact(2)
                    .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0)
                    .collect();
                level_tick = level_tick.wrapping_add(1);
                if level_tick.is_multiple_of(2) && !samples.is_empty() {
                    let sq: f32 = samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32;
                    let scaled = (sq.sqrt() * 6.0).clamp(0.0, 1.0);
                    let pct = (scaled * 100.0).round() as i32;
                    if (pct - last_level_pct).abs() >= 4 || (pct == 0 && last_level_pct > 0) {
                        last_level_pct = pct;
                        let line = format!("{{\"type\":\"level\",\"level\":{pct}}}\n");
                        let _ = stdout.write_all(line.as_bytes());
                        let _ = stdout.flush();
                    }
                }
                if let Some(t) = tracker.as_mut() {
                    t.push_audio(&samples);
                }
                let events = session.push(&samples);
                emit_events(events, &mut stdout, &mut last_partial, tracker.as_mut());
            }
            Err(_) => break,
        }
    }
    let tail = session.finish();
    emit_events(tail, &mut stdout, &mut last_partial, tracker.as_mut());
}

fn main() {
    let Some(dir) = models_dir() else { exit(3) };
    let vad_path = dir.join("silero_vad.onnx");
    let packs = available_packs(&dir);
    if !vad_path.is_file() || packs.is_empty() {
        exit(3);
    }
    let args: Vec<String> = env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--check") {
        return;
    }
    if args.first().map(String::as_str) == Some("--list-langs") {
        let langs = all_languages(&packs);
        let items: Vec<String> = langs
            .iter()
            .map(|l| format!("\"{}\"", escape_json(l)))
            .collect();
        let _ = io::stdout().write_all(format!("[{}]\n", items.join(",")).as_bytes());
        return;
    }
    if args.first().map(String::as_str) == Some("--stream") {
        let lang = args
            .windows(2)
            .find(|w| w[0] == "--lang")
            .map(|w| w[1].as_str());
        let diarize = args.iter().any(|a| a == "--diarize");
        run_stream(&dir, &packs, &vad_path, lang, diarize);
        return;
    }

    // Read mono signed 16-bit LE PCM @ 16 kHz. Never write audio or transcripts to disk.
    let mut data = Vec::new();
    if io::stdin()
        .take((MAX_BYTES + 2) as u64)
        .read_to_end(&mut data)
        .is_err()
    {
        exit(5);
    }
    if !(MIN_BYTES..=MAX_BYTES).contains(&data.len()) || !data.len().is_multiple_of(2) {
        exit(4);
    }
    let samples: Vec<f32> = data
        .chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0)
        .collect();
    if !samples.iter().any(|&s| s.abs() > SILENCE_THRESHOLD) {
        exit(4);
    }

    let (chosen_lang, pack_idx) = pick_language(&dir, &vad_path, &samples, &packs);
    let Some(pack) = packs.get(pack_idx).or_else(|| packs.first()) else {
        exit(3);
    };

    let Ok(mut models) = Models::load_file(&pack.file, &vad_path) else {
        exit(5);
    };
    models.set_threads(THREADS);
    let active_langs = resolve_model_lang(&models, &chosen_lang);

    let mut tr = Transcription::new(&models, &active_langs, DEFAULT_BEAM);
    let keywords = load_keywords_env();
    if !keywords.is_empty() {
        let refs: Vec<&str> = keywords.iter().map(String::as_str).collect();
        tr.set_context_phrases(&refs, CONTEXT_BIAS_SCORE);
    }
    tr.push(&samples);
    tr.finish();

    let mut text = String::new();
    for words in tr {
        for w in words {
            if !text.is_empty() && !w.join {
                text.push(' ');
            }
            text.push_str(&w.text);
        }
    }
    let text = text.trim();
    if text.is_empty() {
        exit(4);
    }

    let json = format!(
        "{{\"text\":\"{}\",\"lang\":\"{}\",\"engine\":\"tinyasr\"}}",
        escape_json(text),
        escape_json(&chosen_lang)
    );
    let _ = io::stdout().write_all(json.as_bytes());
}
